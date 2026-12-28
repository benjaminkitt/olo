//! A view owns its read subscriptions. The service sends a one-byte
//! invalidation only when a fresh authorized answer differs. No answer
//! or argument is kept on disk.

use std::{
    collections::{BTreeMap, BTreeSet},
    io::{self, Read, Write},
    net::Shutdown,
    os::{fd::AsRawFd, unix::net::UnixStream},
    path::PathBuf,
    sync::{
        Arc, Mutex, Weak,
        atomic::{AtomicBool, AtomicU8, Ordering},
    },
};

use anyhow::{Result, ensure};
use otalk_lang::Program;
use serde_json::Value;

use super::{Call, Profile, digest, request};

const VIEW_LIMIT: usize = 32;
// A supplier has room for two full views or one view replacing all
// its keys before commit. Leave connections available for commands.
const MAX_WATCHES: usize = 64;
pub(super) const MAX_CLIENTS: usize = MAX_WATCHES + 32;
type Refresh = Arc<dyn Fn() + Send + Sync>;
type Key = [u8; 32];

/// All public windows of the same recipient publish through this handle.
/// A pending wake already covers further changes until the next read.
#[derive(Default, Clone)]
pub struct Updates(Arc<Mutex<Subscriptions>>);

#[derive(Default)]
struct Subscriptions {
    closed: bool,
    entries: Vec<Weak<Pulse>>,
}

struct Pulse {
    tx: UnixStream,
    peer: UnixStream,
    queued: AtomicBool,
}

impl Updates {
    pub(super) fn subscribe(&self, peer: &UnixStream) -> Result<Interest> {
        let mut state = self.0.lock().unwrap();
        ensure!(!state.closed, "The recipient window closed.");
        state.entries.retain(|entry| entry.strong_count() > 0);
        ensure!(state.entries.len() < MAX_WATCHES, "This app is already serving {MAX_WATCHES} live results. Close a window that uses them.");
        let (tx, rx) = UnixStream::pair()?;
        tx.set_nonblocking(true)?;
        let pulse = Arc::new(Pulse { tx, peer: peer.try_clone()?, queued: AtomicBool::new(false) });
        state.entries.push(Arc::downgrade(&pulse));
        Ok(Interest { pulse, rx })
    }

    fn changed(&self) {
        self.0.lock().unwrap().entries.retain(|weak| {
            let Some(pulse) = weak.upgrade() else { return false };
            if !pulse.queued.swap(true, Ordering::AcqRel) {
                let mut tx = &pulse.tx;
                let _ = tx.write_all(&[1]);
            }
            true
        });
    }

    pub(super) fn close(&self) {
        let mut state = self.0.lock().unwrap();
        state.closed = true;
        for pulse in state.entries.drain(..).filter_map(|weak| weak.upgrade()) {
            let _ = pulse.peer.shutdown(Shutdown::Both);
        }
    }
}

pub(super) struct Interest {
    pulse: Arc<Pulse>,
    rx: UnixStream,
}

impl Interest {
    /// Sleep until either the renderer publishes a frame or the caller
    /// stops using its result. The caller never sends a second request.
    pub(super) fn changed(&mut self) -> io::Result<bool> {
        let mut fds = [&self.pulse.peer, &self.rx].map(|s| libc::pollfd { fd: s.as_raw_fd(), events: libc::POLLIN | libc::POLLRDHUP, revents: 0 });
        loop {
            // SAFETY: both borrowed streams stay open through poll.
            if unsafe { libc::poll(fds.as_mut_ptr(), 2, -1) } >= 0 {
                break;
            }
            let error = io::Error::last_os_error();
            if error.kind() != io::ErrorKind::Interrupted {
                return Err(error);
            }
        }
        if fds[0].revents != 0 {
            return Ok(false);
        }
        self.rx.read_exact(&mut [0])?;
        self.pulse.queued.store(false, Ordering::Release);
        Ok(true)
    }
}

