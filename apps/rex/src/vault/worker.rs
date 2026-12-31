use super::{
    Action, Cancel, Client, Delivery, Failure, PickerId, Service, SourceState, Status,
    hosts::{self, Destination, Hub, Pin},
    passwords::{self, Choices, Linked},
    permission::{Picker, Stamp},
};
use olo_rex_link::vault::Receipt;
use olo_secret_vault::{Change, Error, Key, Scope, Snapshot, Source, Vault};
use std::{
    collections::{HashMap, HashSet},
    os::unix::ffi::OsStrExt,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex, OnceLock, Weak,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use tokio::{
    runtime::Handle,
    sync::{mpsc, oneshot, watch},
    task::AbortHandle,
};
use zeroize::Zeroizing;

#[cfg(test)]
#[path = "worker_tests.rs"]
mod tests;

type Reply = oneshot::Sender<Result<(), Failure>>;
type Inbox = mpsc::WeakUnboundedSender<Event>;

pub(super) enum Event {
    Input(u64, Action, Arc<Cancel>, Reply),
    Linked(Arc<Cancel>, Result<Linked, Failure>),
    Access,
    Dismiss(PickerId),
    Lock,
    Unlock(watch::Receiver<(bool, u64)>, u64),
    Keyring,
    Passwords,
    Hosts,
    Saved(hosts::Saved),
    Expiry,
    Delivered(Pin, u64, tokio::task::Id, Option<Receipt>),
}

fn now() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_secs()
}

fn post(queue: &Inbox, event: Event) {
    if let Some(queue) = queue.upgrade() {
        let _ = queue.send(event);
    }
}

struct Open {
    vault: Vault,
    host_root: Key,
}

impl Open {
    fn load(path: &Path, owner: &str, create: bool) -> Result<Option<Self>, Failure> {
        use olo_system::secrets;
        let exists = Vault::exists(path, owner)?;
        if !exists && !create {
            return Ok(None);
        }
        if secrets::locked() {
            return Err(Failure::Keyring);
        }
        let attrs = [("application", "olo-otalk"), ("purpose", "secrets-vault"), ("owner", owner)];
        let key = match secrets::find(&attrs).map_err(|_| Failure::Keyring)? {
            Some(bytes) => {
                let bytes = Zeroizing::new(bytes);
                if bytes.len() != 32 {
                    return Err(Failure::Keyring);
                }
                let mut data = Zeroizing::new([0; 32]);
                data.copy_from_slice(&bytes);
                Key::new(data)
            }
            None if exists => return Err(Failure::Keyring),
            None => {
                let key = Key::generate()?;
                secrets::put("OTalk Secrets Vault", &attrs, None, key.bytes()).map_err(|_| Failure::Keyring)?;
                key
            }
        };
        let host_root = Key::new(Zeroizing::new(blake3::derive_key("Olo Rex offline vault host keys v1", key.bytes())));
        Ok(Some(Self { vault: Vault::new(path, owner, key)?, host_root }))
    }

    fn host_key(&self, host: &str) -> Key {
        let mut key = Zeroizing::new([0; 32]);
        blake3::Hasher::new_keyed(self.host_root.bytes()).update(host.as_bytes()).finalize_xof().fill(&mut *key);
        Key::new(key)
    }
}

struct Pending {
    revision: u64,
    stamp: Stamp,
    cancel: Arc<Cancel>,
    reply: Reply,
}

struct Attempt {
    pin: Pin,
    label: Option<String>,
    revision: u64,
    state: Delivery,
    protected: Option<bool>,
    correcting: bool,
    abort: AbortHandle,
}

impl Drop for Attempt {
    fn drop(&mut self) {
        self.abort.abort();
    }
}

#[derive(Default)]
struct Running(Mutex<Vec<Weak<Cancel>>>);

impl Running {
    fn register(&self, cancel: &Arc<Cancel>) {
        let mut jobs = self.0.lock().unwrap_or_else(|e| e.into_inner());
        jobs.retain(|job| job.strong_count() > 0);
        jobs.push(Arc::downgrade(cancel));
    }

    fn stop(&self) {
        let jobs = std::mem::take(&mut *self.0.lock().unwrap_or_else(|e| e.into_inner()));
        for job in jobs.into_iter().filter_map(|job| job.upgrade()) {
            job.stop();
        }
    }
}

impl Status {
    fn redact(&mut self, reason: Failure) {
        self.items.clear();
        self.audit.clear();
        self.removed_labels.0.clear();
        self.picker_id = None;
        self.passwords = None;
        self.link_allowed = false;
        self.source = SourceState::Locked;
        self.busy = false;
        self.locked = true;
        self.error = Some(reason);
        for host in &mut self.hosts {
            host.sessions.clear();
            if host.state == Delivery::Sending {
                host.state = Delivery::Pending;
                host.pending = true;
            }
        }
    }
}

