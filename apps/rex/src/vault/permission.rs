//! Review Access holds the choice. The login keyring holds only a Passwords
//! receipt for that installation and permission epoch. Neither part works
//! alone, and neither grants access to a field or to a Rex host.

use super::{Cancel, Failure};
use olo_keychain::rex::{Candidate, LinkScope, Proof, Query};
use olo_kit::app_access::RememberedAccess;
use olo_secret_vault::Error;
use olo_system::secrets;
use std::sync::{Arc, Mutex, Weak};
use zeroize::Zeroizing;

const KEY: &str = "passwords:link-selected";
const LABEL: &str = "Link the Passwords fields I select";

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) struct Stamp {
    pub scope: Option<LinkScope>,
    pub allowed: bool,
    model: Option<u64>,
}

pub(super) struct Picker {
    owner: String,
    local: bool,
    access: RememberedAccess,
    pending: Mutex<Option<(Stamp, Weak<Cancel>)>>,
}

impl Picker {
    pub fn new(access: RememberedAccess, owner: String, local: bool) -> Self {
        Self { owner, local, access, pending: Mutex::new(None) }
    }

    pub fn stamp(&self) -> Stamp {
        let scope = self.access.installation().map(|installation| LinkScope { installation, epoch: self.access.epoch(KEY) });
        Stamp { scope, allowed: scope.is_some() && self.access.allows(KEY), model: self.local.then(|| self.access.epoch("model:vault")) }
    }

    pub fn check(&self, stamp: Stamp) -> Result<(), Failure> {
        if stamp != self.stamp() || stamp.model == Some(u64::MAX) {
            return Err(Error::Conflict.into());
        }
        Ok(())
    }

    pub fn register(&self, stamp: Stamp, cancel: &Arc<Cancel>) -> Result<(), Failure> {
        *self.pending.lock().unwrap_or_else(|e| e.into_inner()) = Some((stamp, Arc::downgrade(cancel)));
        self.check(stamp)
    }

    // An access change can arrive while the vault worker is saving. The
    // final disk commit observes this cancellation independently of its queue.
    pub fn cancel_stale(&self) {
        let pending = self.pending.lock().unwrap_or_else(|e| e.into_inner()).clone();
        if let Some((old, cancel)) = pending {
            let current = self.stamp();
            if (old.scope != current.scope || old.model != current.model)
                && let Some(job) = cancel.upgrade()
            {
                job.stop();
            }
        }
    }

    fn attributes(&self) -> [(&str, &str); 3] {
        [("application", "olo-otalk"), ("purpose", "passwords-picker"), ("owner", &self.owner)]
    }

    // Even if the keyring is unavailable, the retired epoch or installation
    // prevents reuse. Try cleanup again at the next unlocked vault open.
    pub fn retire(&self) {
        if !self.access.enabled() || secrets::locked() {
            return;
        }
        let stamp = self.stamp();
        if !stamp.allowed {
            let _ = secrets::delete_exact(&self.attributes());
        } else if let Some(scope) = stamp.scope
            && let Ok(None) = secrets::find(&self.attributes())
        {
            let _ = self.access.revoke_at(KEY, scope.epoch);
        }
    }

    pub fn expired(&self, stamp: Stamp) -> Failure {
        if stamp.allowed
            && let Some(scope) = stamp.scope
            && self.check(stamp).is_ok()
        {
            if self.access.revoke_at(KEY, scope.epoch).is_err() {
                return Failure::Remember;
            }
            self.retire();
        }
        Error::Conflict.into()
    }

    pub fn request(&self, stamp: Stamp, app: &str, selected: &[Candidate]) -> Result<Query, Failure> {
        self.check(stamp)?;
        if !stamp.allowed {
            return Err(Failure::Refused);
        }
        let scope = stamp.scope.ok_or(Failure::Refused)?;
        if secrets::locked() {
            return Err(Failure::Keyring);
        }
        let saved = secrets::find(&self.attributes()).map_err(|_| Failure::Keyring)?.map(Zeroizing::new);
        let token = saved.as_ref().filter(|b| b.len() == 54).and_then(|b| std::str::from_utf8(b).ok()).ok_or_else(|| self.expired(stamp))?;
        self.check(stamp)?;
        Ok(Query::Approved { owner: self.owner.clone(), app: app.to_owned(), scope, receipt: Proof(token.to_owned()), selected: selected.to_vec() })
    }

    pub fn commit(&self, stamp: Stamp, receipt: Option<Proof>, cancel: &Cancel, save: impl FnOnce() -> Result<(), Failure>) -> Result<(), Failure> {
        self.check(stamp)?;
        cancel.check()?;
        let Some(receipt) = receipt else { return save() };
        let scope = stamp.scope.filter(|_| !stamp.allowed).ok_or(Failure::Refused)?;
        if secrets::locked() || receipt.0.len() != 54 {
            return Err(Failure::Remember);
        }
        let attrs = self.attributes();
        let old = secrets::find(&attrs).map_err(|_| Failure::Remember)?.map(Zeroizing::new);
        let mut remembered = false;
        let result = (|| {
            self.check(stamp)?;
            cancel.check()?;
            secrets::put("OTalk Secrets Vault", &attrs, old.as_ref().map(|b| b.as_slice()), receipt.0.as_bytes()).map_err(|_| Failure::Remember)?;
            self.check(stamp)?;
            cancel.check()?;
            self.access.remember_at(KEY, LABEL, scope.epoch).map_err(|_| Failure::Remember)?;
            remembered = true;
            self.check(Stamp { allowed: true, ..stamp })?;
            cancel.check()?;
            save()
        })();
        if result.is_err() {
            if remembered {
                let _ = self.access.revoke_at(KEY, scope.epoch);
            }
            // A failed file write can retire the in-memory permission
            // book. Remove our own receipt even if that handle has closed.
            if !secrets::locked()
                && let Ok(Some(value)) = secrets::find(&attrs)
                && Zeroizing::new(value).as_slice() == receipt.0.as_bytes()
            {
                let _ = secrets::delete_exact(&attrs);
            }
        }
        result
    }
}