const ARMED: u8 = 0;
const CHANGED: u8 = 1;
const CLOSED: u8 = 2;
const RETIRED: u8 = 3;
// A notification can arrive while the renderer is still computing
// the picture. Only the view that commits it may wake its window.
const VISIBLE: u8 = 0x80;

struct Watch {
    status: Arc<AtomicU8>,
    socket: Option<(UnixStream, blake3::Hash)>,
    _address: Option<olo_kit::watch::Watch>,
}

impl Drop for Watch {
    fn drop(&mut self) {
        self.status.store(RETIRED, Ordering::Release);
        if let Some((socket, _)) = self.socket.take() {
            let _ = socket.shutdown(Shutdown::Both);
        }
    }
}

fn notify(status: &AtomicU8, next: u8, cancel: &AtomicBool, refresh: &Refresh) {
    let old = status.try_update(Ordering::AcqRel, Ordering::Acquire, |old| (old & !VISIBLE == ARMED).then_some(old | next));
    if old == Ok(VISIBLE) && !cancel.load(Ordering::Acquire) {
        refresh();
    }
}

impl Watch {
    fn activate(&self) -> bool {
        matches!(self.status.fetch_or(VISIBLE, Ordering::AcqRel), CHANGED | CLOSED)
    }

    fn state(&self) -> u8 {
        self.status.load(Ordering::Acquire) & !VISIBLE
    }

    fn connected(socket: UnixStream, value: blake3::Hash, cancel: Arc<AtomicBool>, refresh: Refresh) -> Result<Self> {
        socket.set_read_timeout(None)?;
        let mut reader = socket.try_clone()?;
        let status = Arc::new(AtomicU8::new(ARMED));
        let current = status.clone();
        std::thread::Builder::new().name("otalk-result".into()).spawn(move || {
            let mut signal = [0];
            let changed = reader.read_exact(&mut signal).is_ok() && signal == [CHANGED];
            notify(&current, if changed { CHANGED } else { CLOSED }, &cancel, &refresh);
        })?;
        Ok(Self { status, socket: Some((socket, value)), _address: None })
    }

    /// A closed provider stays closed. Wait for its socket to be
    /// replaced instead of repeatedly starting it in the background.
    fn offline(address: PathBuf, cancel: Arc<AtomicBool>, refresh: Refresh) -> Self {
        let status = Arc::new(AtomicU8::new(ARMED));
        let current = status.clone();
        let watch = olo_kit::watch::watch([address], move |_| notify(&current, CLOSED, &cancel, &refresh));
        Self { status, socket: None, _address: watch }
    }
}

pub struct Client {
    revision: String,
    signatures: BTreeMap<String, BTreeMap<String, String>>,
    updates: Option<Updates>,
    cancel: Arc<AtomicBool>,
    refresh: Option<Refresh>,
    rendering: bool,
    published: bool,
    refresh_after_commit: bool,
    suppliers_seen: BTreeSet<String>,
    seen: BTreeSet<Key>,
    reads: BTreeMap<Key, Watch>,
    pending: BTreeMap<Key, Watch>,
}

impl Drop for Client {
    fn drop(&mut self) {
        // Another window can become the recipient without a socket
        // restart, for example when the original window loses access.
        if self.published
            && let Some(updates) = &self.updates
        {
            updates.changed();
        }
    }
}

impl Client {
    pub fn new(program: &Program, revision: &str, updates: Option<Updates>) -> Self {
        Self {
            revision: revision.to_owned(),
            signatures: program.import_signatures(),
            updates,
            cancel: Arc::default(),
            refresh: None,
            rendering: false,
            published: false,
            refresh_after_commit: false,
            suppliers_seen: BTreeSet::new(),
            seen: BTreeSet::new(),
            reads: BTreeMap::new(),
            pending: BTreeMap::new(),
        }
    }

    pub fn set_cancel(&mut self, cancel: Arc<AtomicBool>) {
        self.cancel = cancel;
    }

    pub fn on_refresh(&mut self, notify: Refresh) {
        self.refresh = Some(notify);
    }