struct Worker {
    root: PathBuf,
    app: String,
    owner: String,
    hub: Option<Hub>,
    rt: Handle,
    queue: Inbox,
    publish: watch::Sender<Status>,
    status: Status,
    locked: Arc<AtomicBool>,
    running: Arc<Running>,
    hosts_pending: Arc<AtomicBool>,
    open: Option<Open>,
    data: Snapshot,
    choices: Choices,
    picker: Arc<Picker>,
    selected: Option<Stamp>,
    access: Stamp,
    import: Option<Pending>,
    destinations: Vec<Destination>,
    attempts: HashMap<String, Attempt>,
    timer: Option<(u64, AbortHandle)>,
    source_watch: Option<olo_kit::watch::Watch>,
    saved: Option<hosts::Saved>,
    removed: HashSet<String>,
}

fn owner(app: &str, root: &Path) -> String {
    let mut hash = blake3::Hasher::new();
    hash.update(app.as_bytes()).update(&[0]).update(root.as_os_str().as_bytes());
    let kind = if app == "rex" { "rex" } else { "app" };
    format!("{kind}/{}", hash.finalize().to_hex())
}

fn channel(root: PathBuf, app: String, rt: Handle, hub: Option<Hub>, access: olo_kit::app_access::RememberedAccess) -> (Client, Worker, mpsc::UnboundedReceiver<Event>) {
    let owner = owner(&app, &root);
    let picker = Arc::new(Picker::new(access, owner.clone(), hub.is_none()));
    let (events, rx) = mpsc::unbounded_channel();
    let (publish, status) = watch::channel(Status { busy: true, locked: true, ..Status::default() });
    let client = Arc::new(Service { events, status, rt: rt.clone(), hosts_pending: Arc::new(AtomicBool::new(false)), picker: picker.clone() });
    let worker = Worker {
        owner,
        app: app.strip_prefix("installed/").unwrap_or(&app).to_owned(),
        root,
        hub,
        rt,
        queue: client.events.downgrade(),
        publish,
        status: Status { locked: true, ..Status::default() },
        locked: Arc::new(AtomicBool::new(true)),
        running: Arc::new(Running::default()),
        hosts_pending: client.hosts_pending.clone(),
        open: None,
        data: Snapshot::default(),
        choices: Choices::new(),
        selected: None,
        access: picker.stamp(),
        picker,
        import: None,
        destinations: Vec::new(),
        attempts: HashMap::new(),
        timer: None,
        source_watch: None,
        saved: None,
        removed: HashSet::new(),
    };
    (client, worker, rx)
}

// A private picker on the ordinary service channel. No vault files, desktop watchers or keyring.
#[cfg(test)]
pub(crate) fn test_picker(rt: Handle, initial: Status, passwords: Vec<super::Password>) -> Client {
    let (client, worker, mut events) = channel(PathBuf::new(), "fixture".into(), rt.clone(), None, Default::default());
    let publish = worker.publish;
    publish.send_replace(initial);
    rt.spawn(async move {
        while let Some(event) = events.recv().await {
            if let Event::Input(_, Action::LoadPasswords(id), _, reply) = event {
                publish.send_modify(|s| {
                    s.picker_id = Some(id);
                    s.passwords = Some(passwords.clone());
                });
                let _ = reply.send(Ok(()));
            }
        }
    });
    client
}

pub(super) fn spawn(root: PathBuf, app: String, rt: Handle, hub: Option<Hub>, access: olo_kit::app_access::RememberedAccess) -> Client {
    let (client, mut worker, mut rx) = channel(root, app, rt, hub, access);
    let _ = std::thread::Builder::new().name("vault".into()).spawn(move || {
        if !worker.root.is_absolute() || olo_xdg::screen().is_some() || (worker.hub.is_some() && (crate::alternate::personal() || crate::server::demo_mode())) {
            worker.status.error = Some(Failure::Refused);
            worker.publish.send_replace(worker.status);
            return;
        }
        let power = worker.follow_lock();
        let queue = worker.queue.clone();
        let _keyring = olo_kit::watch::watch([olo_xdg::runtime_dir().join("olo-secrets.json")], move |_| post(&queue, Event::Keyring));
        while let Some(event) = rx.blocking_recv() {
            worker.handle(event);
        }
        power.abort();
        worker.close(Failure::Locked);
    });
    client
}

