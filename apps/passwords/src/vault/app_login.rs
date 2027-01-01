//! OTalk sign-in permissions live only in the person's sealed store.
//! Each names a specific revision of a login, never a copy of its password.

use super::{Entry, Vault};
use chrono::{DateTime, Utc};
use olo_keychain::app_login::{self, Grant, Owner, Scope};
use onepassword::{ItemCategory, ItemFieldType, ItemState};
use serde::{Deserialize, Serialize};
use std::{
    cell::{Cell, RefCell},
    collections::HashMap,
    net::Shutdown,
    os::unix::net::UnixStream,
    sync::Weak,
};

#[cfg(test)]
pub(crate) mod tests;

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
struct ItemKey {
    store: [u8; 16],
    account: Option<String>,
    vault: String,
    item: String,
    created: DateTime<Utc>,
    updated: DateTime<Utc>,
    version: u32,
    revision: u64,
    dirty: bool,
    synced: bool,
}

#[derive(Serialize, Deserialize)]
pub(crate) struct Rule {
    id: [u8; 16],
    scope: Scope,
    key: ItemKey,
}

pub(super) fn empty(rules: &RefCell<Vec<Rule>>) -> bool {
    rules.borrow().is_empty()
}

/// The window gets names and identity only.
#[derive(Clone, PartialEq, Eq)]
pub(crate) struct Choice {
    pub title: String,
    pub vault: String,
    pub site: Option<String>,
    key: ItemKey,
}

impl Choice {
    pub fn modified(&self) -> i64 {
        self.key.updated.timestamp()
    }

    pub fn label(&self) -> String {
        format!("{} · {}", self.title, self.vault)
    }
}

/// Keep the same socket live until the native sign-in consumes its reply.
/// An edit or revocation retires that socket even after a successful write.
struct Active {
    caller: Weak<UnixStream>,
    scope: Scope,
    choices: Vec<Choice>,
}

#[derive(Default)]
pub(super) struct Uses {
    active: RefCell<Vec<Active>>,
    changed: Cell<bool>,
}

fn fields<'a>(entry: &'a Entry, scope: &Scope) -> Option<(&'a str, &'a str)> {
    if entry.state != ItemState::Active || entry.item.category != ItemCategory::Login {
        return None;
    }
    let one = |name: &str| {
        let mut fields = entry.item.fields.iter().filter(|f| f.id == name && f.section_id.is_none());
        let field = fields.next()?;
        fields.next().is_none().then_some(field)
    };
    let user = one("username")?;
    let password = one("password")?;
    // The RDP client checks the byte length before starting CredSSP.
    // Exclude unusable choices before the person can remember one.
    let limit = if matches!(scope.purpose, app_login::Purpose::RemoteDesktop { .. }) { 4096 } else { app_login::MAX_PASSWORD };
    if !matches!(user.field_type, ItemFieldType::Text | ItemFieldType::Email)
        || password.field_type != ItemFieldType::Concealed
        || password.value.is_empty()
        || password.value.contains('\0')
        || password.value.len() > limit
    {
        return None;
    }
    Some((&user.value, &password.value))
}

impl Vault {
    fn login_key(&self, entry: &Entry) -> Option<ItemKey> {
        let item = &entry.item;
        Some(ItemKey {
            store: *self.protected.as_ref()?.header.id(),
            account: self.data.vault_account.get(&item.vault_id).cloned(),
            vault: item.vault_id.clone(),
            item: item.id.clone(),
            created: item.created_at,
            updated: item.updated_at,
            version: item.version,
            revision: entry.rev,
            dirty: entry.dirty,
            synced: entry.remote.is_some(),
        })
    }

    fn login_choice(&self, entry: &Entry) -> Option<Choice> {
        let item = &entry.item;
        let mut vaults = self.data.vaults.iter().filter(|v| v.id == item.vault_id);
        let vault = vaults.next()?;
        if vaults.next().is_some() || item.id.is_empty() || item.vault_id.is_empty() || !app_login::valid_label(&item.title) || !app_login::valid_label(&vault.title) {
            return None;
        }
        // Only a parsed hostname reaches Passwords' chooser. A saved URL
        // can contain a username, a password or private query parameters.
        let site = item.websites.iter().filter_map(|s| crate::host(&s.url)).find(|host| app_login::valid_label(host));
        Some(Choice { title: item.title.clone(), vault: vault.title.clone(), site, key: self.login_key(entry)? })
    }

    /// A duplicate item ID cannot identify one login.
    fn login_index(&self) -> HashMap<&str, Option<&Entry>> {
        let mut index = HashMap::with_capacity(self.data.entries.len());
        for entry in &self.data.entries {
            index.entry(entry.item.id.as_str()).and_modify(|slot| *slot = None).or_insert(Some(entry));
        }
        index
    }

