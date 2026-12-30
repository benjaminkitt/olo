//! Chooses the Vault backend for this daemon. Only a root-owned installation
//! record can switch off the legacy store.

use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, RwLock, mpsc};
use std::time::Duration;

use olo_armada_proto::{EventKind, VaultStorage, now_ms};

use crate::engine::ArmadaEngine;
use crate::vault::VaultCrypto;
use crate::vault_wire::{self, Call, Installation, Reply};

pub(crate) type Refusal = (String, String);

pub(crate) enum Backend {
    Legacy(VaultCrypto),
    Moving(Installation),
    Service(Arc<Installation>),
    Unavailable,
}

#[path = "vault_questions.rs"]
pub(crate) mod questions;

pub(crate) struct Vault {
    pub(crate) questions: questions::Questions,
    pub(crate) backend: RwLock<Backend>,
    /// The latest list in progress for each project's subscribers.
    pub(crate) publishing: std::sync::Mutex<std::collections::HashMap<String, Arc<()>>>,
    wake: mpsc::SyncSender<()>,
    pub(crate) service_update: AtomicBool,
    /// Attachments on their way in, until the import that names them.
    pub(crate) uploads: std::sync::Mutex<crate::vault_uploads::Uploads>,
    /// While the Vault isn't set up, the items of each project that have a username in their
    /// rows: when each last changed, and whether it may be listed by that name.
    pub(crate) listed_by_name: std::sync::Mutex<std::collections::HashMap<String, ListedByName>>,
}

/// Each item's last change, and whether its username may be listed.
pub(crate) type ListedByName = std::collections::HashMap<String, (i64, bool)>;

impl Vault {
    pub(crate) fn open(state: &Path, home: &Path, was_moved: bool) -> std::io::Result<(Self, mpsc::Receiver<()>)> {
        let backend = match installation_for(state) {
            Ok(Some(installation)) => Backend::Moving(installation),
            Err(why) if state == home.join(".local/state/olo-armada") => {
                tracing::warn!("Could not read the Vault configuration: {why}");
                Backend::Unavailable
            }
            _ if was_moved => Backend::Unavailable,
            _ => Backend::Legacy(VaultCrypto::open(state).map_err(std::io::Error::other)?),
        };
        let (wake, receiver) = mpsc::sync_channel(1);
        if matches!(backend, Backend::Moving(_)) {
            let _ = wake.try_send(());
        }
        Ok((
            Self {
                questions: Default::default(),
                backend: RwLock::new(backend),
                publishing: Default::default(),
                wake,
                service_update: AtomicBool::new(false),
                uploads: Default::default(),
                listed_by_name: Default::default(),
            },
            receiver,
        ))
    }

    fn switch(&self, backend: &mut Backend, next: Backend) {
        let mut publishing = self.publishing.lock().unwrap();
        *backend = next;
        publishing.clear();
    }

    pub(crate) fn current(&self, service: &Arc<Installation>) -> bool {
        matches!(&*self.backend.read().unwrap(), Backend::Service(now) if Arc::ptr_eq(now, service))
    }

    pub(crate) fn activate(&self, state: &Path) -> Result<(), Refusal> {
        let mut backend = self.backend.write().unwrap();
        if !matches!(*backend, Backend::Moving(_)) {
            let installation =
                installation_for(state).map_err(|_| unavailable())?.ok_or_else(|| ("vault_setup_required".into(), "Set Up has not installed the Vault service for this daemon.".into()))?;
            self.switch(&mut backend, Backend::Moving(installation));
            self.questions.cancel(None, None);
        }
        self.wake();
        Ok(())
    }

    pub(crate) fn wake(&self) {
        let _ = self.wake.try_send(());
    }

}

impl Backend {
    pub(crate) fn storage(&self) -> VaultStorage {
        match self {
            Self::Legacy(_) => VaultStorage::Legacy,
            Self::Moving(_) => VaultStorage::Moving,
            Self::Service(_) => VaultStorage::Service,
            Self::Unavailable => VaultStorage::Unavailable,
        }
    }

    /// [`Call::PutWhole`] asked of the service, its attachments' contents sent after it.
    pub(crate) fn call_with_files(&self, request: Call, files: &[zeroize::Zeroizing<Vec<u8>>]) -> Result<Reply, Refusal> {
        let Self::Service(installation) = self else { return self.call(request) };
        match installation.connect().and_then(|stream| vault_wire::ask_with_files(stream, request, files)) {
            Ok(Reply::Refused { code, message }) => Err((code, message)),
            Ok(reply) => Ok(reply),
            Err(why) => {
                tracing::debug!("Vault connection failed: {why}");
                Err(unavailable())
            }
        }
    }

    pub(crate) fn call(&self, request: Call) -> Result<Reply, Refusal> {
        match self {
            Self::Service(installation) => call(installation, request),
            Self::Moving(_) => Err(("vault_moving".into(), "Armada is moving this host’s Vault. Try again when the move finishes.".into())),
            Self::Unavailable => Err(unavailable()),
            Self::Legacy(_) => {
                let why = match request {
                    Call::PublicKey { .. } | Call::SigningGrant { .. } | Call::RequestSignature { .. } => "Release signing requires the Vault service. A legacy Vault offers release keys to SSH.",
                    Call::Reserve { .. } => "Set up the Vault service before importing a release key. A legacy Vault cannot keep it out of SSH.",
                    Call::AllowSsh { .. } => "Only the Vault service keeps release key fingerprints for SSH. This host still uses the legacy Vault.",
                    Call::Edit { options, .. } if options.tags.is_some() || options.key_use.is_some() || options.ask_before_signing.is_some() => {
                        "Set up the Vault service to change tags, Key Use or Ask Before Signing."
                    }
                    _ => "Set up the Vault service to share individual items.",
                };
                Err(("vault_setup_required".into(), why.into()))
            }
        }
    }
}

