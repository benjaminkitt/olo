//! The local store: every vault and item Passwords knows, kept on this
//! computer and encrypted at rest, so looking things up never waits on
//! 1Password. Items keep 1Password's shapes (`Item`, `ItemOverview`,
//! `VaultOverview`) plus what syncing needs: what 1Password last had of
//! each item, whether it changed here since, and the deletions still to
//! send (`sync.rs` does the talking). Field values are kept in the forms
//! 1Password's SDK has them (`onepassword::fields`: a card's expiry is
//! 08/2029), whoever made or changed the item.
//!
//! The local store has a password-sealed working key (TABV 2).
//! See `migrate` for the switch from a login keyring and `sealed` for
//! the authenticated header. Shared copies and keyfile fixtures retain
//! the original TABV 1 format.
//!
//! Vaults are made, renamed, described and deleted here too (Ben,
//! 2026-11-14: "olo passwords should support creating/managing new
//! vaults"), as items are changed: at once here, and in 1Password at the
//! next sync, which the person reviews (`VaultChange`s, waiting in the
//! store as an item's changes do). A vault made here has an id starting
//! with [`LOCAL`] until it's made in the first account.
//!
//! What's shared with agent screens (`Shares`, chosen in Agent Screens)
//! is kept in the store too, sealed with it, so only the person's
//! Passwords changes it. Each time the store changes, its items are
//! written out again as stores of their own (`write_copies`), one for
//! every screen and one for each screen given more or less, each sealed
//! with a key kept beside it (`olo_keychain::shared`): a screen's
//! Passwords opens its copy with that key alone ([`Vault::open_shared`]),
//! whether or not the person's is open or unlocked (the person chose
//! that, 2026-11-03, over sharing only while theirs is unlocked).

use std::{
    cell::Cell,
    collections::{BTreeMap, HashMap, HashSet},
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};

use olo_keychain::{ScreenShares, app_login::Owner, shared};

use chacha20poly1305::{
    XChaCha20Poly1305, XNonce,
    aead::{Aead, KeyInit, Payload},
};
use chrono::{DateTime, Utc};
use onepassword::{Error, Item, ItemCreateParams, ItemOverview, ItemState, Result, VaultOverview, VaultType};
use serde::{Deserialize, Serialize};
use zeroize::{Zeroize, Zeroizing};

pub(crate) mod app_login;
pub(crate) mod draft;
pub(crate) mod migrate;
pub(crate) mod receipt;
mod sealed;
mod rex;

const MAGIC: &[u8; 4] = b"TABV";
const FORMAT: u8 = 1;
// TABV 1 only. A migrated vault no longer uses this item.
#[cfg(test)]
const KEY_ATTRS: &[(&str, &str)] = olo_system::secrets::PASSWORDS_KEY.attributes;
/// Vaults that live only here (before any account syncs) have ids
/// starting with this.
pub const LOCAL: &str = "local-";

pub fn path() -> PathBuf {
    olo_kit::config_dir().join("passwords.vault")
}

/// What 1Password had of an item when it was last synced.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct Remote {
    pub version: u32,
    pub updated_at: DateTime<Utc>,
    pub state: ItemState,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Entry {
    pub item: Item,
    pub state: ItemState,
    /// None: not in 1Password (yet).
    pub remote: Option<Remote>,
    /// Changed here since the last sync.
    pub dirty: bool,
    /// Bumped by every change here, so a sync can tell what changed
    /// while it ran.
    pub rev: u64,
    /// Only an editor's Add can leave a receipt. The window may have
    /// locked before the worker published the item or replied to it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub added: Option<Box<Added>>,
}

/// The editor keeps its original vault, random ID and creation time
/// through retries, even when the person chooses a different vault.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Added {
    vault: String,
    rev: u64,
}

impl Entry {
    fn changed(&mut self, rev: u64) {
        self.added = None;
        self.dirty = true;
        self.rev = rev;
    }

    pub fn overview(&self) -> ItemOverview {
        let i = &self.item;
        ItemOverview {
            id: i.id.clone(),
            title: i.title.clone(),
            category: i.category,
            vault_id: i.vault_id.clone(),
            websites: i.websites.clone(),
            tags: i.tags.clone(),
            created_at: i.created_at,
            updated_at: i.updated_at,
            state: self.state,
        }
    }
}

/// An item deleted here, still to delete in 1Password.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct Tombstone {
    pub vault: String,
    pub id: String,
}

/// One item moved (and optionally unarchived) by [`Vault::move_items`].
#[derive(Clone, Debug)]
pub struct MovedItem {
    pub old_id: String,
    pub old_vault: String,
    pub old_state: ItemState,
    pub item: Item,
    pub state: ItemState,
}

/// What [`Vault::merge_items`] changed in the store.
#[derive(Clone, Debug)]
pub struct MergeOutcome {
    pub primary_old_id: String,
    pub primary_before: Item,
    pub primary_was_state: ItemState,
    pub primary_after: Item,
    pub archived_others: Vec<String>,
    pub deleted_others: Vec<(Item, ItemState)>,
}

/// A change to a vault made here, for the next sync to make in
/// 1Password (once the person has reviewed it).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum VaultChange {
    /// A vault made here (its id [`LOCAL`]…), to be made in the first
    /// account, its items after it.
    Create { id: String, title: String, description: String },
    /// A synced vault renamed or described here.
    Edit { id: String, title: String, description: String },
    /// A synced vault deleted here, its items with it; its name then.
    Delete { id: String, title: String },
}

impl VaultChange {
    pub fn id(&self) -> &str {
        match self {
            VaultChange::Create { id, .. } | VaultChange::Edit { id, .. } | VaultChange::Delete { id, .. } => id,
        }
    }
}

/// Whether a vault may be deleted: 1Password's own (Private, Shared,
/// the transfer vault) never are, nor the vault kept here before any
/// account (its items go to the first account's).
pub fn deletable(v: &VaultOverview) -> bool {
    v.vault_type == VaultType::UserCreated && v.id != format!("{LOCAL}personal")
}

#[derive(Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Data {
    pub vaults: Vec<VaultOverview>,
    pub entries: Vec<Entry>,
    pub tombstones: Vec<Tombstone>,
    /// Each 1Password vault's content version when last listed: an
    /// unchanged one needn't be listed again.
    pub synced: HashMap<String, u32>,
    pub last_sync: Option<DateTime<Utc>>,
    /// Which 1Password account each synced vault is in (vaults made here,
    /// [`LOCAL`], are in none: their items go to the first account).
    pub vault_account: HashMap<String, String>,
    /// Before several accounts: the one account (read once, then moved
    /// into `vault_account`).
    account: Option<String>,
    next_rev: u64,
    /// One approved sync's receipt key, sealed with the working key.
    #[serde(skip_serializing_if = "Option::is_none")]
    sync_key: Option<Vec<u8>>,
    /// What's shared with agent screens.
    pub shares: Shares,
    /// Vaults made, changed and deleted here, not yet in 1Password.
    pub vault_changes: Vec<VaultChange>,
    /// Programs allowed an item for good (Approve Always), until taken
    /// back (File ▸ Apps Allowed…).
    pub allowed: Vec<Allowed>,
    /// Sign-in approvals stay in this encrypted file, separate from both
    /// shared copies and permissions to read an item by reference.
    #[serde(skip_serializing_if = "app_login::empty")]
    app_logins: std::cell::RefCell<Vec<app_login::Rule>>,
}

/// A program allowed an item for good (Ben, 2026-11-15: "once i allow
/// the weather app to use the passwords item it should keep that approval
/// forever, not until the next restart"): the program (its file, which an
/// upgrade replaces in place) and the item's secret reference
/// (`op://vault/item/field`), and since when. A program that is still
/// waiting for its answer is described the same way.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Allowed {
    pub program: String,
    /// The OTalk app that asked. They all run one program.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub app: Option<Owner>,
    pub reference: String,
    pub since: DateTime<Utc>,
}

impl Allowed {
    /// Whether one answer covers both. An app keeps its answer when it is
    /// edited or renamed. Another installation of it has none.
    pub fn same(&self, other: &Self) -> bool {
        let app = match (&self.app, &other.app) {
            (Some(app), Some(other)) => app.same_installation(other),
            (None, None) => !self.unknown_app(),
            _ => false,
        };
        app && (&self.program, &self.reference) == (&other.program, &other.reference)
    }

    /// OTalk's program, with nothing to say which app it ran.
    pub fn unknown_app(&self) -> bool {
        let file = self.program.rsplit('/').next().unwrap_or_default();
        self.app.is_none() && matches!(file.trim_end_matches(" (deleted)"), "olo-otalk" | "otalk")
    }
}

/// What's shared with agent screens: items every screen has, and what
/// each screen has besides or without them (item ids).
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Shares {
    pub everywhere: Vec<String>,
    pub screens: BTreeMap<String, ScreenShares>,
}

impl Shares {
    /// Track each choice by its item's current ID, starting with the
    /// original ID. An old choice can outlive its item or account.
    fn owners(&self, entries: &[Entry]) -> HashMap<String, String> {
        let screens = self.screens.values().flat_map(|s| s.add.iter().chain(&s.remove));
        let wanted: HashSet<_> = self.everywhere.iter().chain(screens).map(String::as_str).collect();
        if wanted.is_empty() {
            return HashMap::new();
        }
        entries.iter().map(|e| &e.item.id).filter(|id| wanted.contains(id.as_str())).map(|id| (id.clone(), id.clone())).collect()
    }

    /// Keep grants and exclusions only for their original items. A new
    /// login can take a retired ID even within the same sync.
    fn follow(&mut self, owners: HashMap<String, String>) {
        let ids: HashMap<_, _> = owners.into_iter().map(|(current, original)| (original, current)).collect();
        let keep = |id: &mut String| {
            let Some(current) = ids.get(id) else { return false };
            if id != current {
                id.clone_from(current);
            }
            true
        };
        self.everywhere.retain_mut(keep);
        self.screens.retain(|_, screen| {
            screen.add.retain_mut(keep);
            screen.remove.retain_mut(keep);
            !screen.is_empty()
        });
    }

    /// The items screen `screen` has (None: what every screen has).
    pub fn of(&self, screen: Option<&str>) -> HashSet<String> {
        let mut ids: HashSet<String> = self.everywhere.iter().cloned().collect();
        if let Some(s) = screen.and_then(|n| self.screens.get(n)) {
            ids.extend(s.add.iter().cloned());
            for id in &s.remove {
                ids.remove(id);
            }
        }
        ids
    }

    /// The copies there are to write: every screen's, and one for each
    /// screen given more or less.
    pub fn copies(&self) -> Vec<Option<String>> {
        std::iter::once(None).chain(self.screens.iter().filter(|(_, s)| !s.is_empty()).map(|(n, _)| Some(n.clone()))).collect()
    }
}

/// A file's content, as a sync fetched it: said by its size alone when
/// printed (a change is, in a test's failure).
pub struct Kept(pub Zeroizing<Vec<u8>>);

impl std::fmt::Debug for Kept {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Kept({} bytes)", self.0.len())
    }
}

/// What a sync learned, applied with [`Vault::apply`].
#[derive(Debug, Serialize, Deserialize)]
pub enum Change {
    /// All of an account's vaults in 1Password. `home`: the first
    /// account, where items made here go.
    #[serde(skip)]
    Vaults { account: String, vaults: Vec<VaultOverview>, home: bool },
    /// A vault was listed at this content version.
    #[serde(skip)]
    Listed { vault: String, content_version: u32 },
    /// An item new or changed in 1Password.
    #[serde(skip)]
    Fetched { item: Box<Item>, state: ItemState },
    /// An item archived in 1Password (which won't let it be read): ours,
    /// unchanged here, is archived too.
    #[serde(skip)]
    Archived { id: String, updated_at: DateTime<Utc> },
    /// An item gone from 1Password.
    #[serde(skip)]
    Gone { id: String },
    /// A file attached to an item (or a Document item's file), fetched
    /// from 1Password: kept here, sealed, by 1Password's id for it.
    #[serde(skip)]
    FileKept { id: String, content: Kept },
    /// Ours reached 1Password: `item` is 1Password's copy (its id may be
    /// new), sent at local revision `rev`.
    Pushed { local_id: String, rev: u64, item: Box<Item>, state: ItemState },
    /// A deletion reached 1Password.
    Buried(Tombstone),
    /// A vault made here is in 1Password: `local` is `vault` there (in
    /// `account`), made with this name and description.
    VaultMade { account: String, local: String, vault: VaultOverview, title: String, description: String },
    /// A vault's name and description, as sent, are 1Password's.
    VaultEdited { id: String, title: String, description: String },
    /// A vault deleted here is gone from 1Password.
    VaultDeleted { id: String },
}

/// What a sync with one account starts from: a copy of the store's sync
/// state for that account's vaults (and, for the first account, the
/// items made here).
pub struct Snapshot {
    pub account: String,
    /// How the person knows the account, when there are several (it goes
    /// after vault names); else "".
    pub label: String,
    /// The first account: items made here go to it.
    pub home: bool,
    pub synced: HashMap<String, u32>,
    pub entries: Vec<Entry>,
    pub tombstones: Vec<Tombstone>,
    /// Every vault known here, for names.
    pub vaults: Vec<VaultOverview>,
    /// The vaults made, changed and deleted here for this account.
    pub vault_changes: Vec<VaultChange>,
    /// The files kept here, by id: those not are fetched.
    pub kept_files: HashSet<String>,
}

pub struct Vault {
    protected: Option<sealed::Store>,
    pub sync_lost: bool,
    key: Zeroizing<[u8; 32]>,
    file: PathBuf,
    pub data: Data,
    /// The last write failed: `data` has what isn't in the file.
    unwritten: Cell<bool>,
    // A lock or restart retires pending requests. Keep only proof digests.
    selections: rex::Selections,
    app_uses: app_login::Uses,
    /// The ids 1Password has given vaults and items made here, since this
    /// was opened: the new one by the one it had.
    pub renamed: HashMap<String, String>,
}

pub const ITEM_CHANGED: &str = "The item changed or was removed. Check the list and try again.";
pub const VAULT_GONE: &str = "This vault is no longer available. Check the vault list and try again.";
pub const ID_CONFLICT: &str = "Passwords couldn’t sync these changes because two items have the same ID.";

fn fail(message: impl Into<String>) -> Error {
    Error::Core(message.into())
}

fn random<const N: usize>() -> [u8; N] {
    let mut b = [0u8; N];
    getrandom::fill(&mut b).expect("random bytes");
    b
}