    pub fn rendering(&mut self, active: bool) {
        self.rendering = active;
        if active {
            self.seen.clear();
            self.pending.clear();
            self.refresh_after_commit = false;
        } else {
            self.published = true;
            self.reads.retain(|key, _| self.seen.contains(key));
            let mut changed = self.refresh_after_commit;
            for watch in self.pending.values() {
                changed |= watch.activate();
            }
            self.reads.append(&mut self.pending);
            if changed
                && !self.cancel.load(Ordering::Acquire)
                && let Some(refresh) = &self.refresh
            {
                refresh();
            }
            if let Some(updates) = &self.updates {
                updates.changed();
            }
        }
    }

    pub fn render_aborted(&mut self) {
        self.rendering = false;
        self.seen.clear();
        self.pending.clear();
    }

    fn send(&mut self, profile: &Profile, call: Call) -> Result<(super::Answer, UnixStream)> {
        // A first read can open its supplier. A redraw, even one with
        // different arguments, must respect the user closing that app.
        let launch = self.updates.is_some() && (call.acts || self.suppliers_seen.insert(call.target.clone()));
        request(profile, call, &self.cancel, launch)
    }

    pub fn dispatch(&mut self, profile: &Profile, mut call: Call) -> Result<Value> {
        ensure!(call.caller_revision == self.revision, "The caller changed. Reopen the app.");
        let expected = self.signatures.get(&call.name).and_then(|ops| ops.get(&call.operation));
        ensure!(expected == Some(&call.signature), "The other app changed the offered operation.");
        if call.acts || !self.rendering || self.refresh.is_none() {
            return Ok(self.send(profile, call)?.0.value);
        }
        let refresh = self.refresh.as_ref().unwrap().clone();
        let key = *blake3::hash(&serde_json::to_vec(&call)?).as_bytes();
        let current = self.pending.get(&key).or_else(|| self.reads.get(&key));
        let previous = current.filter(|w| w.state() == ARMED).and_then(|w| w.socket.as_ref().map(|(_, value)| *value));
        ensure!(self.seen.len() < VIEW_LIMIT || self.seen.contains(&key), "This view reads too many offered results.");
        call.observe = previous.is_none();
        // Arm the path before connecting so a quick restart cannot fall
        // between a failed read and registration of the replacement.
        let offline = if previous.is_none() { Some(Watch::offline(super::path(profile, &call.target)?, self.cancel.clone(), refresh.clone())) } else { None };
        let (answer, socket) = match self.send(profile, call) {
            Ok(reply) => reply,
            Err(error) => {
                if error.downcast_ref::<io::Error>().is_some() && !self.cancel.load(Ordering::Acquire) {
                    self.seen.insert(key);
                    if let Some(watch) = offline {
                        self.pending.insert(key, watch);
                    }
                } else {
                    self.pending.remove(&key);
                    self.seen.remove(&key);
                }
                return Err(error);
            }
        };
        self.seen.insert(key);
        if answer.observing {
            self.pending.insert(key, Watch::connected(socket, digest(&answer.value)?, self.cancel.clone(), refresh)?);
        } else if previous != Some(digest(&answer.value)?) {
            // A redraw can see a new value before the observer wakes.
            // Start a fresh observation even if the value changes back.
            self.refresh_after_commit |= previous.is_some();
            self.pending.remove(&key);
            self.seen.remove(&key);
        }
        Ok(answer.value)
    }
}

#[cfg(test)]
mod tests {
    use super::super::{Answer, Reply, broker, connect, connected, path, prepare, serve};
    use super::*;
    use anyhow::Context;
    use otalk_kit::Offer;
    use otalk_package::Package;
    use otalk_store::{Long, Scope, Store};
    use std::{os::unix::net::UnixListener, sync::mpsc, thread, time::Duration};

    const WAIT: Duration = Duration::from_secs(6);