fn installation_for(state: &Path) -> std::io::Result<Option<Installation>> {
    // SAFETY: geteuid has no preconditions.
    let uid = unsafe { libc::geteuid() };
    #[cfg(test)]
    if state.join("v.sock").exists() {
        return Ok(Some(Installation { daemon_uid: uid, vault_uid: uid, state_dir: state.to_owned() }));
    }
    Ok(Installation::active()?.filter(|installed| installed.daemon_uid == uid && installed.state_dir == state))
}

pub(crate) fn call(installation: &Installation, request: Call) -> Result<Reply, Refusal> {
    match installation.connect().and_then(|stream| vault_wire::ask(stream, request)) {
        Ok(Reply::Refused { code, message }) => Err((code, message)),
        Ok(reply) => Ok(reply),
        Err(why) => {
            tracing::debug!("Vault connection failed: {why}");
            Err(unavailable())
        }
    }
}

pub(crate) fn unavailable() -> Refusal {
    ("vault_unavailable".into(), "The Vault service is unavailable.".into())
}

pub(crate) fn worker(engine: &Arc<ArmadaEngine>, receiver: mpsc::Receiver<()>) -> std::io::Result<()> {
    let weak = Arc::downgrade(engine);
    std::thread::Builder::new().name("vault".into()).spawn(move || {
        let mut next: Option<i64> = None;
        let mut retry: Option<Duration> = None;
        // (When an attachment nobody finished sending is to be let go of.)
        let mut uploads_due: Option<i64> = None;
        loop {
            let end = next.into_iter().chain(uploads_due).min();
            let wait = retry.or_else(|| end.map(|end| Duration::from_millis(end.saturating_sub(now_ms()).max(0) as u64)));
            let woken = match wait {
                Some(delay) => match receiver.recv_timeout(delay) {
                    Err(mpsc::RecvTimeoutError::Disconnected) => break,
                    Err(mpsc::RecvTimeoutError::Timeout) => false,
                    Ok(()) => true,
                },
                None if receiver.recv().is_err() => break,
                None => true,
            };
            let Some(engine) = weak.upgrade() else { break };
            uploads_due = engine.vault.uploads.lock().unwrap().sweep(now_ms());
            if !woken && retry.is_none() && next.is_none_or(|end| end > now_ms()) {
                continue;
            }
            let moving = {
                let backend = engine.vault.backend.read().unwrap();
                match &*backend {
                    Backend::Moving(installation) => Some(installation.clone()),
                    Backend::Unavailable if retry.is_some() => installation_for(&engine.state_dir).ok().flatten(),
                    _ => None,
                }
            };
            if let Some(installation) = moving {
                if retry.is_none() {
                    engine.broadcast_vaults();
                }
                let result = match call(&installation, Call::Check) {
                    Ok(Reply::Build(build)) => {
                        let current = build.is_some() && build == crate::engine::own_build_sha256();
                        engine.vault.service_update.store(!current, Ordering::Release);
                        engine.db.move_legacy_vault(|key, rows| {
                            let stream = installation.connect()?;
                            stream.set_read_timeout(Some(Duration::from_secs(120)))?;
                            vault_wire::move_legacy(stream, key, rows)
                        })
                    }
                    _ => Err(crate::vault_store::VaultError::Invalid("The Vault service is unavailable.")),
                };
                if let Err(why) = result {
                    engine.vault.switch(&mut engine.vault.backend.write().unwrap(), Backend::Unavailable);
                    if retry.is_none() {
                        tracing::warn!("Armada could not move the Vault: {why}");
                        engine.broadcast_vaults();
                    }
                    retry = Some((retry.unwrap_or(Duration::from_millis(500)) * 2).min(Duration::from_secs(60)));
                    continue;
                }
                engine.vault.switch(&mut engine.vault.backend.write().unwrap(), Backend::Service(Arc::new(installation)));
                engine.broadcast_vaults();
            }
            retry = None;
            let service = match &*engine.vault.backend.read().unwrap() {
                Backend::Service(service) => service.clone(),
                _ => {
                    next = None;
                    continue;
                }
            };
            let expired = call(&service, Call::Expire);
            if !engine.vault.current(&service) {
                next = None;
                continue;
            }
            match expired {
                Ok(Reply::Expired { items, next: end }) => {
                    let mut trees = std::collections::BTreeSet::new();
                    for item in items {
                        engine.vault.questions.cancel(Some(&item.tree_id), Some(std::slice::from_ref(&item.item_id)));
                        let _ = engine.emit(
                            &item.tree_id, None, None, EventKind::DaemonNotice,
                            format!("Sharing expired for Vault item {}.", item.item_id),
                            serde_json::json!({ "vault_share_expired": item.item_id }), None,
                        );
                        trees.insert(item.tree_id);
                    }
                    for tree in trees {
                        engine.broadcast_vault(&tree);
                    }
                    next = end;
                }
                _ => {
                    let mut backend = engine.vault.backend.write().unwrap();
                    if matches!(&*backend, Backend::Service(now) if Arc::ptr_eq(now, &service)) {
                        engine.vault.switch(&mut backend, Backend::Unavailable);
                        engine.vault.questions.cancel(None, None);
                        drop(backend);
                        engine.broadcast_vaults();
                        retry = Some(Duration::from_secs(1));
                    }
                    next = None;
                }
            }
        }
    })?;
    Ok(())
}