/// A new item id, shaped like 1Password's (26 of a–z, 0–9).
pub fn new_id() -> String {
    const ALPHABET: &[u8] = b"abcdefghijklmnopqrstuvwxyz234567";
    random::<26>().iter().map(|b| ALPHABET[(*b & 31) as usize] as char).collect()
}

/// Identity reserved by an editor until Add is confirmed. It stays
/// with the sealed draft if the window locks before the answer.
#[derive(Clone, Serialize, Deserialize)]
pub struct Creation {
    id: String,
    vault: String,
    at: DateTime<Utc>,
    retired: bool,
    // Only the editor that reserved this ID can insert it, and only
    // until the first rename succeeds. A sealed draft can predate
    // publication, so a restored copy can only retry an existing row.
    #[serde(skip)]
    may_insert: Arc<AtomicBool>,
}

impl Creation {
    pub fn new(vault: &str) -> Self {
        Self { id: new_id(), vault: vault.to_owned(), at: Utc::now(), retired: false, may_insert: Arc::new(AtomicBool::new(true)) }
    }

    fn retired_in(&self, vault: &Vault) -> bool {
        self.retired || vault.renamed.contains_key(&self.id) || vault.data.tombstones.iter().any(|t| t.id == self.id)
    }

    pub fn needs_new_id(&self, vault: &Vault) -> bool {
        !vault.unwritten() && !self.retired_in(vault) && vault.entry(&self.id).is_none()
    }

    pub fn renamed(&mut self, ids: &HashMap<String, String>) -> bool {
        // A confirmed upload already owns the item. Reseal the draft
        // even if this is the only ID that changed.
        let changed = !self.retired && ids.contains_key(&self.id);
        self.retired |= changed;
        changed
    }
}

// The migration tests run the old open and save paths against their
// own Secret Service. Only the tests can make a v1 keyring item.
#[cfg(test)]
const LOCKED: &str = "Your keyring is locked, and the key to your passwords is kept in it. Unlock it with your login password.";

#[cfg(test)]
fn looked_up() -> Result<Option<Vec<u8>>> {
    match olo_system::secrets::lookup(KEY_ATTRS) {
        Err(_) if olo_system::secrets::locked() => match olo_system::secrets::unlock() {
            Ok(true) => olo_system::secrets::lookup(KEY_ATTRS).map_err(|e| fail(olo_kit::tr!("Couldn’t reach the login keyring: {}", e))),
            Ok(false) => Err(fail(LOCKED)),
            Err(e) => Err(fail(olo_kit::tr!("Couldn’t ask for your keyring to be unlocked: {}", e))),
        },
        other => other.map_err(|e| fail(olo_kit::tr!("Couldn’t reach the login keyring: {}", e))),
    }
}

/// Shared copies and fixtures have a separate v1 key file.
fn key(store_exists: bool, keyfile: Option<&Path>) -> Result<Zeroizing<[u8; 32]>> {
    let missing = || fail("The key to your passwords is missing from the login keyring, so they can’t be opened.");
    let mut bytes = match keyfile {
        Some(file) => match std::fs::read(file) {
            Ok(b) => Zeroizing::new(b),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                if store_exists {
                    return Err(missing());
                }
                let k = Zeroizing::new(random::<32>().to_vec());
                write_private(file, &k).map_err(|e| fail(olo_kit::tr!("Couldn’t keep the key: {}", e)))?;
                k
            }
            Err(e) => return Err(fail(olo_kit::tr!("Couldn’t read the key: {}", e))),
        },
        #[cfg(not(test))]
        None => return Err(missing()),
        #[cfg(test)]
        None => match looked_up() {
            Ok(Some(b)) => Zeroizing::new(b),
            Ok(None) if store_exists => return Err(missing()),
            Ok(None) => {
                let k = Zeroizing::new(random::<32>().to_vec());
                olo_system::secrets::store(olo_system::secrets::PASSWORDS_KEY.label, KEY_ATTRS, &k).map_err(|e| fail(olo_kit::tr!("Couldn’t keep the key in the login keyring: {}", e)))?;
                k
            }
            Err(e) => return Err(e),
        },
    };
    let key: [u8; 32] = bytes.as_slice().try_into().map_err(|_| fail("The key to your passwords is damaged."))?;
    bytes.zeroize();
    Ok(Zeroizing::new(key))
}