    fn packages(profile: &Profile) -> Result<String> {
        let registry = profile.registry();
        let mut supplier = Package::create("supplier", "Supplier", "local")?;
        supplier.manifest.operations = vec!["amount".into(), "bump".into(), "number".into()];
        let source = std::str::from_utf8(&supplier.files["app.otalk"])?.replace(
            "state count = 0",
            r#"state count = 0
    offer fn amount() -> Int "Current count" { count }
    offer fn number(row: Int) -> Int "Row number" { row }
    offer action bump() "Increase the count" { count += 1 }"#,
        );
        supplier.files.insert("app.otalk".into(), source.into_bytes());
        otalk_tools::activate(&registry, &registry.propose(supplier)?, "install")?;
        let mut meter = Package::create("meter", "Meter", "local")?;
        meter.manifest.dependencies.insert("supplier".into(), 1);
        meter.manifest.access = vec!["Supplier.amount".into(), "Supplier.bump".into(), "Supplier.number".into()];
        let source = std::str::from_utf8(&meter.files["app.otalk"])?.replace(
            "state count = 0",
            r#"needs Supplier.amount because "Show the current count."
    needs Supplier.bump because "Add one in Supplier."
    needs Supplier.number because "Show the row number."
    fn supplied() -> Bool { Supplier.amount() != none }
    fn listed(row: Int) -> Bool { Supplier.number(row) != none }
    action add() { Supplier.bump() }
    state count = 0"#,
        );
        meter.files.insert("app.otalk".into(), source.into_bytes());
        Ok(otalk_tools::activate(&registry, &registry.propose(meter)?, "install")?.revision)
    }

    #[test]
    fn only_a_committed_picture_replaces_and_publishes_watches() -> Result<()> {
        let program = otalk_lang::compile(otalk_lang::Inputs { app: "app Meter { view {} }", ..Default::default() }).unwrap();
        let mut client = Client::new(&program, "test", Some(Updates::default()));
        let (send, recv) = mpsc::channel();
        client.on_refresh(Arc::new(move || send.send(()).unwrap()));
        let updates = client.updates.clone().unwrap();
        let (a, _b) = UnixStream::pair()?;
        let mut interest = updates.subscribe(&a)?;
        let stage = |client: &mut Client, key| {
            let status = Arc::new(AtomicU8::new(ARMED));
            client.pending.insert(key, Watch { status: status.clone(), socket: None, _address: None });
            client.seen.insert(key);
            status
        };
        client.rendering(true);
        let original = stage(&mut client, [1; 32]);
        client.rendering(false);
        assert_eq!(original.load(Ordering::Acquire), VISIBLE);
        assert!(interest.changed()?);
        client.rendering(true);
        let provisional = stage(&mut client, [2; 32]);
        notify(&provisional, CHANGED, &client.cancel, client.refresh.as_ref().unwrap());
        client.render_aborted();
        assert_eq!(provisional.load(Ordering::Acquire), RETIRED);
        assert!(connected(&interest.rx));
        assert!(recv.try_recv().is_err());
        notify(&original, CHANGED, &client.cancel, client.refresh.as_ref().unwrap());
        recv.recv_timeout(WAIT)?;
        client.rendering(true);
        let next = stage(&mut client, [2; 32]);
        notify(&next, CHANGED, &client.cancel, client.refresh.as_ref().unwrap());
        assert!(recv.try_recv().is_err());
        client.rendering(false);
        recv.recv_timeout(WAIT)?;
        assert_eq!(original.load(Ordering::Acquire), RETIRED);
        assert!(recv.try_recv().is_err());
        assert!(interest.changed()?);
        drop(client);
        assert!(interest.changed()?);
        Ok(())
    }