impl Worker {
    fn follow_lock(&self) -> AbortHandle {
        // Count locks so a quick unlock cannot skip the intervening
        // cancellation when the receiver has yet to run.
        static LOCK: OnceLock<watch::Sender<(bool, u64)>> = OnceLock::new();
        let mut lock = LOCK
            .get_or_init(|| {
                let tx = watch::channel((true, 0_u64)).0;
                let send = tx.clone();
                olo_kit::settings::watch_power(move |power| {
                    send.send_if_modified(|(state, generation)| {
                        if *state == power.locked {
                            return false;
                        }
                        *state = power.locked;
                        if *state {
                            *generation = generation.wrapping_add(1);
                        }
                        true
                    });
                });
                tx
            })
            .subscribe();
        let (locked, queue, running, publish) = (self.locked.clone(), self.queue.clone(), self.running.clone(), self.publish.clone());
        self.rt
            .spawn(async move {
                let mut seen = 0;
                loop {
                    let (state, generation) = *lock.borrow_and_update();
                    if state || generation != seen {
                        locked.store(true, Ordering::Release);
                        running.stop();
                        publish.send_modify(|status| status.redact(Failure::Locked));
                        post(&queue, Event::Lock);
                    }
                    if !state {
                        post(&queue, Event::Unlock(lock.clone(), generation));
                    }
                    seen = generation;
                    if lock.changed().await.is_err() {
                        break;
                    }
                }
            })
            .abort_handle()
    }

    fn follow_passwords(&mut self) -> Result<(), Failure> {
        if self.source_watch.is_none() {
            let queue = self.queue.clone();
            self.source_watch =
                olo_kit::watch::watch([olo_keychain::socket_path(), olo_keychain::unlock_path(), olo_keychain::rex::lock_path(), olo_kit::config_dir().join("passwords.vault")], move |_| {
                    post(&queue, Event::Passwords)
                });
        }
        self.source_watch.as_ref().map(|_| ()).ok_or(Failure::Passwords)
    }

    fn bump(&mut self) {
        self.status.revision = self.status.revision.wrapping_add(1);
    }

    fn available(&self) -> Result<(), Failure> {
        if self.locked.load(Ordering::Acquire) {
            return Err(Failure::Locked);
        }
        if self.status.locked {
            return Err(Failure::Keyring);
        }
        Ok(())
    }

    fn close(&mut self, reason: Failure) {
        self.attempts.clear();
        self.open = None;
        self.source_watch = None;
        self.selected = None;
        self.choices.clear();
        self.data = Snapshot::default();
        self.destinations.clear();
        self.running.stop();
        self.status.redact(reason);
        self.status.lock_epoch = self.status.lock_epoch.wrapping_add(1);
        if let Some(pending) = self.import.take() {
            pending.cancel.stop();
            let _ = pending.reply.send(Err(reason));
        }
        self.bump();
    }

    fn load(&mut self, create: bool) -> Result<(), Failure> {
        if self.locked.load(Ordering::Acquire) {
            return Err(Failure::Locked);
        }
        if self.open.is_none() {
            self.open = Open::load(&self.root, &self.owner, create)?;
            if self.open.is_some() {
                self.picker.retire();
            }
        }
        self.status.locked = false;
        self.status.error = None;
        self.data = match &self.open {
            Some(open) => open.vault.snapshot()?,
            None => Snapshot::default(),
        };
        self.status.source = SourceState::Unknown;
        self.bump();
        Ok(())
    }

    fn update_source(&mut self, result: Result<(), Failure>) -> Result<(), Failure> {
        let source = match result {
            Ok(()) => SourceState::Available,
            Err(Failure::PasswordsLocked) => SourceState::Locked,
            Err(_) => SourceState::Unavailable,
        };
        if self.status.source != source {
            self.status.source = source;
            self.bump();
        }
        result
    }

    fn refresh(&mut self, cancel: &Cancel) -> Result<(), Failure> {
        let Some(open) = self.open.as_ref() else { return Ok(()) };
        if !self.data.items.iter().any(|item| item.source != Source::Custom) {
            return Ok(());
        }
        let (revision, links) = open.vault.links()?;
        self.follow_passwords()?;
        let change = passwords::refresh(&self.owner, &links, cancel)?;
        self.available()?;
        let data = self.open.as_ref().ok_or(Failure::Locked)?.vault.apply(revision, change, now(), &cancel.stopped)?;
        if data.revision != self.data.revision {
            self.bump();
        }
        self.data = data;
        Ok(())
    }

    fn refresh_links(&mut self, cancel: &Cancel) -> Result<(), Failure> {
        if self.data.items.iter().all(|i| i.source == Source::Custom) {
            return Ok(());
        }
        let result = self.refresh(cancel);
        self.update_source(result)
    }

    fn discover(&mut self) {
        let Some(hub) = &self.hub else { return };
        let current = hosts::catalog(hub, &self.data);
        if current != self.destinations {
            self.destinations = current;
            self.attempts.retain(|_, attempt| self.destinations.iter().any(|d| d.pin.as_ref() == Some(&attempt.pin)));
            self.bump();
        }
    }

