//! One worker follows the trusted Rex profile while the app runs. Native
//! controls can observe names and grants, never values or Passwords approvals.

use crate::hub::RexHub;
use olo_secret_vault::{Audit, Change, Error, Item};
use std::path::PathBuf;
use std::sync::{
    Arc, Mutex, OnceLock,
    atomic::{AtomicBool, Ordering},
};
use tokio::{
    runtime::Handle,
    sync::{mpsc, oneshot, watch},
};

mod hosts;
mod passwords;
mod permission;
mod worker;

#[cfg(test)]
pub(crate) use worker::test_picker;

#[cfg(test)]
mod tests;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum SourceState {
    #[default]
    Unknown,
    Available,
    Locked,
    Unavailable,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Delivery {
    Offline,
    Untrusted,
    Unsupported,
    NeedsSsh,
    HelperOff,
    Unshared,
    Pending,
    Sending,
    Synced,
    Failed,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Session {
    pub id: String,
    pub name: String,
}

// These two captions follow the desktop language. They do not identify a
// new destination. Remote labels, account names and session names do.
#[derive(Clone, Debug, PartialEq, Eq)]
enum HostName {
    Local,
    Removed,
    Named(String),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Host {
    pub id: String,
    name: HostName,
    pub sessions: Vec<Session>,
    pub state: Delivery,
    pub pending: bool,
    pub expires: Option<u64>,
    pub protected: Option<bool>,
    pub paused: bool,
    pub recovering: bool,
    pub can_pause: bool,
    pub can_resume: bool,
    slots: Vec<String>,
    tracked: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Password {
    pub id: String,
    pub name: String,
    pub username: String,
    pub vault: String,
}

#[derive(Clone, Default, PartialEq, Eq)]
pub(crate) struct RemovedLabels(std::collections::HashMap<String, String>);

impl std::fmt::Debug for RemovedLabels {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("RemovedLabels(..)")
    }
}

/// One native request to pick fields. Its identity survives unrelated
/// host changes and is never an app-supplied or persisted identifier.
#[derive(Clone, Debug, Default, Eq)]
pub(crate) struct PickerId(Arc<()>);

impl PartialEq for PickerId {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Status {
    /// Covers the selection and live targets as well as the disk revision.
    pub revision: u64,
    pub items: Vec<Item>,
    pub audit: Vec<Audit>,
    pub hosts: Vec<Host>,
    pub(crate) removed_labels: RemovedLabels,
    pub picker_id: Option<PickerId>,
    pub passwords: Option<Vec<Password>>,
    pub link_allowed: bool,
    pub source: SourceState,
    pub error: Option<Failure>,
    pub busy: bool,
    pub locked: bool,
    /// An editor that missed a brief lock must still discard its draft.
    pub lock_epoch: u64,
    pub stored_revision: u64,
    pub(crate) ready: bool,
}

impl Status {
    /// Windows share a worker. A replacement picker can publish its list
    /// before another window sees the old picker close.
    pub(crate) fn restrict_picker(&mut self, id: Option<&PickerId>) {
        if self.picker_id.as_ref() != id {
            self.passwords = None;
            self.picker_id = None;
            self.link_allowed = false;
        }
    }

    /// The private Host Sync list can show this beside a removed ID.
    /// Permissions and confirmations always use the host itself.
    pub(crate) fn removed_label(&self, id: &str) -> Option<&str> {
        self.removed_labels.0.get(id).map(String::as_str)
    }
}

pub(crate) enum Action {
    SaveDraft { lock_epoch: u64, stored_revision: u64, change: Change },
    LoadPasswords(PickerId),
    Import(PickerId, Vec<String>),
    Change(Change),
    SetHosts { ids: Vec<String>, permitted: bool },
    Refresh,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Failure {
    Vault(Error),
    Keyring,
    Locked,
    Passwords,
    PasswordsLocked,
    Remember,
    Refused,
    Target,
    DraftChanged,
    DraftCleared,
    DurationLimit(u64),
    ReviewExpired,
    Busy,
}

impl From<Error> for Failure {
    fn from(value: Error) -> Self {
        Self::Vault(value)
    }
}

impl Failure {
    pub(crate) fn caption(self) -> String {
        use Error::*;
        olo_kit::words::tr(match self {
            Self::Vault(Invalid) => "Check the name, the value and when sharing ends.",
            Self::Vault(Missing | Conflict) => "The selection changed. Review it and try again.",
            Self::Vault(Duplicate) => "That entry is already in the vault.",
            Self::Vault(Linked) => "Edit this entry in Passwords.",
            Self::Vault(Cancelled) => "Canceled",
            Self::Vault(Denied) | Self::Refused => "The vault refused this request.",
            Self::Vault(Unavailable) => "Couldn’t open or save the vault.",
            Self::Vault(Corrupt) => "Couldn’t verify the encrypted vault.",
            Self::Vault(Limit) => "The selection is too large for the vault.",
            Self::Keyring => "Unlock the login keyring to open the vault.",
            Self::Locked => "Unlock the screen to use the vault.",
            Self::Passwords => "Open Olo Passwords to update linked entries.",
            Self::PasswordsLocked => "Unlock Passwords to update linked entries.",
            Self::Remember => "Couldn’t remember this choice. No fields were linked.",
            Self::Target => "The host or session changed. Choose it again.",
            Self::DraftChanged => "An entry or its access changed. Close this window and choose Edit again to see the latest version.",
            Self::DraftCleared => "The vault closed and cleared this draft.",
            Self::DurationLimit(limit) => return olo_kit::tr!("Enter a number from 1 to {}.", olo_kit::style::integer(limit)),
            Self::ReviewExpired => "The sharing period ended before you approved it. Choose Review to set a new end time.",
            Self::Busy => "Wait for the current vault change to finish.",
        })
        .into()
    }
}

#[derive(Default)]
struct Cancel {
    stopped: AtomicBool,
    socket: Mutex<Option<std::os::unix::net::UnixStream>>,
}

impl Cancel {
    fn stop(&self) {
        self.stopped.store(true, Ordering::Release);
        if let Some(socket) = self.socket.lock().unwrap_or_else(|e| e.into_inner()).take() {
            let _ = socket.shutdown(std::net::Shutdown::Both);
        }
    }

    fn check(&self) -> Result<(), Failure> {
        if self.stopped.load(Ordering::Acquire) { Err(Error::Cancelled.into()) } else { Ok(()) }
    }
}

pub(crate) struct Job {
    cancel: Arc<Cancel>,
    reply: oneshot::Receiver<Result<(), Failure>>,
}

impl Job {
    pub(crate) fn cancel(&self) {
        self.cancel.stop();
    }

    pub(crate) async fn finished(mut self) -> Result<(), Failure> {
        (&mut self.reply).await.unwrap_or(Err(Error::Unavailable.into()))
    }
}

impl Drop for Job {
    fn drop(&mut self) {
        self.cancel();
    }
}

pub(crate) type Client = Arc<Service>;

pub(crate) struct Service {
    events: mpsc::UnboundedSender<worker::Event>,
    status: watch::Receiver<Status>,
    rt: Handle,
    hosts_pending: Arc<AtomicBool>,
    picker: Arc<permission::Picker>,
}

impl Service {
    pub(crate) fn subscribe(&self) -> watch::Receiver<Status> {
        let status = self.status.clone();
        let _ = self.events.send(worker::Event::Hosts);
        status
    }

    pub(crate) fn access_changed(&self) {
        self.picker.cancel_stale();
        let _ = self.events.send(worker::Event::Access);
    }

    pub(crate) fn dismiss_passwords(&self, id: PickerId) {
        let _ = self.events.send(worker::Event::Dismiss(id));
    }

    pub(crate) fn runtime(&self) -> Handle {
        self.rt.clone()
    }

    pub(crate) fn submit(&self, revision: u64, action: Action) -> Job {
        let (reply, rx) = oneshot::channel();
        let cancel = Arc::new(Cancel::default());
        let _ = self.events.send(worker::Event::Input(revision, action, cancel.clone(), reply));
        Job { cancel, reply: rx }
    }
}

static REX: OnceLock<Client> = OnceLock::new();
static REX_ACCESS: OnceLock<olo_kit::app_access::RememberedAccess> = OnceLock::new();

pub(crate) fn set_rex_access(access: olo_kit::app_access::RememberedAccess) {
    let _ = REX_ACCESS.set(access);
}

pub(crate) fn rex_access_changed() {
    if let Some(client) = REX.get() {
        client.access_changed();
    }
}

pub(crate) fn start(hub: &RexHub) {
    if crate::alternate::profile().is_some() && !crate::alternate::personal() && !crate::server::demo_mode() && olo_xdg::screen().is_none() {
        let _ = open(hub);
    }
}

pub(crate) fn open(hub: &RexHub) -> Client {
    REX.get_or_init(|| {
        let root = crate::alternate::profile().map(|path| path.join("secrets-vault")).unwrap_or_default();
        worker::spawn(root, "rex".into(), (*hub.rt).clone(), Some(hub.state.clone()), REX_ACCESS.get().cloned().unwrap_or_default())
    })
    .clone()
}

pub(crate) fn hosts_changed() {
    if let Some(client) = REX.get()
        && !client.hosts_pending.swap(true, Ordering::AcqRel)
    {
        let _ = client.events.send(worker::Event::Hosts);
    }
}

/// A separately approved installation can only manage its own local entries.
pub(crate) fn open_local(root: PathBuf, app: String, access: olo_kit::app_access::RememberedAccess) -> Client {
    static LOCAL: OnceLock<tokio::runtime::Runtime> = OnceLock::new();
    let rt = LOCAL.get_or_init(|| tokio::runtime::Builder::new_multi_thread().worker_threads(1).enable_all().thread_name("vault-io").build().expect("vault runtime"));
    // Share the writer and notifications across windows, then release
    // the key and watchers when the last window for an installation closes.
    type Clients = std::collections::HashMap<(PathBuf, String), std::sync::Weak<Service>>;
    static CLIENTS: OnceLock<Mutex<Clients>> = OnceLock::new();
    let mut clients = CLIENTS.get_or_init(Default::default).lock().unwrap_or_else(|e| e.into_inner());
    let key = (root, app);
    if let Some(client) = clients.get(&key).and_then(std::sync::Weak::upgrade) {
        return client;
    }
    clients.retain(|_, service| service.strong_count() != 0);
    let client = worker::spawn(key.0.clone(), format!("installed/{}", key.1), rt.handle().clone(), None, access);
    clients.insert(key, Arc::downgrade(&client));
    client
}

/// Every successful snapshot follows the desktop's own settings handoff.
/// A reconnect, missing control client or failed settings read is not a
/// host deletion.
pub(crate) fn saved_hosts(settings: &olo_protocol::RexSettings) {
    if let Some(client) = REX.get() {
        let _ = client.events.send(worker::Event::Saved(hosts::Saved::read(settings)));
    }
}

/// A removal request names the copy the user reviewed. An alias may
/// identify the same pin as an earlier, disconnected address.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Removal {
    pub id: String,
    pub name: String,
    pub revision: u64,
    pub paused: bool,
    pub pending: bool,
    pub connected: bool,
}

pub(crate) fn removal(host_key: &str) -> Result<Option<Removal>, Failure> {
    if crate::alternate::profile().is_none() {
        return Ok(None);
    }
    let status = REX.get().ok_or(Failure::Refused)?.status.borrow();
    let slot = hosts::slot(host_key);
    let row = removal_status(&status)?.iter().find(|row| row.slots.contains(&slot));
    Ok(row.filter(|row| row.tracked).map(|host| Removal {
        id: host.id.clone(),
        name: host.display_name().into_owned(),
        revision: status.revision,
        paused: host.paused,
        pending: host.pending,
        connected: host.connected(),
    }))
}

fn removal_status(status: &Status) -> Result<&[Host], Failure> {
    if status.locked {
        return Err(status.error.unwrap_or(Failure::Locked));
    }
    if !status.ready || status.busy {
        return Err(Failure::Busy);
    }
    if let Some(error @ (Failure::Keyring | Failure::Locked | Failure::Vault(Error::Unavailable | Error::Corrupt | Error::Conflict))) = status.error {
        return Err(error);
    }
    Ok(&status.hosts)
}

impl Removal {
    /// An offline server cannot confirm erasure. Keep the pause durable
    /// and let the caller show the pending state and retry after reconnect.
    pub(crate) async fn revoke(&self) -> Result<(), Failure> {
        let client = REX.get().ok_or(Failure::Refused)?;
        let mut status = client.subscribe();
        let expires = tokio::time::Instant::now() + std::time::Duration::from_secs(50);
        let run = async {
            {
                let initial = status.borrow_and_update();
                if initial.revision != self.revision || !removal_status(&initial)?.iter().any(|h| h.id == self.id && h.tracked) {
                    return Err(Error::Conflict.into());
                }
            }
            if !self.paused || self.pending {
                client.submit(self.revision, Action::SetHosts { ids: vec![self.id.clone()], permitted: false }).finished().await?;
            }
            loop {
                {
                    let current = status.borrow_and_update();
                    let host = removal_status(&current)?.iter().find(|h| h.id == self.id).ok_or(Failure::Target)?;
                    if !host.paused {
                        return Err(Error::Conflict.into());
                    }
                    if !host.pending {
                        return Ok(());
                    }
                    if !host.connected() || host.state == Delivery::Failed {
                        return Err(Failure::Target);
                    }
                }
                status.changed().await.map_err(|_| Failure::Refused)?;
            }
        };
        tokio::time::timeout_at(expires, run).await.map_err(|_| Failure::Target)?
    }
}