    fn checked_login<'a>(&self, scope: &Scope, key: &ItemKey, entry: &'a Entry) -> Option<(Choice, &'a str)> {
        let (account, password) = fields(entry, scope)?;
        if account != scope.account() || self.login_key(entry)?.ne(key) {
            return None;
        }
        Some((self.login_choice(entry)?, password))
    }

    pub(crate) fn app_login_choices(&self, scope: &Scope) -> Vec<Choice> {
        let account = scope.account();
        let mut choices: Vec<_> = self.login_index().into_values().flatten().filter(|e| fields(e, scope).is_some_and(|(user, _)| user == account)).filter_map(|e| self.login_choice(e)).collect();
        choices.sort_by_cached_key(|c| (c.title.to_lowercase(), c.vault.to_lowercase(), c.key.item.clone()));
        choices
    }

    pub(crate) fn app_login_password(&self, scope: &Scope, choice: &Choice) -> Option<&str> {
        let mut matches = self.data.entries.iter().filter(|e| e.item.id == choice.key.item);
        let (now, password) = self.checked_login(scope, &choice.key, matches.next()?)?;
        if matches.next().is_some() {
            return None;
        }
        (now == *choice).then_some(password)
    }

    pub(crate) fn app_login_grants(&self) -> Vec<Grant> {
        let rules = self.data.app_logins.borrow();
        if rules.is_empty() {
            return Vec::new();
        }
        let index = self.login_index();
        rules
            .iter()
            .filter_map(|rule| {
                let entry = index.get(rule.key.item.as_str()).copied().flatten()?;
                let (choice, _) = self.checked_login(&rule.scope, &rule.key, entry)?;
                let label = choice.label();
                let login = if app_login::valid_label(&label) { label } else { choice.title };
                let grant = Grant { id: rule.id, scope: rule.scope.clone(), login };
                grant.valid().then_some(grant)
            })
            .collect()
    }

    pub(crate) fn app_login_allowed(&self, scope: &Scope) -> Option<Choice> {
        let rules = self.data.app_logins.borrow();
        let mut matching = rules.iter().filter(|r| &r.scope == scope);
        let rule = matching.next()?;
        if matching.next().is_some() || rule.id == [0; 16] {
            return None;
        }
        let mut entries = self.data.entries.iter().filter(|e| e.item.id == rule.key.item);
        let (choice, _) = self.checked_login(scope, &rule.key, entries.next()?)?;
        entries.next().is_none().then_some(choice)
    }

    pub(crate) fn watch_app_login(&self, caller: Weak<UnixStream>, scope: &Scope, choices: &[Choice]) {
        let mut active = self.app_uses.active.borrow_mut();
        active.retain(|a| a.caller.strong_count() != 0 && !caller.ptr_eq(&a.caller));
        active.push(Active { caller, scope: scope.clone(), choices: choices.to_vec() });
    }

    /// Called before sealing a change. A sync can replace the item at an
    /// existing address, and an edit can outlive the window that made it.
    pub(super) fn invalidate_logins(&self) {
        let mut rules = self.data.app_logins.borrow_mut();
        let mut uses = self.app_uses.active.borrow_mut();
        uses.retain(|u| u.caller.strong_count() != 0);
        if rules.is_empty() && uses.is_empty() {
            return;
        }
        let index = self.login_index();
        let current = |scope: &Scope, key: &ItemKey| {
            let entry = index.get(key.item.as_str()).copied().flatten()?;
            self.checked_login(scope, key, entry).map(|(c, _)| c)
        };
        let before = rules.len();
        rules.retain(|rule| current(&rule.scope, &rule.key).is_some());
        let mut changed = before != rules.len();
        if changed {
            self.app_uses.changed.set(true);
        }
        uses.retain(|use_| {
            let Some(peer) = use_.caller.upgrade() else { return false };
            if use_.choices.iter().all(|c| current(&use_.scope, &c.key).as_ref() == Some(c)) {
                return true;
            }
            let _ = peer.shutdown(Shutdown::Both);
            changed = true;
            false
        });
        if changed {
            crate::app_login::policy_changed();
        }
    }

    pub(crate) fn app_logins_changed(&self) -> bool {
        self.app_uses.changed.replace(false)
    }

    pub(crate) fn allow_app_login(&self, scope: &Scope, choice: &Choice) -> onepassword::Result<[u8; 16]> {
        if !scope.valid() || self.app_login_password(scope, choice).is_none() {
            return Err(super::fail(super::ITEM_CHANGED));
        }
        self.invalidate_logins();
        let id = super::random();
        {
            let mut rules = self.data.app_logins.borrow_mut();
            if id == [0; 16] || rules.len() >= app_login::MAX_GRANTS || rules.iter().any(|r| r.id == id || &r.scope == scope) {
                return Err(super::fail(super::ITEM_CHANGED));
            }
            rules.push(Rule { id, scope: scope.clone(), key: choice.key.clone() });
        }
        if let Err(error) = self.save() {
            self.data.app_logins.borrow_mut().retain(|rule| rule.id != id);
            return Err(error);
        }
        crate::app_login::policy_changed();
        Ok(id)
    }

    /// The OTalk app can only revoke its own installation's grants. The
    /// person can also take them back directly in Apps Allowed.
    pub(crate) fn take_back_app_login(&self, owner: Option<&Owner>, id: [u8; 16]) -> onepassword::Result<bool> {
        let scope = {
            let mut rules = self.data.app_logins.borrow_mut();
            let Some(index) = rules.iter().position(|r| r.id == id && owner.is_none_or(|o| o.same_installation(&r.scope.owner))) else { return Ok(false) };
            rules.remove(index).scope
        };
        self.app_uses.active.borrow_mut().retain(|use_| {
            if use_.scope != scope {
                return true;
            }
            if let Some(peer) = use_.caller.upgrade() {
                let _ = peer.shutdown(Shutdown::Both);
            }
            false
        });
        crate::app_login::policy_changed();
        self.save()?;
        Ok(true)
    }
}