    fn validate(&self, change: &Change) -> Result<(), Failure> {
        match change {
            Change::Refresh { .. } | Change::SetHosts { .. } => return Err(Failure::Refused),
            Change::Add(entries) if entries.iter().any(|item| item.source != Source::Custom || item.capability.is_some()) => return Err(Failure::Refused),
            Change::Share { ids, grant } => {
                if self.hub.is_none() {
                    return Err(Failure::Refused);
                }
                if !self.status.ready {
                    return Err(Failure::Busy);
                }
                if self.status.source != SourceState::Available && self.data.items.iter().any(|item| item.source != Source::Custom && ids.contains(&item.id)) {
                    return Err(if self.status.source == SourceState::Locked { Failure::PasswordsLocked } else { Failure::Passwords });
                }
                let valid = match &grant.scope {
                    Scope::Everywhere => true,
                    Scope::Host { host } => self.destinations.iter().any(|d| d.pin.is_some() && !d.row.paused && d.row.id == *host),
                    Scope::Session { host, session } => self.destinations.iter().any(|d| d.pin.is_some() && !d.row.paused && d.row.id == *host && d.row.sessions.iter().any(|s| s.id == *session)),
                };
                if !valid {
                    return Err(Failure::Target);
                }
            }
            _ => {}
        }
        Ok(())
    }

    fn verify_resume(&mut self, ids: &[String], cancel: &Cancel) -> Result<(), Failure> {
        let revision = self.status.revision;
        let at = now();
        let selected: HashMap<_, _> = self.destinations.iter().filter(|d| ids.contains(&d.row.id)).map(|d| (d.row.id.as_str(), &d.row.sessions)).collect();
        let affected = self.data.items.iter().any(|item| {
            item.source != Source::Custom
                && item.grants.iter().any(|grant| {
                    grant.active(at)
                        && match &grant.scope {
                            Scope::Everywhere => true,
                            Scope::Host { host } => selected.contains_key(host.as_str()),
                            // A session ID includes the Rex server instance. A new
                            // session can reuse the old label and local number.
                            Scope::Session { host, session } => selected.get(host.as_str()).is_some_and(|sessions| sessions.iter().any(|s| s.id == *session)),
                        }
                })
        });
        if affected {
            if self.status.source != SourceState::Available {
                return Err(if self.status.source == SourceState::Locked { Failure::PasswordsLocked } else { Failure::Passwords });
            }
            // Passwords and the host inventory can change while a person
            // reviews these grants. Check again before saving the policy.
            self.refresh_links(cancel)?;
            self.discover();
        }
        // The expiry notification and click can arrive in either order.
        if self.status.revision != revision || self.timer.as_ref().is_some_and(|(until, _)| *until <= now()) {
            return Err(Error::Conflict.into());
        }
        Ok(())
    }

    fn save(&mut self, change: Change, cancel: &Cancel) -> Result<(), Failure> {
        cancel.check()?;
        if self.open.is_none() {
            self.open = Open::load(&self.root, &self.owner, true)?;
        }
        self.available()?;
        let open = self.open.as_ref().ok_or(Failure::Keyring)?;
        let at = now();
        if matches!(&change, Change::Share { grant, .. } if !grant.active(at)) {
            return Err(Failure::ReviewExpired);
        }
        self.data = open.vault.apply(self.data.revision, change, at, &cancel.stopped)?;
        self.bump();
        Ok(())
    }

    fn clear_choices(&mut self) {
        self.selected = None;
        self.status.picker_id = None;
        self.status.link_allowed = false;
        self.choices.clear();
        if self.status.passwords.take().is_some() {
            self.bump();
        }
    }