    #[test]
    fn a_full_supplier_notifies_every_observer_and_disconnects_all_on_exit() -> Result<()> {
        let updates = Updates::default();
        let (one, mut first) = UnixStream::pair()?;
        let (two, mut second) = UnixStream::pair()?;
        let mut held = (0..MAX_WATCHES).map(|i| updates.subscribe(if i < VIEW_LIMIT { &one } else { &two })).collect::<Result<Vec<_>>>()?;
        assert!(updates.subscribe(&one).is_err());
        updates.changed();
        assert!(held.iter().all(|interest| !connected(&interest.rx)));
        held.remove(0);
        held.push(updates.subscribe(&one)?);
        updates.close();
        for peer in [&mut first, &mut second] {
            peer.set_read_timeout(Some(WAIT))?;
            assert_eq!(peer.read(&mut [0])?, 0);
        }
        assert!(updates.subscribe(&one).is_err());
        Ok(())
    }

    #[test]
    fn a_full_view_keeps_its_results_live_while_another_view_subscribes_and_keys_change() -> Result<()> {
        use std::sync::atomic::AtomicUsize;
        let dir = tempfile::tempdir()?;
        let profile = Profile::new(Some(&dir.path().join("p")))?;
        let revision = packages(&profile)?;
        let store = Store::open(&profile.records()?)?;
        let ready = broker::bind(&profile, &store, "meter", false, &revision)?;
        let _service = otalk_data::Service::start(&store, &profile.run()?.join("data"))?;
        let mut number = prepare(&profile, "meter", ready.version.id, &Scope::default(), "Supplier", "number", &[Value::from(0)], false)?;
        let amount = prepare(&profile, "meter", ready.version.id, &Scope::default(), "Supplier", "amount", &[], false)?;
        for call in [&number, &amount] {
            store.grant(&ready, &call.access(), Long::Always, crate::profile::now())?;
        }
        let updates = Updates::default();
        let listener = UnixListener::bind(path(&profile, "supplier")?)?;
        let view = || {
            let mut client = Client::new(&ready.program, &revision, Some(Updates::default()));
            let (wake, notices) = mpsc::channel();
            client.on_refresh(Arc::new(move || {
                let _ = wake.send(());
            }));
            (client, notices)
        };
        let latest = Arc::new(AtomicUsize::new(1));
        let (queue, inbox) = mpsc::channel::<Offer>();
        let supplier = latest.clone();
        let worker = thread::spawn(move || {
            for request in inbox {
                let result = (request.authorize)().map(|()| match request.action.as_str() {
                    "number" => request.args[0].clone(),
                    "amount" => Value::from(supplier.load(Ordering::Acquire)),
                    _ => unreachable!(),
                });
                let _ = request.reply.send(result);
            }
        });
        let read = |client: &mut Client, call: &Call, expected: usize| -> Result<_> {
            let (p, listener, tx, updates) = (profile.clone(), listener.try_clone()?, queue.clone(), updates.clone());
            let server = thread::spawn(move || serve(&p, "supplier", &tx, listener.accept().unwrap().0, &updates));
            assert_eq!(client.dispatch(&profile, call.clone())?, expected);
            Ok(server)
        };
        let (mut rows, row_changes) = view();
        rows.rendering(true);
        let mut old = Vec::new();
        for row in 0..VIEW_LIMIT {
            number.args[0] = Value::from(row);
            old.push(read(&mut rows, &number, row)?);
        }
        assert_eq!(rows.dispatch(&profile, amount.clone()).unwrap_err().to_string(), "This view reads too many offered results.");
        rows.rendering(false);
        assert_eq!(rows.reads.len(), VIEW_LIMIT);

        // No row changes or closes. A different window still needs its update.
        let (mut other, changes) = view();
        other.rendering(true);
        let second = read(&mut other, &amount, 1)?;
        other.rendering(false);
        latest.store(2, Ordering::Release);
        updates.changed();
        changes.recv_timeout(WAIT)?;
        assert!(row_changes.try_recv().is_err());
        assert!(rows.reads.values().all(|watch| watch.state() == ARMED));
        second.join().unwrap();
        drop(other);

        // The previous rows stay live until this frame commits. The new
        // answer can change before the replacement reaches the screen.
        rows.rendering(true);
        let replacement = read(&mut rows, &amount, 2)?;
        latest.store(3, Ordering::Release);
        updates.changed();
        rows.rendering(false);
        row_changes.recv_timeout(WAIT)?;
        replacement.join().unwrap();
        for server in old {
            server.join().unwrap();
        }
        rows.rendering(true);
        let latest = read(&mut rows, &amount, 3)?;
        rows.rendering(false);
        drop(rows);
        latest.join().unwrap();
        drop(queue);
        worker.join().unwrap();
        Ok(())
    }