/// Whether `id` can name a kept file: 1Password's ids are letters and
/// digits (nothing that could reach out of the folder).
fn file_id_ok(id: &str) -> bool {
    !id.is_empty() && id.len() <= 64 && id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

/// Write `bytes` to `path` readable only by us, replacing it whole.
fn write_private(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    use std::{io::Write, os::unix::fs::OpenOptionsExt};
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let tmp = path.with_extension("tmp");
    let mut f = std::fs::OpenOptions::new().write(true).create(true).truncate(true).mode(0o600).open(&tmp)?;
    f.write_all(bytes)?;
    f.sync_all()?;
    std::fs::rename(tmp, path)
}

fn seal(key: &[u8; 32], plain: &[u8]) -> Vec<u8> {
    let nonce = random::<24>();
    let mut header = MAGIC.to_vec();
    header.push(FORMAT);
    let sealed = XChaCha20Poly1305::new(key.into()).encrypt(&XNonce::from(nonce), Payload { msg: plain, aad: &header }).expect("sealing");
    let mut out = header;
    out.extend_from_slice(&nonce);
    out.extend(sealed);
    out
}

fn open(key: &[u8; 32], bytes: &[u8]) -> Result<Zeroizing<Vec<u8>>> {
    if bytes.len() < 5 + 24 || &bytes[..4] != MAGIC {
        return Err(fail("The passwords file isn’t one Passwords made."));
    }
    if bytes[4] != FORMAT {
        return Err(fail("The passwords file is from a newer Passwords."));
    }
    let (header, rest) = bytes.split_at(5);
    let (nonce, sealed) = rest.split_at(24);
    XChaCha20Poly1305::new(key.into())
        .decrypt(&XNonce::try_from(nonce).map_err(|_| fail("The passwords file is damaged."))?, Payload { msg: sealed, aad: header })
        .map(Zeroizing::new)
        .map_err(|_| fail("The passwords file can’t be opened with the key in the login keyring."))
}

/// A vault for items that live only here.
fn local_vault() -> VaultOverview {
    let now = Utc::now();
    VaultOverview {
        id: format!("{LOCAL}personal"),
        title: "Personal".into(),
        description: String::new(),
        vault_type: VaultType::Personal,
        active_item_count: 0,
        content_version: 0,
        attribute_version: 0,
        created_at: now,
        updated_at: now,
    }
}

impl Data {
    /// What an earlier release wrote, as this one keeps it.
    fn upgrade(&mut self) {
        // A single-account store recorded the owner once for all synced vaults.
        if let Some(account) = self.account.take() {
            for v in self.vaults.iter().filter(|v| !v.id.starts_with(LOCAL)) {
                self.vault_account.entry(v.id.clone()).or_insert_with(|| account.clone());
            }
        }
        // Approve Always was kept for OTalk's program and so for every app
        // that runs it. Nothing says which one the person answered, so the
        // next one to ask is asked about.
        self.allowed.retain(|allowed| !allowed.unknown_app());
    }
}

impl Vault {
    /// Only an agent screen or a test uses a copy without a password.
    pub fn open() -> Result<Vault> {
        if let Some(screen) = shared::this_screen() {
            return Self::open_shared(&screen);
        }
        let keyfile = std::env::var_os("OLO_PASSWORDS_KEYFILE").map(PathBuf::from);
        Self::open_at(path(), keyfile.as_deref())
    }

    /// What's shared with agent screen `screen`: its own copy if it was
    /// given more or less than every screen, else every screen's; none
    /// yet, an empty store (made nowhere: it's never saved).
    pub fn open_shared(screen: &str) -> Result<Vault> {
        Self::open_shared_in(&shared::screens_dir(), screen)
    }

    fn open_shared_in(dir: &Path, screen: &str) -> Result<Vault> {
        let own = shared::copy_path_in(dir, Some(screen));
        let file = if own.exists() { own } else { shared::copy_path_in(dir, None) };
        if !file.exists() {
            return Ok(Vault::over(None, Zeroizing::new(random::<32>()), PathBuf::new(), Data::default()));
        }
        let keyfile = shared::key_path(&file);
        Self::open_at(file, Some(&keyfile))
    }

    /// Whether this is what's shared with an agent screen: read only.
    pub fn is_shared(&self) -> bool {
        shared::this_screen().is_some()
    }

    /// The shares' copies written again (`Shares::copies`), and copies of
    /// screens that no longer have one of their own taken away. The
    /// bytes each was made from are kept in `written`, so an unchanged
    /// one isn't written again.
    pub fn write_copies(&self, written: &mut HashMap<PathBuf, u64>) {
        self.write_copies_in(&shared::screens_dir(), written);
    }

    fn write_copies_in(&self, dir: &Path, written: &mut HashMap<PathBuf, u64>) {
        let copies = self.data.shares.copies();
        for screen in &copies {
            let ids = self.data.shares.of(screen.as_deref());
            let file = shared::copy_path_in(dir, screen.as_deref());
            if let Err(e) = self.write_copy(&ids, &file, &shared::key_path(&file), written) {
                tracing::warn!("couldn’t share passwords with {}: {e}", screen.as_deref().unwrap_or("every screen"));
            }
        }
        // A screen now as every screen is: its own copy goes.
        if let Ok(dirs) = std::fs::read_dir(dir) {
            for d in dirs.flatten().filter(|d| d.path().is_dir()) {
                let name = d.file_name().to_string_lossy().into_owned();
                if !copies.iter().any(|c| c.as_deref() == Some(name.as_str())) {
                    let file = shared::copy_path_in(dir, Some(&name));
                    if file.exists() {
                        let _ = std::fs::remove_file(&file);
                        written.remove(&file);
                    }
                }
            }
        }
    }

    /// Items `ids` (those not archived) as a store of their own in `file`,
    /// with their vaults' names and nothing of syncing, sealed with the
    /// key in `keyfile` (made the first time).
    fn write_copy(&self, ids: &HashSet<String>, file: &Path, keyfile: &Path, written: &mut HashMap<PathBuf, u64>) -> Result<()> {
        let entries: Vec<Entry> = self
            .data
            .entries
            .iter()
            .filter(|e| ids.contains(&e.item.id) && e.state == ItemState::Active)
            .map(|e| Entry { item: e.item.clone(), state: e.state, remote: None, dirty: false, rev: 0, added: None })
            .collect();
        let vaults: Vec<VaultOverview> = self.data.vaults.iter().filter(|v| entries.iter().any(|e| e.item.vault_id == v.id)).cloned().collect();
        let copy = Data { vaults, entries, ..Default::default() };
        let plain = Zeroizing::new(serde_json::to_vec(&copy).map_err(|e| fail(e.to_string()))?);
        let digest = {
            use std::hash::{Hash, Hasher};
            let mut h = std::collections::hash_map::DefaultHasher::new();
            plain.hash(&mut h);
            h.finish()
        };
        if written.get(file) == Some(&digest) && file.exists() {
            return Ok(());
        }
        let key = key(file.exists(), Some(keyfile))?;
        write_private(file, &seal(&key, &plain)).map_err(|e| fail(olo_kit::tr!("Couldn’t write the shared copy: {}", e)))?;
        written.insert(file.to_owned(), digest);
        Ok(())
    }

    fn over(protected: Option<sealed::Store>, key: Zeroizing<[u8; 32]>, file: PathBuf, data: Data) -> Vault {
        Vault { protected, sync_lost: false, key, file, data, unwritten: Cell::new(false), selections: Default::default(), app_uses: Default::default(), renamed: HashMap::new() }
    }

    /// Open a version 1 copy. Only the legacy tests omit the key file.
    pub fn open_at(file: PathBuf, keyfile: Option<&Path>) -> Result<Vault> {
        let existing = match std::fs::read(&file) {
            Ok(bytes) => Some(bytes),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
            Err(e) => return Err(fail(e.to_string())),
        };
        let key = key(existing.is_some(), keyfile)?;
        let data = match existing {
            Some(bytes) => {
                let plain = open(&key, &bytes)?;
                serde_json::from_slice(&plain).map_err(|e| fail(olo_kit::tr!("The passwords file is damaged: {}", e)))?
            }
            None => Data { vaults: vec![local_vault()], ..Default::default() },
        };
        let mut data = data;
        data.upgrade();
        let v = Vault::over(None, key, file, data);
        if !v.file.exists() {
            v.save()?;
        }
        Ok(v)
    }

    pub fn save(&self) -> Result<()> {
        self.save_noting_rename(|| {})
    }

    fn save_noting_rename(&self, renamed: impl FnOnce()) -> Result<()> {
        if self.is_shared() {
            return Err(fail("These are shared from your Passwords: change them there."));
        }
        self.invalidate_logins();
        let written = self.write(renamed);
        self.unwritten.set(written.is_err());
        written
    }

    /// Whether the last write failed, and the file hasn't been read since.
    pub fn unwritten(&self) -> bool {
        self.unwritten.get()
    }

    /// After a write that failed, what is in the file again, in place of
    /// what was to be written: a change said not to be saved is in none
    /// made after it. `sending`: a send has yet to say what it did, which
    /// is recorded then. Whether it was read again.
    pub fn recover(&mut self, sending: bool) -> Result<bool> {
        if !self.unwritten.get() {
            return Ok(false);
        }
        let mut data = match &self.protected {
            Some(store) => migrate::reread(&self.file, store, &self.key).map_err(|e| fail(e.to_string()))?,
            None => {
                let plain = open(&self.key, &std::fs::read(&self.file).map_err(|e| fail(e.to_string()))?)?;
                Zeroizing::new(serde_json::from_slice(&plain).map_err(|e| fail(olo_kit::tr!("The passwords file is damaged: {}", e)))?)
            }
        };
        data.upgrade();
        self.data.zeroize();
        self.data = std::mem::take(&mut *data);
        self.invalidate_logins();
        self.unwritten.set(false);
        if !sending {
            self.record_send();
        }
        if self.unwritten.get() {
            self.save()?;
        }
        Ok(true)
    }

    fn write(&self, renamed: impl FnOnce()) -> Result<()> {
        let plain = Zeroizing::new(serde_json::to_vec(&self.data).map_err(|e| fail(e.to_string()))?);
        if let Some(store) = &self.protected {
            return migrate::save_noting_rename(&self.file, &store.header.encode(&self.key, &plain), renamed).map_err(|e| fail(olo_kit::tr!("Couldn’t save your passwords: {}", e)));
        }
        write_private(&self.file, &seal(&self.key, &plain)).map_err(|e| fail(olo_kit::tr!("Couldn’t save your passwords: {}", e)))?;
        renamed();
        Ok(())
    }

    fn rev(&mut self) -> u64 {
        self.data.next_rev += 1;
        self.data.next_rev
    }

    fn entry(&self, id: &str) -> Option<&Entry> {
        self.data.entries.iter().find(|e| e.item.id == id)
    }

    fn entry_mut(&mut self, id: &str) -> Option<&mut Entry> {
        self.data.entries.iter_mut().find(|e| e.item.id == id)
    }

    pub fn vaults(&self) -> Vec<VaultOverview> {
        let mut vaults = self.data.vaults.clone();
        for v in &mut vaults {
            v.active_item_count = self.data.entries.iter().filter(|e| e.item.vault_id == v.id && e.state == ItemState::Active).count() as u32;
        }
        vaults
    }

    pub fn items(&self, vault: &str) -> Vec<ItemOverview> {
        self.data.entries.iter().filter(|e| e.item.vault_id == vault).map(Entry::overview).collect()
    }

    pub fn get(&self, _vault: &str, id: &str) -> Result<Item> {
        self.entry(id).map(|e| e.item.clone()).ok_or_else(|| fail(ITEM_CHANGED))
    }

    /// Whether an item is in the Archive.
    pub fn state(&self, id: &str) -> ItemState {
        self.entry(id).map_or(ItemState::Active, |e| e.state)
    }

    pub fn create(&mut self, params: &ItemCreateParams) -> Result<Item> {
        self.add(params, None)
    }

    pub fn add(&mut self, params: &ItemCreateParams, creation: Option<&Creation>) -> Result<Item> {
        if !self.data.vaults.iter().any(|v| v.id == params.vault_id) {
            return Err(fail(VAULT_GONE));
        }
        // A rename can have succeeded even when the directory sync
        // failed. Only the untouched local creation can be retried.
        let mut installed = None;
        if let Some(c) = creation {
            if c.retired_in(self) {
                return Err(fail(ITEM_CHANGED));
            }
            for (at, e) in self.data.entries.iter().enumerate().filter(|(_, e)| e.item.id == c.id) {
                if installed.is_some()
                    || e.remote.is_some()
                    || !e.dirty
                    || e.state != ItemState::Active
                    || e.item.category != params.category
                    || e.added.as_ref().is_none_or(|a| a.rev != e.rev || a.vault != c.vault)
                    || e.item.created_at != c.at
                    || e.item.updated_at != c.at
                {
                    return Err(fail(ITEM_CHANGED));
                }
                installed = Some(at);
            }
            if installed.is_none() && !c.may_insert.load(Ordering::Acquire) {
                return Err(fail(ITEM_CHANGED));
            }
        }
        let mut fields = params.fields.clone();
        onepassword::fields::normalize(&mut fields).map_err(fail)?;
        let now = creation.map_or_else(Utc::now, |c| c.at);
        let item = Item {
            id: creation.map_or_else(new_id, |c| c.id.clone()),
            title: params.title.clone(),
            category: params.category,
            vault_id: params.vault_id.clone(),
            fields,
            sections: params.sections.clone(),
            notes: params.notes.clone().unwrap_or_default(),
            tags: params.tags.clone(),
            websites: params.websites.clone(),
            version: 0,
            files: Vec::new(),
            document: None,
            created_at: now,
            updated_at: now,
        };
        let rev = self.rev();
        // With no reply the editor can still hold this reservation. A
        // confirmed editor drops it when the item becomes its base.
        let added = creation.map(|c| Box::new(Added { vault: c.vault.clone(), rev }));
        let entry = Entry { item: item.clone(), state: ItemState::Active, remote: None, dirty: true, rev, added };
        if let Some(at) = installed {
            self.data.entries[at].item.zeroize();
            self.data.entries[at] = entry;
        } else {
            self.data.entries.push(entry);
        }
        self.save_noting_rename(|| {
            if let Some(c) = creation {
                c.may_insert.store(false, Ordering::Release);
            }
        })?;
        Ok(item)
    }

    /// Change an item (moving it if its vault changed).
    pub fn put(&mut self, item: &Item) -> Result<Item> {
        if !self.data.vaults.iter().any(|v| v.id == item.vault_id) {
            return Err(fail(VAULT_GONE));
        }
        let mut item = item.clone();
        onepassword::fields::normalize(&mut item.fields).map_err(fail)?;
        let item = &item;
        let rev = self.rev();
        let entry = self.entry_mut(&item.id).ok_or_else(|| fail(ITEM_CHANGED))?;
        let mut moved = None;
        if entry.item.vault_id != item.vault_id
            && let Some(_) = entry.remote.take()
        {
            // 1Password can't move items: it becomes a new one there,
            // and the old one goes.
            moved = Some(Tombstone { vault: entry.item.vault_id.clone(), id: entry.item.id.clone() });
        }
        let mut new = item.clone();
        new.version = entry.item.version;
        new.created_at = entry.item.created_at;
        new.updated_at = Utc::now();
        entry.item = new.clone();
        entry.changed(rev);
        if let Some(t) = moved {
            // Give it a fresh local id so the tombstone's id stays 1Password's.
            let entry = self.entry_mut(&item.id).expect("entry");
            entry.item.id = new_id();
            new.id = entry.item.id.clone();
            self.data.tombstones.push(t);
        }
        self.save()?;
        Ok(new)
    }

    pub fn archive(&mut self, _vault: &str, id: &str) -> Result<()> {
        let rev = self.rev();
        let entry = self.entry_mut(id).ok_or_else(|| fail(ITEM_CHANGED))?;
        entry.state = ItemState::Archived;
        entry.item.updated_at = Utc::now();
        entry.changed(rev);
        self.save()
    }

    /// Archive `ids` in one save; returns the IDs that were active and became archived.
    pub fn archive_items(&mut self, ids: &[String]) -> Result<Vec<String>> {
        let mut done = Vec::new();
        let now = Utc::now();
        for id in ids {
            let rev = self.rev();
            if let Some(entry) = self.entry_mut(id)
                && entry.state == ItemState::Active
            {
                entry.state = ItemState::Archived;
                entry.item.updated_at = now;
                entry.changed(rev);
                done.push(id.clone());
            }
        }
        if !done.is_empty() {
            self.save()?;
        }
        Ok(done)
    }

    /// Restore an archived item back to active in its vault.
    /// If 1Password already has it archived (which the SDK cannot unarchive in place),
    /// detaches remote, tombstones the old remote ID, and assigns a fresh local ID so
    /// the next sync creates the active copy cleanly.
    pub fn unarchive(&mut self, id: &str) -> Result<(String, Item)> {
        let Some(entry) = self.entry(id) else {
            return Err(fail(ITEM_CHANGED));
        };
        if entry.state != ItemState::Archived {
            return Err(fail(olo_kit::tr!("“{}” isn’t in the Archive.", entry.item.title)));
        }
        let mut restored = self.unarchive_items(&[id.to_owned()])?;
        restored.pop().ok_or_else(|| fail(ITEM_CHANGED))
    }

    /// Restore any archived items in `ids` in one save; returns `(old_id, restored_item)`.
    pub fn unarchive_items(&mut self, ids: &[String]) -> Result<Vec<(String, Item)>> {
        let mut restored = Vec::new();
        let now = Utc::now();
        for id in ids {
            let rev = self.rev();
            let Some(pos) = self.data.entries.iter().position(|e| &e.item.id == id && e.state == ItemState::Archived) else {
                continue;
            };
            let entry = &mut self.data.entries[pos];
            let old_id = entry.item.id.clone();
            let old_vault = entry.item.vault_id.clone();
            let remote_archived = entry.remote.as_ref().is_some_and(|r| r.state == ItemState::Archived);
            if remote_archived && entry.remote.take().is_some() {
                // 1Password doesn't expose unarchive via its SDK: recreate as active and bury old id.
                entry.item.id = new_id();
                self.data.tombstones.push(Tombstone { vault: old_vault, id: old_id.clone() });
            }
            let entry = &mut self.data.entries[pos];
            entry.state = ItemState::Active;
            entry.item.updated_at = now;
            entry.changed(rev);
            restored.push((old_id, entry.item.clone()));
        }
        if !restored.is_empty() {
            self.save()?;
        }
        Ok(restored)
    }

    /// Move `ids` to `to_vault` in one save. When `unarchive` is true, archived items
    /// are also restored to `Active` (even if `to_vault` is their original vault).
    pub fn move_items(&mut self, ids: &[String], to_vault: &str, unarchive: bool) -> Result<Vec<MovedItem>> {
        if !self.data.vaults.iter().any(|v| v.id == to_vault) {
            return Err(fail(VAULT_GONE));
        }
        let mut moved = Vec::new();
        let now = Utc::now();
        for id in ids {
            let Some(pos) = self.data.entries.iter().position(|e| &e.item.id == id) else {
                continue;
            };
            let (old_vault, old_state) = (self.data.entries[pos].item.vault_id.clone(), self.data.entries[pos].state);
            let target_state = if unarchive { ItemState::Active } else { old_state };
            if old_vault == to_vault && old_state == target_state {
                continue;
            }
            let rev = self.rev();
            let entry = &mut self.data.entries[pos];
            let old_id = entry.item.id.clone();
            let vault_changed = old_vault != to_vault;
            let remote_archived_restored = unarchive && old_state == ItemState::Archived && entry.remote.as_ref().is_some_and(|r| r.state == ItemState::Archived);
            let mut tomb = None;
            if (vault_changed || remote_archived_restored) && entry.remote.take().is_some() {
                tomb = Some(Tombstone { vault: old_vault.clone(), id: old_id.clone() });
                entry.item.id = new_id();
            }
            entry.item.vault_id = to_vault.to_owned();
            entry.state = target_state;
            entry.item.updated_at = now;
            entry.changed(rev);
            let item = entry.item.clone();
            if let Some(t) = tomb {
                self.data.tombstones.push(t);
            }
            moved.push(MovedItem { old_id, old_vault, old_state, item, state: target_state });
        }
        if !moved.is_empty() {
            self.save()?;
        }
        Ok(moved)
    }

    /// Delete an item; it as it was (for Undo, which makes it again).
    pub fn delete(&mut self, _vault: &str, id: &str) -> Result<Item> {
        let at = self.data.entries.iter().position(|e| e.item.id == id).ok_or_else(|| fail(ITEM_CHANGED))?;
        let entry = self.data.entries.remove(at);
        if entry.remote.is_some() {
            self.data.tombstones.push(Tombstone { vault: entry.item.vault_id.clone(), id: entry.item.id.clone() });
        }
        self.save()?;
        Ok(entry.item)
    }

    /// Delete `ids` in one save; returns each removed `(item, state)` for Undo.
    pub fn delete_items(&mut self, ids: &[String]) -> Result<Vec<(Item, ItemState)>> {
        let mut removed = Vec::new();
        for id in ids {
            let Some(at) = self.data.entries.iter().position(|e| &e.item.id == id) else {
                continue;
            };
            let entry = self.data.entries.remove(at);
            if entry.remote.is_some() {
                self.data.tombstones.push(Tombstone { vault: entry.item.vault_id.clone(), id: entry.item.id.clone() });
            }
            removed.push((entry.item, entry.state));
        }
        if !removed.is_empty() {
            self.save()?;
        }
        Ok(removed)
    }

    /// Atomically apply a merge: update/move/unarchive `primary_id` with `merged`,
    /// and either archive or delete `other_ids`, in a single save.
    pub fn merge_items(&mut self, merged: &Item, primary_id: &str, other_ids: &[String], delete_others: bool) -> Result<MergeOutcome> {
        if !self.data.vaults.iter().any(|v| v.id == merged.vault_id) {
            return Err(fail(VAULT_GONE));
        }
        let mut normalized = merged.clone();
        onepassword::fields::normalize(&mut normalized.fields).map_err(fail)?;
        let pos = self.data.entries.iter().position(|e| e.item.id == primary_id).ok_or_else(|| fail(ITEM_CHANGED))?;
        let primary_before = self.data.entries[pos].item.clone();
        let primary_was_state = self.data.entries[pos].state;
        let primary_old_id = primary_before.id.clone();

        let rev = self.rev();
        let now = Utc::now();
        let entry = &mut self.data.entries[pos];
        let vault_changed = entry.item.vault_id != normalized.vault_id;
        let remote_archived_restored = primary_was_state == ItemState::Archived && entry.remote.as_ref().is_some_and(|r| r.state == ItemState::Archived);
        let mut tomb = None;
        if (vault_changed || remote_archived_restored) && entry.remote.take().is_some() {
            tomb = Some(Tombstone { vault: entry.item.vault_id.clone(), id: entry.item.id.clone() });
            normalized.id = new_id();
        } else {
            normalized.id = primary_old_id.clone();
        }
        normalized.version = entry.item.version;
        normalized.created_at = entry.item.created_at;
        normalized.updated_at = now;
        entry.item = normalized.clone();
        entry.state = ItemState::Active;
        entry.changed(rev);
        if let Some(t) = tomb {
            self.data.tombstones.push(t);
        }

        let mut archived_others = Vec::new();
        let mut deleted_others = Vec::new();
        for oid in other_ids {
            if oid == &primary_old_id || oid == &normalized.id {
                continue;
            }
            if delete_others {
                if let Some(at) = self.data.entries.iter().position(|e| &e.item.id == oid) {
                    let removed = self.data.entries.remove(at);
                    if removed.remote.is_some() {
                        self.data.tombstones.push(Tombstone { vault: removed.item.vault_id.clone(), id: removed.item.id.clone() });
                    }
                    deleted_others.push((removed.item, removed.state));
                }
            } else {
                let rev = self.rev();
                if let Some(e) = self.entry_mut(oid)
                    && e.state == ItemState::Active
                {
                    e.state = ItemState::Archived;
                    e.item.updated_at = now;
                    e.changed(rev);
                    archived_others.push(oid.clone());
                }
            }
        }
        self.save()?;
        Ok(MergeOutcome { primary_old_id, primary_before, primary_was_state, primary_after: normalized, archived_others, deleted_others })
    }

    /// Restore an item `current_id` to `target` (including its vault and state) without saving yet;
    /// returns the post-update `(item, state)` and previous `(item, state)`. Used by atomic batch Undo/Redo.
    pub fn apply_undo_steps(&mut self, steps: &[crate::undo::Step]) -> Result<(Vec<crate::undo::Step>, Vec<String>)> {
        let mut inverse = Vec::new();
        let mut select = Vec::new();
        let now = Utc::now();
        for step in steps {
            match step {
                crate::undo::Step::RestoreItem { current_id, target, state } => {
                    if !self.data.vaults.iter().any(|v| v.id == target.vault_id) {
                        return Err(fail(VAULT_GONE));
                    }
                    let pos = self.data.entries.iter().position(|e| &e.item.id == current_id).ok_or_else(|| fail(ITEM_CHANGED))?;
                    let before_item = self.data.entries[pos].item.clone();
                    let before_state = self.data.entries[pos].state;
                    let rev = self.rev();
                    let mut next = (**target).clone();
                    onepassword::fields::normalize(&mut next.fields).map_err(fail)?;
                    let entry = &mut self.data.entries[pos];
                    let vault_changed = entry.item.vault_id != next.vault_id;
                    let remote_archived_restored = *state == ItemState::Active && before_state == ItemState::Archived && entry.remote.as_ref().is_some_and(|r| r.state == ItemState::Archived);
                    let mut tomb = None;
                    if (vault_changed || remote_archived_restored) && entry.remote.take().is_some() {
                        tomb = Some(Tombstone { vault: entry.item.vault_id.clone(), id: entry.item.id.clone() });
                        next.id = new_id();
                    } else {
                        next.id = current_id.clone();
                    }
                    next.version = entry.item.version;
                    next.created_at = entry.item.created_at;
                    next.updated_at = now;
                    entry.item = next.clone();
                    entry.state = *state;
                    entry.changed(rev);
                    if let Some(t) = tomb {
                        self.data.tombstones.push(t);
                    }
                    select.push(next.id.clone());
                    inverse.push(crate::undo::Step::RestoreItem { current_id: next.id, target: Box::new(before_item), state: before_state });
                }
                crate::undo::Step::Archive(id) => {
                    let rev = self.rev();
                    if let Some(entry) = self.entry_mut(id)
                        && entry.state == ItemState::Active
                    {
                        entry.state = ItemState::Archived;
                        entry.item.updated_at = now;
                        entry.changed(rev);
                        inverse.push(crate::undo::Step::Unarchive(id.clone()));
                    }
                }
                crate::undo::Step::Unarchive(id) => {
                    let rev = self.rev();
                    if let Some(pos) = self.data.entries.iter().position(|e| &e.item.id == id && e.state == ItemState::Archived) {
                        let entry = &mut self.data.entries[pos];
                        let old_id = entry.item.id.clone();
                        let old_vault = entry.item.vault_id.clone();
                        let remote_archived = entry.remote.as_ref().is_some_and(|r| r.state == ItemState::Archived);
                        if remote_archived && entry.remote.take().is_some() {
                            entry.item.id = new_id();
                            self.data.tombstones.push(Tombstone { vault: old_vault, id: old_id });
                        }
                        let entry = &mut self.data.entries[pos];
                        entry.state = ItemState::Active;
                        entry.item.updated_at = now;
                        entry.changed(rev);
                        let new_id = entry.item.id.clone();
                        select.push(new_id.clone());
                        inverse.push(crate::undo::Step::Archive(new_id));
                    }
                }
                crate::undo::Step::Move { id, to_vault, state } => {
                    if !self.data.vaults.iter().any(|v| v.id == *to_vault) {
                        return Err(fail(VAULT_GONE));
                    }
                    if let Some(pos) = self.data.entries.iter().position(|e| &e.item.id == id) {
                        let old_vault = self.data.entries[pos].item.vault_id.clone();
                        let old_state = self.data.entries[pos].state;
                        let rev = self.rev();
                        let entry = &mut self.data.entries[pos];
                        let old_id = entry.item.id.clone();
                        let vault_changed = old_vault != *to_vault;
                        let remote_archived_restored = *state == ItemState::Active && old_state == ItemState::Archived && entry.remote.as_ref().is_some_and(|r| r.state == ItemState::Archived);
                        let mut tomb = None;
                        if (vault_changed || remote_archived_restored) && entry.remote.take().is_some() {
                            tomb = Some(Tombstone { vault: old_vault.clone(), id: old_id });
                            entry.item.id = new_id();
                        }
                        entry.item.vault_id = to_vault.clone();
                        entry.state = *state;
                        entry.item.updated_at = now;
                        entry.changed(rev);
                        let new_id = entry.item.id.clone();
                        if let Some(t) = tomb {
                            self.data.tombstones.push(t);
                        }
                        select.push(new_id.clone());
                        inverse.push(crate::undo::Step::Move { id: new_id, to_vault: old_vault, state: old_state });
                    }
                }
                crate::undo::Step::Recreate { item, state } => {
                    if !self.data.vaults.iter().any(|v| v.id == item.vault_id) {
                        return Err(fail(VAULT_GONE));
                    }
                    let mut fields = item.fields.clone();
                    onepassword::fields::normalize(&mut fields).map_err(fail)?;
                    let made = Item {
                        id: new_id(),
                        title: item.title.clone(),
                        category: item.category,
                        vault_id: item.vault_id.clone(),
                        fields,
                        sections: item.sections.clone(),
                        notes: item.notes.clone(),
                        tags: item.tags.clone(),
                        websites: item.websites.clone(),
                        version: 0,
                        files: Vec::new(),
                        document: None,
                        created_at: now,
                        updated_at: now,
                    };
                    let rev = self.rev();
                    let id = made.id.clone();
                    self.data.entries.push(Entry { item: made, state: *state, remote: None, dirty: true, rev, added: None });
                    select.push(id.clone());
                    inverse.push(crate::undo::Step::Delete(id));
                }
                crate::undo::Step::Delete(id) => {
                    if let Some(at) = self.data.entries.iter().position(|e| &e.item.id == id) {
                        let removed = self.data.entries.remove(at);
                        if removed.remote.is_some() {
                            self.data.tombstones.push(Tombstone { vault: removed.item.vault_id.clone(), id: removed.item.id.clone() });
                        }
                        inverse.push(crate::undo::Step::Recreate { item: Box::new(removed.item), state: removed.state });
                    }
                }
            }
        }
        // Reverse inverse order so undoing a multi-step batch unwinds cleanly.
        inverse.reverse();
        self.save()?;
        Ok((inverse, select))
    }

    /// Make a vault here (in 1Password at the next sync, in the first
    /// account): it as it is now.
    pub fn create_vault(&mut self, title: &str, description: &str) -> Result<VaultOverview> {
        let title = title.trim();
        if title.is_empty() {
            return Err(fail("A vault needs a name."));
        }
        let now = Utc::now();
        let v = VaultOverview {
            id: format!("{LOCAL}{}", new_id()),
            title: title.to_owned(),
            description: description.trim().to_owned(),
            vault_type: VaultType::UserCreated,
            active_item_count: 0,
            content_version: 0,
            attribute_version: 0,
            created_at: now,
            updated_at: now,
        };
        self.data.vaults.push(v.clone());
        self.data.vault_changes.push(VaultChange::Create { id: v.id.clone(), title: v.title.clone(), description: v.description.clone() });
        self.save()?;
        Ok(v)
    }

    /// Rename and describe vault `id` (in 1Password too at the next
    /// sync, if it's there or is to be made there).
    pub fn edit_vault(&mut self, id: &str, title: &str, description: &str) -> Result<VaultOverview> {
        let title = title.trim();
        if title.is_empty() {
            return Err(fail("A vault needs a name."));
        }
        let v = self.data.vaults.iter_mut().find(|v| v.id == id).ok_or_else(|| fail(VAULT_GONE))?;
        v.title = title.to_owned();
        v.description = description.trim().to_owned();
        v.updated_at = Utc::now();
        let v = v.clone();
        let synced = self.data.vault_account.contains_key(id);
        match self.data.vault_changes.iter_mut().find(|c| c.id() == id) {
            Some(VaultChange::Create { title, description, .. } | VaultChange::Edit { title, description, .. }) => {
                *title = v.title.clone();
                *description = v.description.clone();
            }
            Some(VaultChange::Delete { .. }) => return Err(fail(VAULT_GONE)),
            None if synced => self.data.vault_changes.push(VaultChange::Edit { id: id.to_owned(), title: v.title.clone(), description: v.description.clone() }),
            None => {}
        }
        self.save()?;
        Ok(v)
    }

    /// Delete vault `id` and every item in it, here now and in 1Password
    /// at the next sync; how many items went.
    pub fn delete_vault(&mut self, id: &str) -> Result<usize> {
        let v = self.data.vaults.iter().find(|v| v.id == id).cloned().ok_or_else(|| fail(VAULT_GONE))?;
        if !deletable(&v) {
            return Err(fail(olo_kit::tr!("“{}” can’t be deleted: 1Password keeps it for every account.", v.title)));
        }
        let before = self.data.entries.len();
        self.data.entries.retain(|e| e.item.vault_id != id);
        let gone = before - self.data.entries.len();
        self.data.tombstones.retain(|t| t.vault != id);
        self.data.synced.remove(id);
        self.data.vaults.retain(|v| v.id != id);
        // Never made in 1Password: nothing to send. Else the vault goes
        // there too (which takes its items), whatever was to change in it.
        let made_here = self.data.vault_changes.iter().any(|c| matches!(c, VaultChange::Create { id: i, .. } if i == id));
        self.data.vault_changes.retain(|c| c.id() != id);
        if !made_here && self.data.vault_account.contains_key(id) {
            self.data.vault_changes.push(VaultChange::Delete { id: id.to_owned(), title: v.title });
        }
        self.save()?;
        Ok(gone)
    }

    /// Changes not yet in 1Password.
    pub fn pending(&self) -> usize {
        self.data.entries.iter().filter(|e| e.dirty).count() + self.data.tombstones.len() + self.data.vault_changes.len()
    }

    /// Whether `vault` is synced with `account` (`home`: the first
    /// account, which also takes the vaults made here).
    fn ours(&self, vault: &str, account: &str, home: bool) -> bool {
        self.data.vault_account.get(vault).map_or(home, |a| a == account)
    }

    /// What a sync with `account` starts from. Changes nothing.
    pub fn snapshot(&self, account: &str, home: bool) -> Snapshot {
        let ours = |vault: &str| self.ours(vault, account, home);
        Snapshot {
            account: account.to_string(),
            label: String::new(),
            home,
            synced: self.data.synced.iter().filter(|(v, _)| ours(v)).map(|(v, n)| (v.clone(), *n)).collect(),
            entries: self
                .data
                .entries
                .iter()
                .filter(|e| ours(&e.item.vault_id))
                .map(|e| Entry { item: e.item.clone(), state: e.state, remote: e.remote.clone(), dirty: e.dirty, rev: e.rev, added: None })
                .collect(),
            tombstones: self.data.tombstones.iter().filter(|t| ours(&t.vault)).cloned().collect(),
            vaults: self.data.vaults.clone(),
            // (Vaults made here go to the first account.)
            vault_changes: self.data.vault_changes.iter().filter(|c| ours(c.id())).cloned().collect(),
            kept_files: self.kept_files(),
        }
    }

    /// Where the files attached to items are kept: beside the store, one
    /// sealed file each (as the store is, with its key), named by
    /// 1Password's id for it. Not in the store itself, which is written
    /// whole at each change: a document can be large.
    fn files_dir(&self) -> PathBuf {
        match &self.protected {
            Some(store) => store.header.files_dir(&self.file),
            None => self.file.with_file_name("passwords-files"),
        }
    }

    /// The ids of the files kept here.
    pub fn kept_files(&self) -> HashSet<String> {
        std::fs::read_dir(self.files_dir()).map(|d| d.flatten().filter_map(|e| e.file_name().into_string().ok()).filter(|n| file_id_ok(n)).collect()).unwrap_or_default()
    }

    /// File `id`'s content, if it's kept here.
    pub fn file(&self, id: &str) -> Option<Zeroizing<Vec<u8>>> {
        if !file_id_ok(id) {
            return None;
        }
        let bytes = std::fs::read(self.files_dir().join(id)).ok()?;
        match &self.protected {
            Some(store) => sealed::decrypt(&self.key, &store.header.attachment(id), &bytes),
            None => open(&self.key, &bytes).ok(),
        }
    }

    fn keep_file(&self, id: &str, content: &[u8]) -> std::io::Result<()> {
        if !file_id_ok(id) {
            return Err(std::io::Error::other("not a file's id"));
        }
        if let Some(store) = &self.protected {
            use std::os::unix::fs::DirBuilderExt;
            let dir = self.files_dir();
            std::fs::DirBuilder::new().recursive(true).mode(0o700).create(&dir)?;
            std::fs::File::open(dir.parent().unwrap())?.sync_all()?;
            return migrate::save(&dir.join(id), &sealed::encrypt(&self.key, &store.header.attachment(id), content));
        }
        write_private(&self.files_dir().join(id), &seal(&self.key, content))
    }

    /// The files kept here that no item has any more, removed.
    fn prune_files(&self) {
        let wanted: HashSet<&str> = self.data.entries.iter().flat_map(|e| e.item.files.iter().map(|f| f.attributes.id.as_str()).chain(e.item.document.as_ref().map(|d| d.id.as_str()))).collect();
        for id in self.kept_files() {
            if !wanted.contains(id.as_str()) {
                let _ = std::fs::remove_file(self.files_dir().join(&id));
            }
        }
    }

    /// Stop syncing with `account`: its vaults and their items go from
    /// here (items made here and never sent stay, in the local vault, to
    /// go to the first account). Nothing changes in 1Password.
    pub fn remove_account(&mut self, account: &str) -> Result<()> {
        let gone: HashSet<String> = self.data.vault_account.iter().filter(|(_, a)| *a == account).map(|(v, _)| v.clone()).collect();
        self.data.entries.retain(|e| !gone.contains(&e.item.vault_id) || e.remote.is_none());
        let local = local_vault();
        let mut kept = false;
        for e in self.data.entries.iter_mut().filter(|e| gone.contains(&e.item.vault_id)) {
            e.added = None;
            e.item.vault_id = local.id.clone();
            e.dirty = true;
            kept = true;
        }
        self.data.tombstones.retain(|t| !gone.contains(&t.vault));
        self.data.vault_changes.retain(|c| !gone.contains(c.id()));
        self.data.synced.retain(|v, _| !gone.contains(v));
        self.data.vaults.retain(|v| !gone.contains(&v.id));
        self.data.vault_account.retain(|_, a| a != account);
        if (kept || self.data.vaults.is_empty()) && !self.data.vaults.iter().any(|v| v.id == local.id) {
            self.data.vaults.push(local);
        }
        self.save()
    }

    /// Erase everything kept here (items, pending changes, which account
    /// was synced) for a fresh start. Nothing is sent to 1Password.
    pub fn reset(&mut self) -> Result<()> {
        self.data.zeroize();
        self.data = Data { vaults: vec![local_vault()], ..Default::default() };
        // (Its files go once nothing kept has them.)
        self.save()?;
        self.prune_files();
        Ok(())
    }

    /// The store, editor and sharing list address items by ID. Check the
    /// entire report before modifying even its first entry. A confirmed
    /// upload frees its local ID for a subsequent fetch in another vault.
    fn check_sync_ids(&self, changes: &[Change]) -> Result<()> {
        if !changes.iter().any(|c| matches!(c, Change::Fetched { .. } | Change::Pushed { .. })) {
            return Ok(());
        }
        // A newly assigned ID must be the upload's alone, even when
        // its receipt is followed by a fetch in the same report.
        let mut assigned = HashSet::new();
        for change in changes {
            if let Change::Pushed { local_id, item, .. } = change
                && local_id != &item.id
                && (item.id.is_empty() || !assigned.insert(item.id.as_str()))
            {
                return Err(fail(ID_CONFLICT));
            }
        }
        if self.data.tombstones.iter().any(|t| assigned.contains(t.id.as_str())) {
            return Err(fail(ID_CONFLICT));
        }
        let mut items = HashMap::with_capacity(self.data.entries.len());
        for e in &self.data.entries {
            let removed_if_gone = e.remote.is_some() && !e.dirty;
            let local_rev = e.remote.is_none().then_some(e.rev);
            if assigned.contains(e.item.id.as_str()) || items.insert(e.item.id.as_str(), (e.item.vault_id.as_str(), removed_if_gone, local_rev)).is_some() {
                return Err(fail(ID_CONFLICT));
            }
        }
        let mut vaults = HashMap::new();
        for change in changes {
            match change {
                Change::VaultMade { local, vault, .. } => {
                    vaults.insert(local.as_str(), vault.id.as_str());
                }
                Change::Gone { id } if items.get(id.as_str()).is_some_and(|(_, remove, _)| *remove) => {
                    items.remove(id.as_str());
                }
                Change::Pushed { local_id, rev, item, .. } if local_id != &item.id => {
                    if let Some(&(vault, _, local_rev)) = items.get(local_id.as_str()) {
                        let moved = local_rev.is_some_and(|r| r != *rev) && vaults.get(vault).copied().unwrap_or(vault) != item.vault_id;
                        if !moved {
                            items.remove(local_id.as_str());
                        }
                    }
                }
                Change::Fetched { item, .. } | Change::Pushed { item, .. } => {
                    if assigned.contains(item.id.as_str()) || items.get(item.id.as_str()).is_some_and(|&(vault, _, _)| vaults.get(vault).copied().unwrap_or(vault) != item.vault_id) {
                        return Err(fail(ID_CONFLICT));
                    }
                    items.entry(&item.id).or_insert((&item.vault_id, true, None));
                }
                _ => {}
            }
        }
        Ok(())
    }

    /// Apply what a sync learned. Returns the ids that changed
    /// (old, new) when ours reached 1Password under new ones.
    pub fn apply(&mut self, changes: Vec<Change>) -> Result<Vec<(String, String)>> {
        self.check_sync_ids(&changes)?;
        let mut owners = self.data.shares.owners(&self.data.entries);
        let mut renamed = Vec::new();
        for change in changes {
            match change {
                Change::Vaults { account, vaults, home } => self.apply_vaults(account, vaults, home, &mut owners),
                Change::Listed { vault, content_version } => {
                    self.data.synced.insert(vault, content_version);
                }
                Change::Fetched { item, state } => self.apply_fetched(*item, state, &mut owners),
                Change::FileKept { id, content } => {
                    if let Err(e) = self.keep_file(&id, &content.0) {
                        tracing::warn!("couldn't keep file {id}: {e}");
                    }
                }
                Change::Archived { id, updated_at } => {
                    let rev = self.rev();
                    if let Some(e) = self.data.entries.iter_mut().find(|e| e.item.id == id && !e.dirty)
                        && let Some(remote) = e.remote.as_mut()
                    {
                        remote.updated_at = updated_at;
                        remote.state = ItemState::Archived;
                        e.state = ItemState::Archived;
                        e.rev = rev;
                    }
                }
                Change::Gone { id } => {
                    if let Some(at) = self.data.entries.iter().position(|e| e.item.id == id && e.remote.is_some()) {
                        if self.data.entries[at].dirty {
                            // Changed here: keep it, as a new item.
                            self.data.entries[at].remote = None;
                        } else {
                            owners.remove(&id);
                            self.data.entries.remove(at);
                        }
                    }
                }
                Change::Pushed { local_id, rev, item, state } => {
                    let remote = Remote { version: item.version, updated_at: item.updated_at, state };
                    // A move before the first upload finishes keeps the
                    // local ID. Leave it pending in the chosen vault. Only
                    // the confirmed upload in a known vault can be offered
                    // for deletion at the next review.
                    if local_id != item.id && self.entry(&local_id).is_some_and(|e| e.remote.is_none() && e.rev != rev && e.item.vault_id != item.vault_id) {
                        if self.data.vault_account.contains_key(&item.vault_id) {
                            self.data.tombstones.push(Tombstone { vault: item.vault_id.clone(), id: item.id.clone() });
                        }
                        continue;
                    }
                    let entry = self.entry_mut(&local_id);
                    // A receipt for a previously synced item can also
                    // arrive as a download matching a pending edit.
                    if local_id == item.id && entry.as_ref().is_some_and(|e| e.remote.is_some() && e.item.created_at != item.created_at) {
                        owners.remove(&local_id);
                    }
                    if local_id != item.id && entry.is_some() {
                        if let Some(original) = owners.remove(&local_id) {
                            owners.insert(item.id.clone(), original);
                        }
                        renamed.push((local_id.clone(), item.id.clone()));
                    }
                    match entry {
                        Some(e) if e.rev == rev => {
                            e.item = *item;
                            e.state = state;
                            e.added = None;
                            e.remote = Some(remote);
                            e.dirty = false;
                        }
                        Some(e) => {
                            // Changed again meanwhile: still to send, now
                            // against 1Password's copy.
                            e.item.id = item.id.clone();
                            e.item.vault_id = item.vault_id.clone();
                            e.item.version = item.version;
                            e.added = None;
                            e.remote = Some(remote);
                        }
                        // Deleted meanwhile.
                        None => self.data.tombstones.push(Tombstone { vault: item.vault_id.clone(), id: item.id.clone() }),
                    }
                }
                Change::Buried(t) => self.data.tombstones.retain(|x| *x != t),
                Change::VaultMade { account, local, vault, title, description } => self.apply_made(account, &local, vault, title, description),
                Change::VaultEdited { id, title, description } => {
                    self.data.vault_changes.retain(|c| !matches!(c, VaultChange::Edit { id: i, title: t, description: d } if *i == id && *t == title && *d == description));
                }
                Change::VaultDeleted { id } => {
                    self.data.vault_changes.retain(|c| !matches!(c, VaultChange::Delete { id: i, .. } if *i == id));
                    self.data.vault_account.remove(&id);
                    self.data.synced.remove(&id);
                }
            }
        }
        self.data.shares.follow(owners);
        self.data.last_sync = Some(Utc::now());
        // After the rename the file has the new IDs and no receipt key.
        // Keep the mapping for the draft even if syncing the directory
        // fails. Recovery still has to confirm the file before a retry.
        let mut published = false;
        let written = self.save_sync(|| published = true);
        if published {
            self.renamed.extend(renamed.iter().cloned());
        }
        written?;
        // (Files no item has any more go: an item gone, or its file taken off.)
        self.prune_files();
        Ok(renamed)
    }

    /// Where items with no vault in 1Password go: Personal (or Private,
    /// or Employee), else the first.
    pub fn default_vault(vaults: &[VaultOverview]) -> Option<&VaultOverview> {
        vaults.iter().find(|v| v.vault_type == VaultType::Personal).or_else(|| vaults.iter().find(|v| matches!(v.title.as_str(), "Personal" | "Private" | "Employee"))).or(vaults.first())
    }

    fn apply_vaults(&mut self, account: String, mut remote: Vec<VaultOverview>, home: bool, owners: &mut HashMap<String, String>) {
        let Some(home_vault) = Self::default_vault(&remote).map(|v| v.id.clone()) else { return };
        // What's still to change in 1Password stays as it is here: a vault
        // made here (to be made there), renamed or described, deleted.
        let made: HashSet<String> = self.data.vault_changes.iter().filter_map(|c| matches!(c, VaultChange::Create { .. }).then(|| c.id().to_owned())).collect();
        remote.retain(|v| !self.data.vault_changes.iter().any(|c| matches!(c, VaultChange::Delete { id, .. } if *id == v.id)));
        for v in &mut remote {
            if let Some(VaultChange::Edit { title, description, .. }) = self.data.vault_changes.iter().find(|c| matches!(c, VaultChange::Edit { id, .. } if *id == v.id)) {
                v.title = title.clone();
                v.description = description.clone();
            }
        }
        let known: HashSet<&str> = remote.iter().map(|v| v.id.as_str()).collect();
        let map = self.data.vault_account.clone();
        let ours = |vault: &str| map.get(vault).map_or(home, |a| *a == account);
        // This account's items in vaults 1Password doesn't have (the one
        // kept here before any account, or a vault gone there): synced
        // ones go with their vault; changed or new ones move to its
        // default vault, to be sent. Not a vault made here to be made
        // there: its items go after it.
        let stray = |vault: &str| ours(vault) && !known.contains(vault) && !made.contains(vault);
        self.data.entries.retain(|e| {
            if stray(&e.item.vault_id) && e.remote.is_some() && !e.dirty {
                owners.remove(&e.item.id);
                return false;
            }
            true
        });
        for e in self.data.entries.iter_mut().filter(|e| stray(&e.item.vault_id)) {
            e.added = None;
            e.item.vault_id = home_vault.clone();
            e.remote = None;
            e.dirty = true;
        }
        self.data.synced.retain(|id, _| !ours(id) || known.contains(id.as_str()));
        // This account's vaults, as 1Password has them, after the others,
        // then those made here and still to be made there (where they'll
        // be once they are: last).
        let kept: Vec<VaultOverview> = self.data.vaults.iter().filter(|v| made.contains(&v.id)).cloned().collect();
        self.data.vaults.retain(|v| !ours(&v.id) && !made.contains(&v.id));
        self.data.vault_account.retain(|_, a| *a != account);
        for v in &remote {
            self.data.vault_account.insert(v.id.clone(), account.clone());
        }
        self.data.vaults.extend(remote);
        self.data.vaults.extend(kept);
    }

    /// A vault made here reached 1Password as `vault`: its id and its
    /// items' are 1Password's from now on. Renamed meanwhile, the new
    /// name is still to send; deleted meanwhile, it's to be deleted there.
    fn apply_made(&mut self, account: String, local: &str, vault: VaultOverview, title: String, description: String) {
        let id = vault.id.clone();
        self.renamed.insert(local.to_owned(), id.clone());
        let pending = self.data.vault_changes.iter().position(|c| matches!(c, VaultChange::Create { id, .. } if id == local));
        let Some(at) = pending else {
            // Deleted here while it was being made.
            self.data.vault_account.insert(id.clone(), account);
            self.data.vault_changes.push(VaultChange::Delete { id, title: vault.title });
            return;
        };
        let VaultChange::Create { title: now, description: said, .. } = self.data.vault_changes.remove(at) else { unreachable!() };
        if now != title || said != description {
            self.data.vault_changes.push(VaultChange::Edit { id: id.clone(), title: now.clone(), description: said.clone() });
        }
        for v in self.data.vaults.iter_mut().filter(|v| v.id == local) {
            *v = VaultOverview { title: now.clone(), description: said.clone(), ..vault.clone() };
        }
        for e in self.data.entries.iter_mut().filter(|e| e.item.vault_id == local) {
            e.item.vault_id = id.clone();
        }
        self.data.vault_account.insert(id, account);
    }

    fn apply_fetched(&mut self, item: Item, state: ItemState, owners: &mut HashMap<String, String>) {
        let remote = Remote { version: item.version, updated_at: item.updated_at, state };
        let id = item.id.clone();
        let Some(at) = self.data.entries.iter().position(|e| e.item.id == id) else {
            let rev = self.rev();
            self.data.entries.push(Entry { item, state, remote: Some(remote), dirty: false, rev, added: None });
            return;
        };
        let entry = &self.data.entries[at];
        if entry.dirty && entry.remote.as_ref().is_some_and(|r| r.version != remote.version) {
            // Changed on both sides: 1Password's stays as the item, ours
            // is kept beside it as a copy, to be sent as a new item.
            let mut copy = entry.clone();
            copy.item.id = new_id();
            copy.item.title = format!("{} (conflict)", copy.item.title);
            copy.remote = None;
            copy.changed(self.rev());
            self.data.entries.push(copy);
        } else if entry.dirty {
            // Only ours changed; it still goes up.
            return;
        }
        // A removal and a replacement can both happen between syncs.
        // A matching address alone cannot carry a sharing choice over.
        if self.data.entries[at].item.created_at != item.created_at {
            owners.remove(&id);
        }
        let rev = self.rev();
        self.data.entries[at] = Entry { item, state, remote: Some(remote), dirty: false, rev, added: None };
    }
}

impl Drop for Vault {
    fn drop(&mut self) {
        self.data.zeroize();
    }
}

impl Zeroize for Data {
    fn zeroize(&mut self) {
        // Best effort: the secrets' strings go when the entries do.
        for e in &mut self.entries {
            e.item.zeroize();
        }
    }
}

#[cfg(test)]
mod tests {
    use onepassword::{ItemCategory, ItemField, ItemFieldType};

    use super::*;

    /// A store, and its key, as a backup brings them to another home:
    /// `OLO_BACKUP_TEST=make` makes one with a login in it (its key in the
    /// login keyring), `=check` opens it and finds the login. Only on a
    /// private test bus (tools/dev/private-keyring), never the person's
    /// keyring; the config directory as `XDG_CONFIG_HOME` has it.
    #[test]
    #[ignore]
    fn through_a_backup() {
        let bus = std::env::var("DBUS_SESSION_BUS_ADDRESS").unwrap_or_default();
        assert!(bus.contains("/var/tmp/olo-dev/"), "not a private test bus: {bus}");
        assert!(std::env::var("XDG_CONFIG_HOME").is_ok_and(|c| c.starts_with("/var/tmp/")), "not a scratch config directory");
        match std::env::var("OLO_BACKUP_TEST").as_deref() {
            Ok("make") => {
                let mut v = Vault::open().unwrap();
                login(&mut v, "Backup test");
                v.save().unwrap();
            }
            Ok("check") => {
                let v = Vault::open().unwrap();
                let vault = v.data.vaults[0].id.clone();
                let item = v.items(&vault).into_iter().find(|i| i.title == "Backup test").expect("the login came along");
                let full = v.get(&vault, &item.id).unwrap();
                assert!(full.fields.iter().any(|f| f.value == "hunter2"));
            }
            other => panic!("OLO_BACKUP_TEST=make or check, not {other:?}"),
        }
    }

    /// A program allowed an item for good is kept in the store, so it's
    /// still allowed after Passwords (or the computer) starts again, until
    /// taken back; a store from before there were any opens with none. An
    /// earlier release's approval for OTalk's program covered every app
    /// that runs it, and is not kept.
    #[test]
    fn apps_allowed_for_good_are_kept() {
        let (mut v, dir) = fresh("allowed");
        assert!(v.data.allowed.is_empty());
        let weather = Allowed { program: "/home/me/.local/bin/olo-weather".into(), app: None, reference: "op://Personal/Tomorrow/credential".into(), since: Utc::now() };
        let any_app = Allowed { program: "/home/me/.local/bin/olo-otalk".into(), ..weather.clone() };
        let rex = Allowed { app: Some(Owner { installation: [1; 16], epoch: 0, app_id: "rex".into(), app: "Rex".into() }), ..any_app.clone() };
        v.data.allowed = vec![weather.clone(), any_app, rex.clone()];
        v.save().unwrap();
        drop(v);
        let mut v = Vault::open_at(dir.join("passwords.vault"), Some(&dir.join("key"))).unwrap();
        assert_eq!(v.data.allowed, vec![weather, rex]);
        v.data.allowed.clear();
        v.save().unwrap();
        let v = Vault::open_at(dir.join("passwords.vault"), Some(&dir.join("key"))).unwrap();
        assert!(v.data.allowed.is_empty(), "taken back");
        let old: Data = serde_json::from_str(r#"{"vaults":[],"entries":[]}"#).unwrap();
        assert!(old.allowed.is_empty());
        let old: Data = serde_json::from_str(r#"{"allowed":[{"program":"/bin/olo-weather","reference":"op://a/b/c","since":"2026-11-15T09:00:00Z"}]}"#).unwrap();
        assert!(matches!(&old.allowed[..], [weather] if weather.app.is_none() && weather.reference == "op://a/b/c"));
    }

    /// A fresh store in a directory of its own, its key in a file there; the directory
    /// removed as the test ends, a failing one's too.
    fn fresh(name: &str) -> (Vault, crate::test_dir::TestDir) {
        let dir = crate::test_dir::TestDir::new(&format!("vault-test-{name}"));
        (Vault::open_at(dir.join("passwords.vault"), Some(&dir.join("key"))).unwrap(), dir)
    }

    pub(super) fn login(v: &mut Vault, title: &str) -> Item {
        let vault = v.data.vaults[0].id.clone();
        let mut p = ItemCreateParams::new(ItemCategory::Login, vault, title);
        p.fields = vec![ItemField::new("password", "password", ItemFieldType::Concealed, "hunter2")];
        v.create(&p).unwrap()
    }

    /// Make a version 1 store in the disposable login set up by security-reload-guest.
    #[test]
    #[ignore = "only in an armada-vm guest"]
    fn guest_fixture() {
        use ssh_key::private::{Ed25519Keypair, KeypairData};
        use std::fs;
        let name = std::env::var("OLO_TEST_GUEST").unwrap();
        assert!(name.starts_with("olo-d-") && name.len() == 18);
        assert_eq!(fs::read_to_string("/proc/sys/kernel/hostname").unwrap().trim(), name);
        assert_eq!(fs::read_to_string("/run/olo-security-guest").unwrap(), name);
        assert_eq!(path(), Path::new("/home/sam/.config/olo/passwords.vault"));
        assert!(!path().try_exists().unwrap());
        let mut v = Vault::open_at(path(), None).unwrap();
        login(&mut v, "ana");
        let id = &v.data.vaults[0].id;
        let mut key = ItemCreateParams::new(ItemCategory::SshKey, id.clone(), "sam");
        let document = ItemCreateParams::new(ItemCategory::Document, id.clone(), "kim");
        let private = ssh_key::PrivateKey::new(KeypairData::Ed25519(Ed25519Keypair::from_seed(&random())), "").unwrap();
        key.fields = vec![ItemField::new("private_key", "private key", ItemFieldType::SshKey, private.to_openssh(ssh_key::LineEnding::LF).unwrap().as_str())];
        v.create(&key).unwrap();
        fs::write("/home/sam/sam.pub", private.public_key().to_openssh().unwrap()).unwrap();
        let mut item = v.create(&document).unwrap();
        item.document = Some(onepassword::FileAttributes { name: "notes.txt".into(), id: "notes".into(), size: 5 });
        v.keep_file("notes", b"notes").unwrap();
        v.put(&item).unwrap();
    }

    /// An item as 1Password would send it.
    fn theirs(id: &str, version: u32) -> Item {
        let now = Utc::now();
        Item {
            id: id.into(),
            title: id.to_uppercase(),
            category: ItemCategory::Login,
            vault_id: "v1".into(),
            fields: vec![ItemField::new("password", "password", ItemFieldType::Concealed, "remote")],
            sections: Vec::new(),
            notes: String::new(),
            tags: Vec::new(),
            websites: Vec::new(),
            version,
            files: Vec::new(),
            document: None,
            created_at: now,
            updated_at: now,
        }
    }

    fn remote_vault(id: &str) -> VaultOverview {
        VaultOverview { id: id.into(), title: "Private".into(), ..local_vault() }
    }

    fn two_accounts(name: &str) -> (Vault, crate::test_dir::TestDir) {
        let (mut v, dir) = fresh(name);
        v.apply(vec![
            Change::Vaults { account: "one".into(), vaults: vec![remote_vault("v1")], home: true },
            Change::Vaults { account: "two".into(), vaults: vec![remote_vault("w1")], home: false },
            Change::Fetched { item: Box::new(theirs("taken", 1)), state: ItemState::Active },
        ])
        .unwrap();
        (v, dir)
    }

    #[test]
    fn reused_id_in_a_second_account_does_not_replace_a_clean_login() {
        let (mut v, dir) = two_accounts("fetch-collision");
        let other = Item { title: "Second".into(), vault_id: "w1".into(), ..theirs("taken", 2) };
        let result = v.apply(vec![Change::Fetched { item: Box::new(theirs("added", 1)), state: ItemState::Active }, Change::Fetched { item: Box::new(other), state: ItemState::Active }]);
        assert_eq!(v.get("v1", "taken").unwrap().title, "TAKEN");
        assert!(result.is_err() && v.get("v1", "added").is_err());
        drop(v);
        let v = Vault::open_at(dir.join("passwords.vault"), Some(&dir.join("key"))).unwrap();
        assert_eq!(v.items("v1")[0].title, "TAKEN");
        assert!(v.items("w1").is_empty());
    }

    #[test]
    fn reused_id_returned_by_an_upload_leaves_both_accounts_intact() {
        let (mut v, dir) = two_accounts("push-collision");
        let local = v.create(&ItemCreateParams::new(ItemCategory::Login, "w1", "Second")).unwrap();
        let rev = v.entry(&local.id).unwrap().rev;
        let sent = Item { id: "taken".into(), version: 1, ..local.clone() };
        let result = v.apply(vec![Change::Pushed { local_id: local.id.clone(), rev, item: Box::new(sent), state: ItemState::Active }]);
        assert_eq!(v.items("w1")[0].id, local.id);
        assert!(result.is_err());
        drop(v);
        let v = Vault::open_at(dir.join("passwords.vault"), Some(&dir.join("key"))).unwrap();
        assert_eq!(v.get("v1", "taken").unwrap().title, "TAKEN");
        assert_eq!(v.get("w1", &local.id).unwrap().title, "Second");
    }

    #[test]
    fn an_orphaned_share_never_grants_a_replacement_login() {
        let (mut v, dir) = two_accounts("stale-shares");
        let chosen = login(&mut v, "Chosen");
        let private = login(&mut v, "Private");
        let rev = v.entry(&private.id).unwrap().rev;
        v.data.shares.everywhere = vec!["taken".into(), "common".into(), "assigned".into()];
        v.data.shares.screens.insert("agent".into(), ScreenShares { add: vec![chosen.id.clone(), "extra".into()], remove: vec!["taken".into(), "common".into()] });
        v.save().unwrap();
        let fetch = |id| Change::Fetched { item: Box::new(Item { vault_id: "w1".into(), ..theirs(id, 1) }), state: ItemState::Active };
        let sent = Item { id: "assigned".into(), version: 1, ..private.clone() };
        v.apply(vec![fetch("common"), fetch("extra"), Change::Pushed { local_id: private.id, rev, item: Box::new(sent), state: ItemState::Active }]).unwrap();
        drop(v);
        let mut v = Vault::open_at(dir.join("passwords.vault"), Some(&dir.join("key"))).unwrap();
        assert_eq!(v.items("w1").len(), 2);
        assert_eq!(v.get("v1", "assigned").unwrap().title, "Private");
        let screens = dir.join("screens");
        let mut written = HashMap::new();
        v.write_copies_in(&screens, &mut written);
        let titles = |screen| {
            let copy = Vault::open_shared_in(&screens, screen).unwrap();
            let mut titles: Vec<_> = copy.data.entries.iter().map(|e| e.item.title.clone()).collect();
            titles.sort();
            titles
        };
        assert_eq!(titles("other"), ["TAKEN"]);
        assert_eq!(titles("agent"), ["Chosen"]);
        assert_eq!(v.data.shares.everywhere, ["taken"]);
        assert_eq!(v.data.shares.screens["agent"], ScreenShares { add: vec![chosen.id], remove: vec!["taken".into()] });

        // Only a new explicit choice can share the downloaded login.
        v.data.shares.screens.get_mut("agent").unwrap().add.push("extra".into());
        v.save().unwrap();
        v.write_copies_in(&screens, &mut written);
        assert_eq!(titles("agent"), ["Chosen", "EXTRA"]);
        assert_eq!(titles("other"), ["TAKEN"]);

        // Losing a whole vault retires its choices as well.
        v.apply(vec![Change::Vaults { account: "two".into(), vaults: vec![remote_vault("w2")], home: false }]).unwrap();
        v.write_copies_in(&screens, &mut written);
        assert_eq!(titles("agent"), ["Chosen"]);
        assert!(!v.data.shares.of(Some("agent")).contains("extra"));
    }

    #[test]
    fn sharing_follows_an_edit_but_not_a_new_login_at_the_same_address() {
        let (mut v, dir) = two_accounts("replaced-in-place");
        let screens = dir.join("screens");
        let mut written = HashMap::new();
        v.data.shares.everywhere = vec!["taken".into()];
        let update = |item| Change::Fetched { item: Box::new(item), state: ItemState::Active };
        let edited = Item { title: "Updated".into(), version: 2, ..v.get("v1", "taken").unwrap() };
        v.apply(vec![update(edited.clone())]).unwrap();
        v.write_copies_in(&screens, &mut written);
        let screen = || Vault::open_shared_in(&screens, "agent").unwrap();
        assert_eq!(screen().get("v1", "taken").unwrap().title, "Updated");

        // Both the removal and replacement happened between syncs.
        let replacement = Item { title: "Replacement".into(), created_at: edited.created_at + chrono::Duration::seconds(30), ..edited };
        v.apply(vec![update(replacement)]).unwrap();
        v.write_copies_in(&screens, &mut written);
        assert_eq!(v.get("v1", "taken").unwrap().title, "Replacement");
        assert!(screen().items("v1").is_empty());

        // A remote copy matching a pending edit is also a sync receipt.
        v.data.shares.everywhere.push("taken".into());
        let current = v.get("v1", "taken").unwrap();
        let received = Item { created_at: current.created_at + chrono::Duration::seconds(30), ..current };
        let rev = v.entry("taken").unwrap().rev;
        v.apply(vec![Change::Pushed { local_id: "taken".into(), rev, item: Box::new(received), state: ItemState::Active }]).unwrap();
        let reopened = Vault::open_at(dir.join("passwords.vault"), Some(&dir.join("key"))).unwrap();
        assert!(reopened.data.shares.everywhere.is_empty());
    }

    #[test]
    fn an_orphaned_share_clears_only_with_the_saved_sync() {
        let (mut v, dir) = two_accounts("share-rollback");
        v.data.shares.everywhere = vec!["taken".into()];
        v.save().unwrap();
        let changes =
            || vec![Change::Gone { id: "taken".into() }, Change::Fetched { item: Box::new(Item { vault_id: "w1".into(), title: "New owner".into(), ..theirs("taken", 1) }), state: ItemState::Active }];
        let saved = dir.join("passwords.vault");
        let prior = dir.join("prior");
        std::fs::rename(&saved, &prior).unwrap();
        std::fs::create_dir(&saved).unwrap();
        assert!(v.apply(changes()).is_err());
        std::fs::remove_dir(&saved).unwrap();
        std::fs::rename(&prior, &saved).unwrap();
        assert!(v.recover(false).unwrap());
        assert_eq!(v.get("v1", "taken").unwrap().title, "TAKEN");
        assert_eq!(v.data.shares.everywhere, ["taken"]);
        v.apply(changes()).unwrap();
        drop(v);
        let reopened = Vault::open_at(saved, Some(&dir.join("key"))).unwrap();
        assert_eq!(reopened.get("w1", "taken").unwrap().title, "New owner");
        assert!(reopened.data.shares.everywhere.is_empty());
    }

    #[test]
    fn reused_id_does_not_grant_the_new_login_to_an_agent_screen() {
        let (mut v, dir) = two_accounts("rename-shares");
        let common = login(&mut v, "Tickets");
        let chosen = login(&mut v, "Travel");
        v.data.shares.everywhere = vec![common.id.clone()];
        v.data.shares.screens.insert("agent".into(), ScreenShares { add: vec![chosen.id.clone()], remove: vec![common.id.clone()] });
        v.save().unwrap();
        let mut changes = Vec::new();
        for (local, new) in [(common, "tickets"), (chosen, "travel")] {
            let rev = v.entry(&local.id).unwrap().rev;
            let other = Item { vault_id: "w1".into(), title: "Unrelated".into(), ..theirs(&local.id, 1) };
            let sent = Item { id: new.into(), version: 1, ..local.clone() };
            changes.push(Change::Pushed { local_id: local.id, rev, item: Box::new(sent), state: ItemState::Active });
            changes.push(Change::Fetched { item: Box::new(other), state: ItemState::Active });
        }
        v.apply(changes).unwrap();
        drop(v);
        let v = Vault::open_at(dir.join("passwords.vault"), Some(&dir.join("key"))).unwrap();
        let screens = dir.join("screens");
        v.write_copies_in(&screens, &mut HashMap::new());
        let titles = |screen| Vault::open_shared_in(&screens, screen).unwrap().items("v1").into_iter().map(|o| o.title).collect::<Vec<_>>();
        for (screen, allowed) in [("other", "Tickets"), ("agent", "Travel")] {
            assert!(Vault::open_shared_in(&screens, screen).unwrap().items("w1").is_empty(), "the other account reached {screen}");
            assert_eq!(titles(screen), [allowed]);
        }
    }

    /// Shared with agent screens: every screen's copy has what every
    /// screen has, a screen given more or less a copy of its own, each
    /// opened with its own key alone; archived items stay out; a screen
    /// back to what every screen has loses its own copy.
    #[test]
    fn shared_with_screens() {
        let (mut v, dir) = fresh("shares");
        let screens = dir.join("screens");
        let (bank, mail, wifi) = (login(&mut v, "Bank"), login(&mut v, "Mail"), login(&mut v, "Wi-Fi"));
        v.data.shares.everywhere = vec![mail.id.clone(), wifi.id.clone()];
        v.data.shares.screens.insert("agent".into(), ScreenShares { add: vec![bank.id.clone()], remove: vec![wifi.id.clone()] });
        let mut written = HashMap::new();
        v.write_copies_in(&screens, &mut written);
        let titles = |screen: &str| {
            let mut t: Vec<String> = Vault::open_shared_in(&screens, screen).unwrap().data.entries.iter().map(|e| e.item.title.clone()).collect();
            t.sort();
            t
        };
        assert_eq!(titles("agent"), ["Bank", "Mail"]);
        assert_eq!(titles("other"), ["Mail", "Wi-Fi"]);
        // Sealed, each with its own key, secrets and all.
        let copy = shared::copy_path_in(&screens, Some("agent"));
        assert!(!std::fs::read(&copy).unwrap().windows(7).any(|w| w == b"hunter2"));
        assert_eq!(Vault::open_shared_in(&screens, "agent").unwrap().get("", &bank.id).unwrap().password(), Some("hunter2"));
        assert!(Vault::open_at(copy.clone(), Some(&shared::key_path(&shared::copy_path_in(&screens, None)))).is_err());
        // Unchanged, not written again.
        let at = std::fs::metadata(&copy).unwrap().modified().unwrap();
        v.write_copies_in(&screens, &mut written);
        assert_eq!(std::fs::metadata(&copy).unwrap().modified().unwrap(), at);
        // Archived: gone from what's shared.
        v.archive("", &mail.id).unwrap();
        v.write_copies_in(&screens, &mut written);
        assert_eq!(titles("other"), ["Wi-Fi"]);
        // Back to what every screen has: its own copy goes.
        v.data.shares.screens.clear();
        v.write_copies_in(&screens, &mut written);
        assert!(!copy.exists());
        assert_eq!(titles("agent"), ["Wi-Fi"]);
        // Nothing shared yet: an empty store, made nowhere.
        let none = dir.join("none");
        assert!(Vault::open_shared_in(&none, "agent").unwrap().data.entries.is_empty() && !none.exists());
    }

    /// A store to try Passwords with (`OLO_FIXTURE_VAULT`, its key in
    /// `OLO_FIXTURE_KEY`): logins and a note in two vaults. `cargo test
    /// --release -p olo-passwords fixture -- --ignored`.
    #[test]
    #[ignore]
    fn fixture() {
        let (Some(file), Some(key)) = (std::env::var_os("OLO_FIXTURE_VAULT"), std::env::var_os("OLO_FIXTURE_KEY")) else { return };
        let mut v = Vault::open_at(PathBuf::from(file), Some(Path::new(&key))).unwrap();
        v.data.vaults.push(VaultOverview { id: format!("{LOCAL}work"), title: "Work".into(), ..local_vault() });
        for (vault, title, user, site) in [
            (0, "Bank", "ben", "https://bank.example.com"),
            (0, "Mail", "ben@example.com", "https://mail.example.com"),
            (1, "GitHub (work)", "ben-work", "https://github.com"),
            (1, "Build server", "deploy", "https://ci.example.org"),
            (1, "Staging database", "admin", "https://db.staging.example.org"),
        ] {
            let mut p = ItemCreateParams::new(ItemCategory::Login, v.data.vaults[vault].id.clone(), title);
            p.fields = vec![ItemField::new("username", "username", ItemFieldType::Text, user), ItemField::new("password", "password", ItemFieldType::Concealed, "correct horse battery staple")];
            p.websites = vec![onepassword::Website { url: site.into(), label: "website".into(), autofill_behavior: onepassword::AutofillBehavior::AnywhereOnWebsite }];
            v.create(&p).unwrap();
        }
        let mut note = ItemCreateParams::new(ItemCategory::SecureNote, v.data.vaults[0].id.clone(), "Wi-Fi at home");
        note.notes = Some("The network is Olo, the key is on the router.".into());
        v.create(&note).unwrap();
    }

    /// A store with a login that has a passkey for example.com, to try a
    /// page's passkey request with (`OLO_FIXTURE_VAULT`, its key in
    /// `OLO_FIXTURE_KEY`; with `OLO_FIXTURE_PASSKEYS=2`, two logins with
    /// one each). `cargo test --release -p olo-passwords passkey_fixture
    /// -- --ignored`.
    #[test]
    #[ignore]
    fn passkey_fixture() {
        let (Some(file), Some(key)) = (std::env::var_os("OLO_FIXTURE_VAULT"), std::env::var_os("OLO_FIXTURE_KEY")) else { return };
        let mut v = Vault::open_at(PathBuf::from(file), Some(Path::new(&key))).unwrap();
        let several = std::env::var("OLO_FIXTURE_PASSKEYS").is_ok_and(|n| n == "2");
        for user in ["ann", "bob"].iter().take(if several { 2 } else { 1 }) {
            let mut p = ItemCreateParams::new(ItemCategory::Login, v.data.vaults[0].id.clone(), "Example");
            p.fields = vec![ItemField::new("username", "username", ItemFieldType::Text, *user)];
            p.fields.extend(crate::passkey::New::generate().fields("example.com", &format!("handle-{user}"), user));
            p.sections = vec![crate::passkey::section()];
            p.websites = vec![onepassword::Website { url: "https://example.com".into(), label: "website".into(), autofill_behavior: onepassword::AutofillBehavior::AnywhereOnWebsite }];
            v.create(&p).unwrap();
        }
    }

    /// A store with a login for a page served at 127.0.0.1 that has a
    /// one-time code (the secret RFC 6238's examples use, in Base32), to
    /// try a page's code field with (`OLO_FIXTURE_VAULT`, its key in
    /// `OLO_FIXTURE_KEY`; with `OLO_FIXTURE_CODES=2`, two such logins).
    /// `cargo test --release -p olo-passwords otp_fixture -- --ignored`.
    #[test]
    #[ignore]
    fn otp_fixture() {
        let (Some(file), Some(key)) = (std::env::var_os("OLO_FIXTURE_VAULT"), std::env::var_os("OLO_FIXTURE_KEY")) else { return };
        let mut v = Vault::open_at(PathBuf::from(file), Some(Path::new(&key))).unwrap();
        let several = std::env::var("OLO_FIXTURE_CODES").is_ok_and(|n| n == "2");
        for user in ["ann", "bob"].iter().take(if several { 2 } else { 1 }) {
            let mut p = ItemCreateParams::new(ItemCategory::Login, v.data.vaults[0].id.clone(), "Local");
            p.fields = vec![
                ItemField::new("username", "username", ItemFieldType::Text, *user),
                ItemField::new("password", "password", ItemFieldType::Concealed, "correct horse battery staple"),
                ItemField::new("one-time password", "one-time password", ItemFieldType::Totp, format!("otpauth://totp/Local:{user}?secret=GEZDGNBVGY3TQOJQGEZDGNBVGY3TQOJQ&issuer=Local")),
            ];
            p.websites = vec![onepassword::Website { url: "http://127.0.0.1".into(), label: "website".into(), autofill_behavior: onepassword::AutofillBehavior::AnywhereOnWebsite }];
            v.create(&p).unwrap();
        }
    }

    /// A store with an SSH key in it, to try the SSH agent with
    /// (`OLO_FIXTURE_VAULT`, its key in `OLO_FIXTURE_KEY`): an Ed25519 key
    /// made from a fixed seed; its public key printed. `cargo test --release
    /// -p olo-passwords ssh_fixture -- --ignored --nocapture`.
    #[test]
    #[ignore]
    fn ssh_fixture() {
        use ssh_key::private::{Ed25519Keypair, KeypairData};
        let (Some(file), Some(key)) = (std::env::var_os("OLO_FIXTURE_VAULT"), std::env::var_os("OLO_FIXTURE_KEY")) else { return };
        let mut v = Vault::open_at(PathBuf::from(file), Some(Path::new(&key))).unwrap();
        let private = ssh_key::PrivateKey::new(KeypairData::Ed25519(Ed25519Keypair::from_seed(&[5u8; 32])), "").unwrap();
        let mut p = ItemCreateParams::new(ItemCategory::SshKey, v.data.vaults[0].id.clone(), "Test SSH key");
        p.fields = vec![ItemField::new("private_key", "private key", ItemFieldType::SshKey, private.to_openssh(ssh_key::LineEnding::LF).unwrap().as_str())];
        v.create(&p).unwrap();
        println!("{}", private.public_key().to_openssh().unwrap());
        // (And with OLO_FIXTURE_UNOFFERED, one the agent can't offer: a key
        // under a passphrase, its item saying so.)
        if std::env::var_os("OLO_FIXTURE_UNOFFERED").is_some() {
            let mut p = ItemCreateParams::new(ItemCategory::SshKey, v.data.vaults[0].id.clone(), "Old deploy key");
            let locked = "-----BEGIN RSA PRIVATE KEY-----\nProc-Type: 4,ENCRYPTED\nDEK-Info: AES-128-CBC,00000000000000000000000000000000\n\nAAAA\n-----END RSA PRIVATE KEY-----\n";
            p.fields = vec![ItemField::new("private_key", "private key", ItemFieldType::SshKey, locked)];
            v.create(&p).unwrap();
            // (And one under a passphrase in OpenSSH's format, whose
            // public key, fingerprint and type show all the same.)
            let mut p = ItemCreateParams::new(ItemCategory::SshKey, v.data.vaults[0].id.clone(), "Locked key");
            p.fields = vec![ItemField::new("private_key", "private key", ItemFieldType::SshKey, crate::agent::LOCKED_KEY)];
            v.create(&p).unwrap();
            // (And an RSA key, whose public key is longer than two lines.)
            let mut p = ItemCreateParams::new(ItemCategory::SshKey, v.data.vaults[0].id.clone(), "Server key");
            p.fields = vec![ItemField::new("private_key", "private key", ItemFieldType::SshKey, crate::agent::RSA_KEY)];
            let server = v.create(&p).unwrap();
            // Files attached, as 1Password has them: the Ed25519 key's two,
            // kept here; one of the RSA key's, not fetched yet.
            let file = |id: &str, name: &str, size: u32| onepassword::ItemFile {
                attributes: onepassword::FileAttributes { name: name.into(), id: id.into(), size },
                section_id: "files".into(),
                field_id: id.into(),
            };
            let text = private.to_openssh(ssh_key::LineEnding::LF).unwrap().to_string();
            let public = private.public_key().to_openssh().unwrap();
            let test = v.data.entries.iter_mut().find(|e| e.item.title == "Test SSH key").unwrap();
            test.item.files = vec![file("fixturekeyfile0000000000a", "id_ed25519", text.len() as u32), file("fixturekeyfile0000000000b", "id_ed25519.pub", public.len() as u32 + 1)];
            v.keep_file("fixturekeyfile0000000000a", text.as_bytes()).unwrap();
            v.keep_file("fixturekeyfile0000000000b", format!("{public}\n").as_bytes()).unwrap();
            let rsa = v.data.entries.iter_mut().find(|e| e.item.id == server.id).unwrap();
            rsa.item.files = vec![file("fixturekeyfile0000000000c", "server-notes.txt", 2048)];
            v.save().unwrap();
        }
    }

    #[test]
    fn sealed_and_reopened() {
        let (mut v, dir) = fresh("seal");
        let item = login(&mut v, "Example");
        drop(v);
        let file = dir.join("passwords.vault");
        let bytes = std::fs::read(&file).unwrap();
        assert!(!bytes.windows(7).any(|w| w == b"hunter2"), "secrets are sealed");
        let key = dir.join("key");
        let v = Vault::open_at(file.clone(), Some(&key)).unwrap();
        assert_eq!(v.get("", &item.id).unwrap().password(), Some("hunter2"));
        drop(v);
        // A different key can't open it, and none is made over it.
        std::fs::write(&key, [7u8; 32]).unwrap();
        assert!(Vault::open_at(file.clone(), Some(&key)).is_err());
        std::fs::remove_file(&key).unwrap();
        assert!(Vault::open_at(file, Some(&key)).is_err(), "no new key for an existing store");
        assert!(!key.exists());
    }

    #[test]
    fn local_items_move_to_1password_and_conflicts_are_kept() {
        let (mut v, _dir) = fresh("sync");
        let mine = login(&mut v, "Mine");
        let snap = v.snapshot("acct", true);
        assert_eq!(snap.entries.len(), 1);
        // 1Password has a vault: the local one's item moves there.
        v.apply(vec![Change::Vaults { account: "acct".into(), vaults: vec![remote_vault("v1")], home: true }]).unwrap();
        assert_eq!(v.get("", &mine.id).unwrap().vault_id, "v1");
        assert!(v.data.entries[0].dirty && v.data.entries[0].remote.is_none());
        // Sent, and 1Password gave it its own id.
        let rev = v.data.entries[0].rev;
        let mut sent = v.get("", &mine.id).unwrap();
        sent.id = "remoteid".into();
        sent.version = 1;
        let renamed = v.apply(vec![Change::Pushed { local_id: mine.id.clone(), rev, item: Box::new(sent.clone()), state: ItemState::Active }]).unwrap();
        assert_eq!(renamed, vec![(mine.id.clone(), "remoteid".to_string())]);
        assert_eq!(v.pending(), 0);
        // Changed here and there: theirs wins in place, ours is a copy.
        let mut here = v.get("", "remoteid").unwrap();
        here.field_mut("password").unwrap().value = "local".into();
        v.put(&here).unwrap();
        let mut there = sent.clone();
        there.version = 2;
        there.field_mut("password").unwrap().value = "remote".into();
        v.apply(vec![Change::Fetched { item: Box::new(there), state: ItemState::Active }]).unwrap();
        assert_eq!(v.get("", "remoteid").unwrap().password(), Some("remote"));
        let copy = v.data.entries.iter().find(|e| e.item.title == "Mine (conflict)").unwrap();
        assert_eq!(copy.item.password(), Some("local"));
        assert!(copy.dirty && copy.remote.is_none());
        // Deleting a synced item leaves a tombstone to send.
        v.delete("v1", "remoteid").unwrap();
        assert_eq!(v.data.tombstones, vec![Tombstone { vault: "v1".into(), id: "remoteid".into() }]);
    }

    #[test]
    fn a_first_upload_racing_a_move_keeps_the_chosen_vault() {
        let (mut v, dir) = fresh("move-race");
        v.apply(vec![Change::Vaults { account: "one".into(), vaults: vec![remote_vault("v1"), remote_vault("v2")], home: true }]).unwrap();
        let local = login(&mut v, "Tickets");
        v.data.shares.everywhere.push(local.id.clone());
        let rev = v.entry(&local.id).unwrap().rev;
        let sent = Item { id: "uploaded".into(), version: 1, ..local.clone() };
        v.move_items(std::slice::from_ref(&local.id), "v2", false).unwrap();
        v.apply(vec![Change::Pushed { local_id: local.id, rev, item: Box::new(sent), state: ItemState::Active }]).unwrap();
        drop(v);
        let v = Vault::open_at(dir.join("passwords.vault"), Some(&dir.join("key"))).unwrap();
        assert!(v.items("v1").is_empty(), "the first upload moved the login back");
        assert_eq!(v.items("v2")[0].title, "Tickets");
        let next = v.snapshot("one", true);
        assert_eq!(next.tombstones, vec![Tombstone { vault: "v1".into(), id: "uploaded".into() }]);
        assert!(next.entries[0].dirty && next.entries[0].remote.is_none());
        assert!(v.data.shares.of(None).contains(&next.entries[0].item.id));
    }

    #[test]
    fn a_first_upload_racing_a_move_cannot_queue_another_logins_removal() {
        let (mut v, dir) = two_accounts("ambiguous-move");
        let local = login(&mut v, "Travel");
        let rev = v.entry(&local.id).unwrap().rev;
        v.move_items(std::slice::from_ref(&local.id), "w1", false).unwrap();
        let sent = Item { id: "taken".into(), version: 1, ..local.clone() };
        assert!(v.apply(vec![Change::Pushed { local_id: local.id, rev, item: Box::new(sent), state: ItemState::Active }]).is_err());
        for v in [&v, &Vault::open_at(dir.join("passwords.vault"), Some(&dir.join("key"))).unwrap()] {
            assert_eq!(v.get("v1", "taken").unwrap().title, "TAKEN");
            assert_eq!(v.items("w1")[0].title, "Travel");
            assert!(v.snapshot("one", true).tombstones.is_empty());
        }
    }

    #[test]
    fn a_push_racing_an_edit_keeps_the_edit() {
        let (mut v, _dir) = fresh("race");
        v.snapshot("acct", true);
        v.apply(vec![Change::Vaults { account: "acct".into(), vaults: vec![remote_vault("v1")], home: true }]).unwrap();
        let mine = login(&mut v, "Mine");
        let rev = v.data.entries[0].rev;
        let mut edited = mine.clone();
        edited.title = "Edited".into();
        v.put(&edited).unwrap();
        let mut sent = mine.clone();
        sent.id = "rid".into();
        sent.version = 1;
        v.apply(vec![Change::Pushed { local_id: mine.id.clone(), rev, item: Box::new(sent), state: ItemState::Active }]).unwrap();
        let e = &v.data.entries[0];
        assert_eq!((e.item.id.as_str(), e.item.title.as_str(), e.dirty), ("rid", "Edited", true));
        assert_eq!(e.remote.as_ref().map(|r| r.version), Some(1));
        assert!(v.snapshot("acct", true).tombstones.is_empty());
    }

    #[test]
    fn gone_there_goes_here_unless_changed() {
        let (mut v, _dir) = fresh("gone");
        v.snapshot("acct", true);
        v.apply(vec![
            Change::Vaults { account: "acct".into(), vaults: vec![remote_vault("v1")], home: true },
            Change::Fetched { item: Box::new(theirs("a", 3)), state: ItemState::Active },
            Change::Fetched { item: Box::new(theirs("b", 3)), state: ItemState::Active },
        ])
        .unwrap();
        let mut b = v.get("", "b").unwrap();
        b.title = "B changed".into();
        v.put(&b).unwrap();
        v.apply(vec![Change::Gone { id: "a".into() }, Change::Gone { id: "b".into() }]).unwrap();
        assert!(v.get("", "a").is_err());
        let kept = v.data.entries.iter().find(|e| e.item.id == "b").unwrap();
        assert!(kept.remote.is_none() && kept.dirty, "kept, to be sent again");
    }

    #[test]
    fn several_accounts_keep_to_their_own_vaults() {
        let (mut v, _dir) = fresh("accounts");
        let mine = login(&mut v, "Mine");
        let vaults = |account: &str, ids: &[&str], home| Change::Vaults { account: account.into(), vaults: ids.iter().map(|id| remote_vault(id)).collect(), home };
        let fetched = |id: &str, vault: &str| {
            let mut item = theirs(id, 1);
            item.vault_id = vault.into();
            Change::Fetched { item: Box::new(item), state: ItemState::Active }
        };
        // Only the first account takes items made here.
        assert!(v.snapshot("two", false).entries.is_empty());
        assert_eq!(v.snapshot("one", true).entries.len(), 1);
        v.apply(vec![vaults("one", &["v1"], true), fetched("a", "v1"), vaults("two", &["w1", "w2"], false), fetched("b", "w1")]).unwrap();
        assert_eq!(v.get("", &mine.id).unwrap().vault_id, "v1");
        assert_eq!(v.data.vaults.iter().map(|v| v.id.as_str()).collect::<Vec<_>>(), ["v1", "w1", "w2"]);
        // Each account's snapshot holds only its vaults' items, so one
        // account never sees another's vaults as gone.
        let one: Vec<String> = v.snapshot("one", true).entries.iter().map(|e| e.item.id.clone()).collect();
        let two: Vec<String> = v.snapshot("two", false).entries.iter().map(|e| e.item.id.clone()).collect();
        assert!(one.contains(&"a".to_string()) && !one.contains(&"b".to_string()));
        assert_eq!(two, ["b"]);
        // A vault gone from one account takes only its items.
        v.apply(vec![vaults("two", &["w2"], false)]).unwrap();
        assert!(v.get("", "b").is_err() && v.get("", "a").is_ok());
        // Removing an account: its items go, an unsent one stays here.
        v.apply(vec![fetched("c", "w2")]).unwrap();
        let mut p = ItemCreateParams::new(onepassword::ItemCategory::Login, "w2", "Unsent");
        p.fields = vec![];
        let unsent = v.create(&p).unwrap();
        v.remove_account("two").unwrap();
        assert!(v.get("", "c").is_err());
        assert_eq!(v.get("", &unsent.id).unwrap().vault_id, local_vault().id);
        assert!(v.get("", "a").is_ok());
        assert!(!v.data.vault_account.values().any(|a| a == "two"));
        // A reset leaves nothing.
        v.reset().unwrap();
        assert!(v.data.entries.is_empty() && v.data.vault_account.is_empty() && v.data.tombstones.is_empty());
    }

    /// A store from when there was one account takes it for its vaults.
    #[test]
    fn one_account_stores_carry_over() {
        let (mut v, dir) = fresh("legacy");
        v.data.vaults.push(remote_vault("v1"));
        v.data.account = Some("old".into());
        v.save().unwrap();
        let file = v.file.clone();
        drop(v);
        let v = Vault::open_at(file, Some(&dir.join("key"))).unwrap();
        assert_eq!(v.data.vault_account.get("v1").map(String::as_str), Some("old"));
        assert!(!v.data.vault_account.contains_key(&local_vault().id));
    }

    /// Edit ▸ Undo's ways back (`undo.rs`): an edit put back as it was, a
    /// deleted item made again with every field as it was.
    #[test]
    fn undo_puts_items_back() {
        let (mut v, _dir) = fresh("undo");
        let item = login(&mut v, "Mail");
        let mut changed = item.clone();
        changed.title = "Mail (work)".into();
        let after = v.put(&changed).unwrap();
        // Undo the edit: as it was.
        let back = v.put(&item).unwrap();
        assert_eq!((back.id.as_str(), back.title.as_str()), (after.id.as_str(), "Mail"));
        // Deleted, then made again from what the delete gave back.
        let was = v.delete("", &item.id).unwrap();
        assert!(v.get("", &item.id).is_err());
        let again = v.create(&crate::undo::params_of(&was)).unwrap();
        assert_eq!((again.title.as_str(), again.vault_id.as_str()), (was.title.as_str(), was.vault_id.as_str()));
        assert_eq!(again.fields, was.fields);
        assert_ne!(again.id, was.id, "a new item");
    }

    /// Unarchive handles both local/pre-sync items (in place) and items already
    /// archived in 1Password (tombstones old remote ID and recreates under a fresh
    /// ID so the next sync creates an active item in 1Password). Moving an archived
    /// item to a vault also restores it.
    #[test]
    fn unarchive_move_and_merge_with_undo() {
        let (mut v, _dir) = fresh("unarchive-move-merge");
        let work = v.create_vault("Work", "").unwrap();

        // Local item archived then unarchived: keeps ID and returns to Active.
        let local = login(&mut v, "Local");
        v.archive("", &local.id).unwrap();
        assert_eq!(v.entry(&local.id).unwrap().state, ItemState::Archived);
        let (old_id, restored) = v.unarchive(&local.id).unwrap();
        assert_eq!(old_id, local.id);
        assert_eq!(restored.id, local.id);
        assert_eq!(v.entry(&local.id).unwrap().state, ItemState::Active);

        // Remote-synced archived item: unarchive detaches remote, pushes tombstone, assigns fresh ID.
        v.apply(vec![Change::Vaults { account: "acct".into(), vaults: vec![remote_vault("v1")], home: true }, Change::Fetched { item: Box::new(theirs("rem1", 2)), state: ItemState::Archived }])
            .unwrap();
        let (old_rem, restored_rem) = v.unarchive("rem1").unwrap();
        assert_eq!(old_rem, "rem1");
        assert_ne!(restored_rem.id, "rem1");
        assert_eq!(v.entry(&restored_rem.id).unwrap().state, ItemState::Active);
        assert!(v.entry(&restored_rem.id).unwrap().remote.is_none());
        assert!(v.data.tombstones.contains(&Tombstone { vault: "v1".into(), id: "rem1".into() }));

        // Multi-item move across vaults + moving an archived item restores it.
        let a = login(&mut v, "Alpha");
        let b = login(&mut v, "Beta");
        v.archive("", &b.id).unwrap();
        let moved = v.move_items(&[a.id.clone(), b.id.clone()], &work.id, true).unwrap();
        assert_eq!(moved.len(), 2);
        for m in &moved {
            assert_eq!(m.item.vault_id, work.id);
            assert_eq!(m.state, ItemState::Active);
        }

        // Undo the move via apply_undo_steps -> Alpha returns active, Beta returns archived!
        let undo_move: Vec<crate::undo::Step> = moved.iter().map(|m| crate::undo::Step::Move { id: m.item.id.clone(), to_vault: m.old_vault.clone(), state: m.old_state }).collect();
        let (redo_move, _) = v.apply_undo_steps(&undo_move).unwrap();
        assert_eq!(v.entry(&a.id).unwrap().item.vault_id, v.data.vaults[0].id);
        assert_eq!(v.entry(&a.id).unwrap().state, ItemState::Active);
        assert_eq!(v.entry(&b.id).unwrap().state, ItemState::Archived);
        // Redo puts both back in Work & Active.
        v.apply_undo_steps(&redo_move).unwrap();
        assert_eq!(v.entry(&a.id).unwrap().item.vault_id, work.id);
        assert_eq!(v.entry(&b.id).unwrap().item.vault_id, work.id);
        assert_eq!(v.entry(&b.id).unwrap().state, ItemState::Active);

        // Merge two items (archiving secondary), then Undo + Redo cleanly.
        let home_vault = v.data.vaults[0].id.clone();
        let mut p1 = ItemCreateParams::new(ItemCategory::Login, home_vault, "GitHub");
        p1.fields = vec![ItemField::new("username", "username", ItemFieldType::Text, "ben"), ItemField::new("password", "password", ItemFieldType::Concealed, "pw-new")];
        let mut p2 = ItemCreateParams::new(ItemCategory::Login, work.id.clone(), "GitHub Legacy");
        p2.fields = vec![ItemField::new("username", "username", ItemFieldType::Text, "ben"), ItemField::new("password", "password", ItemFieldType::Concealed, "pw-old")];
        let i1 = v.create(&p1).unwrap();
        let i2 = v.create(&p2).unwrap();
        let plan = crate::merge::plan_merge(&i1, std::slice::from_ref(&i2), &work.id, "GitHub Merged");
        let outcome = v.merge_items(&plan.merged, &i1.id, std::slice::from_ref(&i2.id), false).unwrap();
        assert_eq!(outcome.primary_after.title, "GitHub Merged");
        assert_eq!(outcome.primary_after.vault_id, work.id);
        assert_eq!(outcome.archived_others, vec![i2.id.clone()]);
        assert_eq!(v.entry(&i2.id).unwrap().state, ItemState::Archived);
        assert!(v.get("", &outcome.primary_after.id).unwrap().fields.iter().any(|f| f.value == "pw-old"));

        // Undo merge -> primary restored & secondary unarchived!
        let undo_merge = vec![
            crate::undo::Step::RestoreItem { current_id: outcome.primary_after.id.clone(), target: Box::new(outcome.primary_before), state: outcome.primary_was_state },
            crate::undo::Step::Unarchive(i2.id.clone()),
        ];
        v.apply_undo_steps(&undo_merge).unwrap();
        assert_eq!(v.get("", &i1.id).unwrap().title, "GitHub");
        assert_eq!(v.entry(&i2.id).unwrap().state, ItemState::Active);
    }
}

#[cfg(test)]
mod migration_tests;