    fn action(&mut self, action: Action, cancel: &Cancel) -> Result<(), Failure> {
        cancel.check()?;
        match action {
            Action::LoadPasswords(id) => {
                self.clear_choices();
                self.follow_passwords()?;
                let stamp = self.picker.stamp();
                match passwords::list(cancel) {
                    Ok((choices, rows)) => {
                        self.picker.check(stamp)?;
                        self.selected = Some(stamp);
                        self.status.link_allowed = stamp.allowed;
                        self.choices = choices;
                        self.status.picker_id = Some(id);
                        self.status.passwords = Some(rows);
                        self.bump();
                        // Listing candidates does not prove an older link
                        // belongs to the currently open Passwords profile.
                        if self.data.items.iter().all(|i| i.source == Source::Custom) {
                            self.update_source(Ok(()))?;
                        }
                        Ok(())
                    }
                    Err(error) => self.update_source(Err(error)),
                }
            }
            Action::SetHosts { ids, permitted } => {
                if self.hub.is_none() || !self.status.ready || ids.is_empty() || ids.iter().collect::<HashSet<_>>().len() != ids.len() {
                    return Err(Failure::Target);
                }
                for id in &ids {
                    let row = &self.destinations.iter().find(|d| d.row.id == *id).ok_or(Failure::Target)?.row;
                    let confirmed = self.status.hosts.iter().any(|h| h.id == *id && h.can_resume && !h.pending);
                    if (permitted && (!row.can_resume || !confirmed)) || (!permitted && !row.can_pause && !row.paused) {
                        return Err(Failure::Target);
                    }
                }
                if permitted {
                    self.verify_resume(&ids, cancel)?;
                }
                self.save(Change::SetHosts { ids: ids.clone(), permitted }, cancel)?;
                for id in ids {
                    self.attempts.remove(&id);
                }
                Ok(())
            }
            Action::Change(change) | Action::SaveDraft { change, .. } => {
                self.validate(&change)?;
                self.save(change, cancel)
            }
            Action::Refresh => {
                self.attempts.clear();
                self.load(false)?;
                self.refresh_links(cancel)
            }
            Action::Import(..) => Err(Failure::Refused),
        }
    }

    // The view revision also changes on host discovery and Passwords
    // refreshes. For edits check the entries themselves, including value
    // changes that leave all the visible cells unchanged. Never assume a
    // missing part of the bounded history left those entries alone.
    fn check_draft(&self, epoch: u64, stored: u64, change: &Change) -> Result<(), Failure> {
        if epoch != self.status.lock_epoch {
            return Err(Failure::Locked);
        }
        let updates = match change {
            Change::Add(_) => return Ok(()),
            Change::Update(updates) => updates,
            _ => return Err(Failure::Refused),
        };
        if stored == self.data.revision {
            return Ok(());
        }
        if stored > self.data.revision || self.data.audit.first().is_none_or(|entry| entry.revision > stored) {
            return Err(Failure::DraftChanged);
        }
        let edited = updates.iter().map(|update| update.id.as_str()).collect::<HashSet<_>>();
        let mut last = stored;
        for entry in self.data.audit.iter().filter(|entry| entry.revision > stored) {
            if entry.revision.saturating_sub(last) > 1 || entry.ids.iter().any(|id| edited.contains(id.as_str())) {
                return Err(Failure::DraftChanged);
            }
            last = entry.revision;
        }
        if last == self.data.revision { Ok(()) } else { Err(Failure::DraftChanged) }
    }

    fn begin(&mut self, revision: u64, action: Action, cancel: Arc<Cancel>, reply: Reply) -> Option<(Reply, Result<(), Failure>)> {
        self.discover();
        if self.import.is_some() {
            return Some((reply, Err(Failure::Busy)));
        }
        if let Action::SaveDraft { lock_epoch, stored_revision, change } = &action {
            if let Err(problem) = self.check_draft(*lock_epoch, *stored_revision, change) {
                return Some((reply, Err(problem)));
            }
        } else if revision != self.status.revision && !matches!(action, Action::Refresh) {
            return Some((reply, Err(Error::Conflict.into())));
        }
        if !matches!(action, Action::Refresh)
            && let Err(e) = self.available()
        {
            return Some((reply, Err(e)));
        }
        if let Err(e) = cancel.check() {
            return Some((reply, Err(e)));
        }
        self.status.busy = true;
        self.status.error = None;
        self.running.register(&cancel);
        if let Action::Import(id, ids) = action {
            let Some(stamp) = self.selected else { return Some((reply, Err(Error::Conflict.into()))) };
            let selected = self.picker.register(stamp, &cancel).and_then(|_| passwords::select(std::mem::take(&mut self.choices), ids));
            self.clear_choices();
            let selected = match selected {
                Ok(selected) => selected,
                Err(error) => return Some((reply, Err(error))),
            };
            let (queue, owner, app) = (self.queue.clone(), self.owner.clone(), self.app.clone());
            self.status.picker_id = Some(id);
            self.status.link_allowed = stamp.allowed;
            self.import = Some(Pending { revision: self.status.revision, stamp, cancel: cancel.clone(), reply });
            let picker = self.picker.clone();
            self.rt.spawn_blocking(move || {
                let linked = passwords::link(owner, app, &picker, stamp, selected, &cancel);
                post(&queue, Event::Linked(cancel, linked));
            });
            return None;
        }
        if matches!(action, Action::LoadPasswords(_)) {
            self.clear_choices();
        }
        self.report();
        Some((reply, self.action(action, &cancel)))
    }