    #[test]
    fn a_change_followed_by_close_waits_for_the_next_bind() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let profile = Profile::new(Some(&dir.path().join("p")))?;
        let revision = packages(&profile)?;
        let store = Store::open(&profile.records()?)?;
        let ready = broker::bind(&profile, &store, "meter", false, &revision)?;
        let call = prepare(&profile, "meter", ready.version.id, &Scope::default(), "Supplier", "amount", &[], false)?;
        let address = path(&profile, "supplier")?;
        let listener = UnixListener::bind(&address)?;
        let mut client = Client::new(&ready.program, &revision, Some(Updates::default()));
        let (wake, notices) = mpsc::channel();
        client.on_refresh(Arc::new(move || {
            let _ = wake.send(());
        }));
        let server = thread::spawn(move || -> Result<()> {
            let (mut socket, _) = listener.accept()?;
            let request: Call = crate::wire::receive(&socket)?;
            assert!(request.observe);
            crate::wire::send(&socket, &Reply::Ok(Answer { value: Value::from(1), observing: true }))?;
            socket.write_all(&[CHANGED])?;
            Ok(())
        });
        client.rendering(true);
        assert_eq!(client.dispatch(&profile, call.clone())?, 1);
        client.rendering(false);
        notices.recv_timeout(WAIT)?;
        server.join().unwrap()?;
        crate::profile::remove_socket(&address)?;
        client.rendering(true);
        let missing = client.dispatch(&profile, call).unwrap_err();
        client.rendering(false);
        assert_eq!(missing.to_string(), "Open Supplier first.");
        let _restarted = UnixListener::bind(address)?;
        notices.recv_timeout(WAIT)?;
        Ok(())
    }

    #[test]
    fn cancelling_an_offer_interrupts_a_full_accept_queue() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let profile = Profile::new(Some(&dir.path().join("p")))?;
        packages(&profile)?;
        let call = prepare(&profile, "meter", 1, &Scope::default(), "Supplier", "amount", &[], false)?;
        let address = path(&profile, "supplier")?;
        let listener = UnixListener::bind(&address)?;
        // SAFETY: the live listener owns the descriptor. A zero backlog
        // leaves room for one connection on Linux.
        assert_eq!(unsafe { libc::listen(listener.as_raw_fd(), 0) }, 0);
        let _queued = UnixStream::connect(&address)?;
        let deadline = std::time::Instant::now() + Duration::from_millis(80);
        assert_eq!(connect(&address, &AtomicBool::new(false), deadline).unwrap_err().kind(), io::ErrorKind::TimedOut);
        let cancel = Arc::new(AtomicBool::new(false));
        let stop = cancel.clone();
        let (tx, rx) = mpsc::channel();
        let worker = thread::spawn(move || {
            let _ = tx.send(request(&profile, call, &stop, false));
        });
        assert!(matches!(rx.recv_timeout(Duration::from_millis(80)), Err(mpsc::RecvTimeoutError::Timeout)));
        cancel.store(true, Ordering::Release);
        let reply = rx.recv_timeout(Duration::from_secs(2));
        drop(listener);
        worker.join().unwrap();
        let error = reply?.unwrap_err();
        assert_eq!(error.downcast_ref::<io::Error>().unwrap().kind(), io::ErrorKind::ConnectionAborted);
        Ok(())
    }

    #[test]
    fn read_changes_wake_one_window_and_queued_commands_check_the_caller() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let profile = Profile::new(Some(&dir.path().join("p")))?;
        let revision = packages(&profile)?;
        let store = Store::open(&profile.records()?)?;
        let ready = broker::bind(&profile, &store, "meter", false, &revision)?;
        let _service = otalk_data::Service::start(&store, &profile.run()?.join("data"))?;
        let read = prepare(&profile, "meter", ready.version.id, &Scope::default(), "Supplier", "amount", &[], false)?;
        let bump = prepare(&profile, "meter", ready.version.id, &Scope::default(), "Supplier", "bump", &[], true)?;
        let mut client = Client::new(&ready.program, &revision, Some(Updates::default()));
        let (wake, notices) = mpsc::channel();
        client.on_refresh(Arc::new(move || {
            let _ = wake.send(());
        }));
        let supplier = store.bound("supplier")?.program.clone();
        let (queue, inbox) = mpsc::channel::<Offer>();
        let (sent, received) = mpsc::channel();
        let origin = broker::caller_key("meter", &revision);
        let updates = Updates::default();
        let changed = updates.clone();
        let worker = thread::spawn(move || {
            let mut runtime = otalk_runtime::Runtime::new(supplier).unwrap();
            let mut publish_first = true;
            for message in inbox {
                assert_eq!(message.caller, origin);
                let result = (message.authorize)().and_then(|()| runtime.offer_from(&origin, &message.action, &message.args).map_err(|e| e.to_string()));
                if let Ok(value) = &result {
                    sent.send((message.action, value.clone())).unwrap();
                    if message.acts && publish_first {
                        publish_first = false;
                        changed.changed();
                    }
                }
                let _ = message.reply.send(result);
            }
            runtime.state()
        });
        let address = path(&profile, "supplier")?;
        let mut safe = Client::new(&ready.program, &revision, None);
        let (started, available) = mpsc::channel();
        safe.on_refresh(Arc::new(move || {
            let _ = started.send(());
        }));
        safe.rendering(true);
        let missing = safe.dispatch(&profile, read.clone()).unwrap_err();
        safe.rendering(false);
        assert_eq!(missing.to_string(), "Open Supplier first.");
        assert_eq!(missing.downcast_ref::<io::Error>().unwrap().kind(), io::ErrorKind::NotFound);
        let listener = UnixListener::bind(&address)?;
        available.recv_timeout(WAIT)?;
        safe.rendering(true);
        safe.rendering(false);
        let accept = |tx: &mpsc::Sender<Offer>| -> Result<_> {
            let (tx, listener, p, updates) = (tx.clone(), listener.try_clone()?, profile.clone(), updates.clone());
            Ok(thread::spawn(move || {
                let (socket, _) = listener.accept().unwrap();
                serve(&p, "supplier", &tx, socket, &updates);
            }))
        };
        let call = |client: &mut Client, call: &Call| -> Result<_> {
            let server = accept(&queue)?;
            Ok((client.dispatch(&profile, call.clone()), server))
        };
        let next = || -> Result<_> { Ok(received.recv_timeout(WAIT)?) };
        let finish = |server: thread::JoinHandle<()>| server.join().expect("offer server");
        let mut incompatible = read.clone();
        incompatible.signature.push_str(" changed");
        assert!(client.dispatch(&profile, incompatible).is_err());
        assert!(call(&mut client, &read)?.0.is_err());
        store.grant(&ready, &read.access(), Long::Once, crate::profile::now())?;
        client.rendering(true);
        assert_eq!(call(&mut client, &read)?.0?, 0);
        client.rendering(false);
        assert_eq!(next()?, ("amount".into(), Value::from(0)));
        assert!(client.reads.is_empty());
        assert!(call(&mut client, &read)?.0.is_err());
        store.grant(&ready, &read.access(), Long::Always, crate::profile::now())?;
        store.grant(&ready, &bump.access(), Long::Always, crate::profile::now())?;
        assert_eq!(call(&mut safe, &read)?.0?, 0);
        assert_eq!(next()?.1, 0);
        let mut layer = read.clone();
        layer.scope.layer = "filter".into();
        assert!(call(&mut client, &layer)?.0.is_err());
        client.rendering(true);
        let (value, watch) = call(&mut client, &read)?;
        assert_eq!(value?, 0);
        client.rendering(false);
        assert_eq!(next()?.1, 0);
        client.rendering(true);
        let (value, second) = call(&mut client, &read)?;
        assert_eq!(value?, 0);
        client.rendering(false);
        assert_eq!(next()?.1, 0);
        finish(second);
        assert_eq!(client.reads.len(), 1);
        updates.changed();
        assert_eq!(next()?.1, 0);
        assert!(notices.try_recv().is_err());
        call(&mut client, &bump)?.0?;
        assert_eq!(next()?.0, "bump");
        assert_eq!(next()?.1, 1);
        notices.recv_timeout(WAIT)?;
        finish(watch);
        assert!(notices.try_recv().is_err());
        client.rendering(true);
        let (value, watch) = call(&mut client, &read)?;
        assert_eq!(value?, 1);
        assert_eq!(next()?.1, 1);
        client.rendering(false);
        // The second command changes state before its picture arrives.
        // A redraw sees the new value first. Retire the old observation.
        call(&mut client, &bump)?.0?;
        assert_eq!(next()?.0, "bump");
        client.rendering(true);
        assert_eq!(call(&mut client, &read)?.0?, 2);
        assert_eq!(next()?.1, 2);
        assert!(notices.try_recv().is_err());
        client.rendering(false);
        notices.recv_timeout(WAIT)?;
        finish(watch);
        client.rendering(true);
        let (value, watch) = call(&mut client, &read)?;
        assert_eq!(value?, 2);
        assert_eq!(next()?.1, 2);
        client.rendering(false);
        store.revoke(&ready, &read.access())?;
        updates.changed();
        notices.recv_timeout(WAIT)?;
        finish(watch);
        client.rendering(true);
        assert!(call(&mut client, &read)?.0.is_err());
        client.rendering(false);
        assert!(client.reads.is_empty());

        // Stop the caller while a command is queued on the recipient.
        let (hold, held) = mpsc::channel();
        let delayed = accept(&hold)?;
        let cancel = client.cancel.clone();
        let message = thread::scope(|scope| -> Result<Offer> {
            let result = scope.spawn(|| client.dispatch(&profile, bump.clone()));
            let message = held.recv_timeout(WAIT)?;
            cancel.store(true, Ordering::Release);
            assert!(result.join().unwrap().is_err());
            Ok(message)
        })?;
        assert!((message.authorize)().is_err());
        drop(message.reply);
        finish(delayed);

        // The original socket closes. A later bind wakes the window
        // without a timer or an attempted background launch.
        cancel.store(false, Ordering::Release);
        store.grant(&ready, &read.access(), Long::Always, crate::profile::now())?;
        client.rendering(true);
        let (value, watch) = call(&mut client, &read)?;
        assert_eq!(value?, 2);
        assert_eq!(next()?.1, 2);
        client.rendering(false);
        crate::profile::remove_socket(&address)?;
        client.reads.values().next().unwrap().socket.as_ref().unwrap().0.shutdown(Shutdown::Both)?;
        notices.recv_timeout(WAIT)?;
        finish(watch);
        client.rendering(true);
        assert!(client.dispatch(&profile, read.clone()).is_err());
        client.rendering(false);
        let restarted = UnixListener::bind(&address)?;
        notices.recv_timeout(WAIT)?;
        let (p, tx) = (profile.clone(), queue.clone());
        let watch = thread::spawn(move || serve(&p, "supplier", &tx, restarted.accept().unwrap().0, &updates));
        client.rendering(true);
        assert_eq!(client.dispatch(&profile, read.clone())?, 2);
        assert_eq!(next()?.1, 2);
        client.rendering(false);
        drop(client);
        finish(watch);
        let registry = profile.registry();
        assert!(registry.remove("supplier").is_err());
        registry.remove("meter")?;
        registry.remove("supplier")?;
        assert!(read.source(&profile).is_err());
        drop(queue);
        assert_eq!(worker.join().ok().context("supplier failed")?["count"], 2);
        Ok(())
    }
}