    fn complete_link(&mut self, result: Result<Linked, Failure>) -> Option<(Reply, Result<(), Failure>)> {
        let pending = self.import.take()?;
        self.status.picker_id = None;
        self.status.link_allowed = false;
        let result = result.and_then(|linked| {
            self.available()?;
            if pending.revision != self.status.revision {
                return Err(Error::Conflict.into());
            }
            let picker = self.picker.clone();
            picker.commit(pending.stamp, linked.receipt, &pending.cancel, || self.save(linked.change, &pending.cancel))?;
            // The import committed. A stale older approval is a separate
            // sync failure and must not report the new selection as lost.
            self.status.error = self.refresh_links(&pending.cancel).err();
            Ok(())
        });
        Some((pending.reply, result))
    }

    fn source_changed(&mut self) -> Result<(), Failure> {
        self.clear_choices();
        let cancel = Arc::new(Cancel::default());
        self.running.register(&cancel);
        self.refresh_links(&cancel)
    }

    fn reload(&mut self) {
        if let Err(error) = self.load(false) {
            self.close(error);
        } else if let Err(error) = self.source_changed() {
            self.status.error = Some(error);
        }
    }

    fn handle(&mut self, event: Event) {
        let mut completion = None;
        match event {
            Event::Lock => self.close(Failure::Locked),
            Event::Unlock(power, generation) => {
                // Keep inputs blocked until this worker has retired the
                // old revision. A later lock invalidates a queued unlock.
                let current = power.borrow();
                if *current != (false, generation) {
                    return;
                }
                self.locked.store(false, Ordering::Release);
                drop(current);
                self.reload();
            }
            Event::Keyring if !self.locked.load(Ordering::Acquire) => {
                if olo_system::secrets::locked() {
                    self.close(Failure::Keyring);
                } else if self.status.locked {
                    self.reload();
                }
            }
            Event::Keyring => {}
            Event::Input(_, Action::Import(id, _), _, reply) if self.status.picker_id.as_ref() != Some(&id) => {
                // A stale request must not consume the replacement list
                // or reload the vault in the window that owns it.
                let _ = reply.send(Err(Error::Conflict.into()));
                return;
            }
            Event::Input(revision, action, cancel, reply) => completion = self.begin(revision, action, cancel, reply),
            Event::Linked(cancel, result) => {
                if self.import.as_ref().is_some_and(|pending| Arc::ptr_eq(&pending.cancel, &cancel)) {
                    completion = self.complete_link(result);
                }
            }
            Event::Access => {
                let access = self.picker.stamp();
                if self.access == access {
                    return;
                }
                self.access = access;
                if self.selected.is_some_and(|previous| previous != access) {
                    self.clear_choices();
                }
                if self.available().is_ok() && self.open.is_some() {
                    self.picker.retire();
                }
            }
            Event::Dismiss(id) => {
                if self.status.picker_id.as_ref() != Some(&id) || self.status.passwords.is_none() {
                    return;
                }
                self.clear_choices();
            }
            Event::Passwords if self.available().is_ok() => {
                self.status.error = self.source_changed().err();
            }
            Event::Passwords => {}
            Event::Saved(saved) => {
                // A rename supplies a label for the next delivery without
                // changing grants or scheduling an extra upload.
                if let Some(before) = self.saved.replace(saved) {
                    let slots = &self.saved.as_ref().unwrap().slots;
                    if &before.slots == slots {
                        return;
                    }
                    self.removed.extend(before.slots.difference(slots).cloned());
                }
            }
            Event::Hosts => {
                self.hosts_pending.store(false, Ordering::Release);
                if self.open.is_none() && self.publish.receiver_count() <= 1 {
                    return;
                }
            }
            Event::Expiry => {
                self.timer.take();
                self.bump();
            }
            Event::Delivered(pin, revision, job, result) => {
                if let Err(error) = self.delivered(pin, revision, job, result) {
                    self.status.error = Some(error);
                }
            }
        }
        if let Some((_, result)) = &completion {
            if self.import.is_none() {
                self.status.busy = false;
            }
            if let Err(error) = result {
                if *error == Failure::Vault(Error::Conflict) {
                    self.reload();
                }
                if !matches!(*error, Failure::DraftChanged | Failure::ReviewExpired) {
                    self.status.error = (*error != Failure::Vault(Error::Cancelled)).then_some(*error);
                }
            }
        }
        if self.locked.load(Ordering::Acquire) && !self.status.locked {
            self.close(Failure::Locked);
        }
        if !self.status.locked {
            self.discover();
            self.status.ready = self.hub.is_none() || self.saved.is_some();
            if self.status.ready
                && let Err(error) = self.suspend_removed().and_then(|_| self.reconcile())
            {
                self.status.ready = false;
                self.status.error = Some(error);
            }
            self.expiry();
        } else {
            self.expire_hidden();
        }
        self.report();
        if let Some((reply, result)) = completion {
            let _ = reply.send(result);
        }
    }

    fn report(&mut self) {
        if !self.status.locked {
            self.status.stored_revision = self.data.revision;
            self.status.items.clone_from(&self.data.items);
            self.status.audit.clone_from(&self.data.audit);
            if self.status.source != SourceState::Available {
                for item in &mut self.status.items {
                    if item.source != Source::Custom {
                        item.name = olo_kit::words::tr("Linked password").into();
                    }
                }
            }
        }
        self.publish.send_if_modified(|previous| {
            if (self.locked.load(Ordering::Acquire) && !self.status.locked) || *previous == self.status {
                return false;
            }
            previous.clone_from(&self.status);
            true
        });
    }

    fn expire_hidden(&mut self) {
        let at = now();
        for row in &mut self.status.hosts {
            if row.expires.is_some_and(|until| until <= at) {
                row.expires = None;
                row.pending = true;
                if row.state == Delivery::Synced {
                    row.state = Delivery::Pending;
                }
            }
        }
    }

    fn expiry(&mut self) {
        let at = now();
        let next = self.data.items.iter().flat_map(|item| &item.grants).filter_map(|g| g.until).filter(|until| *until > at).min();
        if next == self.timer.as_ref().map(|(at, _)| *at) {
            return;
        }
        if let Some((_, handle)) = self.timer.take() {
            handle.abort();
        }
        if let Some(until) = next {
            let queue = self.queue.clone();
            let handle = self
                .rt
                .spawn(async move {
                    tokio::time::sleep(Duration::from_secs(until.saturating_sub(at))).await;
                    post(&queue, Event::Expiry);
                })
                .abort_handle();
            self.timer = Some((until, handle));
        }
    }

    fn delivered(&mut self, pin: Pin, revision: u64, job: tokio::task::Id, result: Option<Receipt>) -> Result<(), Failure> {
        self.discover();
        let Some(attempt) = self.attempts.get_mut(&pin.id).filter(|a| a.pin == pin && a.revision == revision && a.abort.id() == job) else { return Ok(()) };
        attempt.state = Delivery::Failed;
        let (Some(result), Some(open)) = (result, &self.open) else { return Ok(()) };
        match result {
            Receipt::Stored { protected } => {
                open.vault.acknowledge_with_label(&pin.id, revision, attempt.label.as_deref())?;
                self.data = open.vault.snapshot()?;
                attempt.state = Delivery::Synced;
                attempt.protected = Some(protected);
                attempt.correcting = false;
            }
            Receipt::Conflict { revision: remote, transaction } => {
                // A second conflict while sending the pause needs an explicit
                // retry. Never let two restored desktops loop on replacements.
                if attempt.correcting || self.data.revision != revision {
                    return Err(Error::Conflict.into());
                }
                self.data = open.vault.pause_after_restore(revision, &pin.id, remote, transaction, now())?;
                attempt.correcting = true;
                self.bump();
            }
        }
        Ok(())
    }

    fn plan(&self, host: &str, at: u64) -> Plan {
        let mut plan = Plan::default();
        for item in &self.data.items {
            for grant in &item.grants {
                if !grant.active(at) || !hosts::applies(&grant.scope, host) {
                    continue;
                }
                plan.active = true;
                plan.linked |= item.source != Source::Custom;
                if let Some(until) = grant.until {
                    plan.expires = Some(plan.expires.map_or(until, |previous| until.min(previous)));
                }
            }
        }
        plan
    }

    // The host list comes from a successful, settled settings read.
    // A dropped connection or a host with no sessions is still saved.
    fn suspend_removed(&mut self) -> Result<(), Failure> {
        let Some(saved) = &self.saved else { return Ok(()) };
        let Some(open) = &self.open else {
            self.removed.clear();
            return Ok(());
        };
        if let Some(data) = hosts::apply_saved_membership(&open.vault, &self.data, &saved.slots, &self.removed, now(), &self.locked)? {
            for host in data.hosts.iter().filter(|host| !host.permitted) {
                self.attempts.remove(&host.host);
            }
            self.data = data;
            self.bump();
            self.discover();
        }
        self.removed.clear();
        Ok(())
    }

    fn reconcile(&mut self) -> Result<(), Failure> {
        let Some(hub) = &self.hub else { return Ok(()) };
        let at = now();
        let plans = self.destinations.iter().map(|d| self.plan(&d.row.id, at)).collect::<Vec<_>>();
        let available = self.status.source == SourceState::Available;
        // Set all policy changes first. Each transition advances the disk
        // revision, so every upload below represents the same final revision.
        if let Some(open) = &self.open {
            let revision = self.data.revision;
            for (d, plan) in self.destinations.iter().zip(&plans) {
                let Some(pin) = &d.pin else { continue };
                let include = available || !plan.linked;
                if self.data.hosts.iter().any(|h| h.host == pin.id && h.permitted && h.include_passwords != include) {
                    open.vault.replica_filtered_at(self.data.revision, &pin.id, at, include, true)?;
                    self.data = open.vault.snapshot()?;
                }
            }
            if revision != self.data.revision {
                self.status.revision = self.status.revision.wrapping_add(1);
            }
        }
        let mut rows = Vec::with_capacity(self.destinations.len());
        let mut removed_labels = HashMap::new();
        let revision = self.data.revision;
        let mut tracked = false;
        for (destination, plan) in self.destinations.iter().zip(plans) {
            let mut row = destination.row.clone();
            let prior = self.data.hosts.iter().find(|h| h.host == row.id);
            let include = available || !plan.linked;
            if let Some(host) = prior {
                if row.slots.is_empty()
                    && let Some(label) = host.last_label()
                {
                    removed_labels.insert(row.id.clone(), label.to_owned());
                }
                row.slots.extend(host.aliases.iter().cloned());
                if let Some(slot) = hosts::primary_slot(&host.host) {
                    row.slots.push(slot.to_owned());
                }
            }
            // On reconnect even a saved receipt for an empty copy could
            // belong to a restored backup. Verify it against this broker.
            let last = self.attempts.get(&row.id).filter(|a| Some(&a.pin) == destination.pin.as_ref());
            let verify = prior.is_some() && destination.pin.is_some() && last.is_none_or(|a| a.revision == revision || a.state != Delivery::Synced);
            let needs_copy = verify
                || if row.paused { prior.is_some_and(|h| h.acknowledged.is_none_or(|ack| ack < h.policy_revision)) } else { plan.active || prior.is_some_and(|h| h.acknowledged != Some(revision)) };
            row.tracked = prior.is_some() || (plan.active && destination.pin.is_some());
            row.pending = if row.paused { needs_copy } else { needs_copy && (prior.is_none_or(|h| h.acknowledged != Some(revision)) || !include) };
            row.expires = if row.paused { None } else { plan.expires };
            if needs_copy && let (Some(open), Some(pin)) = (&self.open, &destination.pin) {
                let old = last.filter(|a| a.revision == revision);
                if let Some(attempt) = old {
                    row.state = attempt.state;
                    row.protected = attempt.protected;
                } else if !self.locked.load(Ordering::Acquire) {
                    let replica = if row.paused { open.vault.replica(&row.id, at)? } else { open.vault.replica_filtered_at(revision, &row.id, at, include, true)? };
                    if replica.revision() != revision || self.locked.load(Ordering::Acquire) {
                        return Err(Error::Conflict.into());
                    }
                    tracked |= prior.is_none();
                    let key = open.host_key(&row.id);
                    let upload = olo_rex_link::vault::upload(&replica, &key, pin.server())?;
                    let label = self.saved.as_ref().and_then(|saved| saved.label(pin, hub));
                    let (pin, hub, queue, locked) = (pin.clone(), hub.clone(), self.queue.clone(), self.locked.clone());
                    let target = pin.clone();
                    let abort = self
                        .rt
                        .spawn(async move {
                            let ok = hosts::deliver(&hub, &target, upload, &locked).await;
                            post(&queue, Event::Delivered(target, revision, tokio::task::id(), ok));
                        })
                        .abort_handle();
                    let correcting = last.is_some_and(|a| a.correcting);
                    self.attempts.insert(row.id.clone(), Attempt { pin, label, revision, state: Delivery::Sending, protected: None, correcting, abort });
                    row.state = Delivery::Sending;
                }
                if !row.paused && !include && row.state == Delivery::Synced {
                    row.state = Delivery::Pending;
                }
                row.pending = row.state != Delivery::Synced;
                if row.pending {
                    row.can_resume = false;
                }
            }
            if let (Some(open), Some(_)) = (&self.open, &destination.pin)
                && (needs_copy || prior.is_some())
            {
                for alias in &destination.row.slots {
                    if row.id.starts_with(alias) || prior.is_some_and(|h| h.aliases.contains(alias)) {
                        continue;
                    }
                    open.vault.add_alias(revision, &row.id, alias)?;
                    tracked = true;
                }
            }
            rows.push(row);
        }
        self.status.hosts = rows;
        self.status.removed_labels.0 = removed_labels;
        if tracked && let Some(open) = &self.open {
            self.data = open.vault.snapshot()?;
        }
        Ok(())
    }
}

#[derive(Default)]
struct Plan {
    active: bool,
    linked: bool,
    expires: Option<u64>,
}
