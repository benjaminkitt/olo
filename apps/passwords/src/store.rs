//! The worker that owns the local store (`vault.rs`): the UI sends jobs
//! and gets replies through the kit proxy, so opening the store (the
//! keyring may ask) and saving it never hold up a frame. Syncing with
//! 1Password runs on threads of its own (`sync.rs`) from a snapshot: a
//! plan comes back here and waits for the person's approval (unless it
//! changes nothing they'd see), then the approved changes are made and
//! recorded. A reconnect starts a new generation; replies from an older
//! one are dropped.

mod session;
pub use session::{Need, Open, OpenSource, Opened, PasswordKey};

use std::{
    cell::RefCell,
    collections::{HashMap, HashSet, VecDeque},
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
        mpsc,
    },
    thread,
};

use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD as B64};
use chrono::{DateTime, Utc};
use olo_keychain::{CliQuery, Incoming, Request, Response};
use olo_kit::Proxy;
use onepassword::{AutofillBehavior, Error, Item, ItemCategory, ItemCreateParams, ItemField, ItemFieldType, ItemOverview, ItemState, VaultOverview, Website};
use zeroize::Zeroizing;

use crate::{
    passkey,
    sync::{self, Plan, Report, Row},
    vault::Vault,
};

/// What a change is for, so its reply says (Edit ▸ Undo): done, undone or
/// redone, its step's name, and for an edit the item as it was.
#[derive(Clone, Debug)]
pub struct Tag {
    pub purpose: olo_kit::undo::Purpose,
    pub name: String,
    pub before: Option<Box<Item>>,
}

pub enum Job {
    /// Open the store (made the first time) and list it.
    Open(Open),
    AnnounceUnlock,
    Cleanup,
    End,
    /// File `file` attached to an item, as kept here, written to `to`
    /// (`name`: the file's, to say so), readable by its owner alone: a
    /// key's file is a secret.
    SaveFile {
        file: String,
        name: String,
        to: std::path::PathBuf,
    },
    /// Lock: the store closes. What Save was pressed on in `draft` is saved
    /// first, and what isn't saved in it is kept for the next open.
    Close {
        forget: bool,
        draft: Option<Box<crate::edit::Editor>>,
    },
    Carry(mpsc::Sender<crate::reload::Held>),
    Resume(crate::reload::Held),
    DraftTaken,
    /// Check for an encrypted draft after any earlier saves and lock.
    CheckDraft(u32),
    Get {
        vault: String,
        item: String,
    },
    /// Fetch several items' full details at once (never dropped by single-selection Get coalescing).
    GetMany(Vec<(String, String)>),
    /// Make an item. An editor supplies its number and the identity
    /// it reserved for this Add.
    Create {
        params: Box<ItemCreateParams>,
        editor: Option<(u64, crate::vault::Creation)>,
        tag: Option<Tag>,
    },
    /// Save `item`, made from `base`: what changed elsewhere since `base`
    /// stays. Where both changed one value, an editor is asked
    /// ([`Reply::Stale`]), and an Undo leaves the newer one
    /// ([`undone`](crate::edit::undone)).
    Put {
        base: Box<Item>,
        item: Box<Item>,
        editor: Option<u64>,
        tag: Option<Tag>,
    },
    ArchiveItems {
        targets: Vec<crate::undo::Target>,
        tag: Option<Tag>,
    },
    UnarchiveItems {
        targets: Vec<crate::undo::Target>,
        tag: Option<Tag>,
    },
    MoveItems {
        targets: Vec<crate::undo::Target>,
        to_vault: String,
        to_title: String,
        unarchive: bool,
        tag: Option<Tag>,
    },
    Delete {
        target: crate::undo::Target,
        tag: Option<Tag>,
    },
    DeleteItems {
        targets: Vec<crate::undo::Target>,
        tag: Option<Tag>,
    },
    MergeItems {
        merged: Box<Item>,
        targets: Vec<crate::undo::Target>,
        delete_others: bool,
        tag: Option<Tag>,
    },
    ApplySteps {
        batch: crate::undo::Batch,
        tag: Option<Tag>,
    },
    /// Only a click on the current Passwords confirmation sends this job.
    ApproveVault {
        incoming: Box<Incoming>,
        remember: bool,
    },
    AppSsh(crate::app_ssh::Work),
    AppLogin(crate::app_login::Work),
    TakeBackLogin([u8; 16]),
    /// Answer another app (Chrome's extension): `candidates` are the logins
    /// saved for its page (for a passkey to sign with: the one chosen);
    /// `vault` is where a new one goes.
    Keychain {
        incoming: Box<Incoming>,
        candidates: Vec<(String, String)>,
        vault: String,
    },
    /// A page's picture that may show a one-time code's set-up QR code
    /// (`Request::OtpScan`): read here, off the app's looper; `candidates`
    /// are the logins kept for the page's site. None shown: answered
    /// `NoCode`; one of them has that very code: `Known`; else
    /// [`Reply::OtpFound`], for the person to be asked.
    OtpRead {
        incoming: Box<Incoming>,
        candidates: Vec<(String, String)>,
    },
    /// The person agreed: the code (`uri`) kept in login `item`, in place
    /// of one it has, or (None) in a new login in `vault`. Answered
    /// `Saved`.
    OtpSave {
        incoming: Box<Incoming>,
        item: Option<(String, String)>,
        vault: String,
        uri: String,
    },
    /// Answer `op` (an allowed session's question).
    Cli {
        incoming: Box<Incoming>,
    },
    /// Work out what syncing with these 1Password accounts (id, name;
    /// the first takes items made here) would change, as one review
    /// (unless a sync is running).
    Sync {
        accounts: Vec<(String, String)>,
        access: sync::Access,
    },
    /// Stop syncing with an account: its items go from here (never
    /// anything in 1Password).
    RemoveAccount {
        account: String,
    },
    /// The plan worked out (sent by its thread).
    Planned(Result<Plan, String>),
    /// Make the changes of the plan the person reviewed.
    Approve {
        plan: u64,
    },
    /// The person said no: drop the plan.
    Decline,
    /// A sync finished (sent by its thread).
    SyncDone(Result<Report, String>),
    /// Erase the store here (never anything in 1Password).
    Reset,
    /// Make a vault here (in 1Password at the next sync).
    CreateVault {
        title: String,
        description: String,
    },
    /// Rename and describe a vault.
    EditVault {
        id: String,
        title: String,
        description: String,
    },
    /// Delete a vault and every item in it.
    DeleteVault {
        id: String,
    },
    /// Allow `program` the item `reference` for good (Approve Always).
    Allow {
        program: String,
        reference: String,
    },
    /// Take back what `program` was allowed of `reference`.
    TakeBack {
        program: String,
        reference: String,
    },
}

/// How syncing with 1Password is going.
#[derive(Clone, Debug, PartialEq)]
pub enum SyncState {
    Running,
    /// Changes waiting for the person's approval.
    Review {
        changes: usize,
        pending: usize,
    },
    /// The person didn't approve the last plan.
    Declined {
        pending: usize,
    },
    Done {
        at: DateTime<Utc>,
        received: usize,
        sent: usize,
        problems: Vec<crate::sync::Problem>,
        pending: usize,
    },
    Failed {
        message: String,
        pending: usize,
    },
}

/// A login a one-time code read from a page could go in.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OtpLogin {
    pub vault: String,
    pub id: String,
    pub title: String,
    pub username: String,
    /// It has a one-time code already (another one).
    pub has: bool,
}

pub enum Reply {
    /// A page shows a one-time code's set-up QR code (`uri`, read from
    /// its picture) that none of the site's `logins` has: to ask about.
    OtpFound {
        incoming: Box<Incoming>,
        uri: String,
        logins: Vec<OtpLogin>,
    },
    Connected,
    Opened(Opened),
    Draft(Box<crate::edit::Editor>),
    Locked(OpenSource, Need),
    Cleanup(bool),
    Failed(String),
    /// The vaults, which account each synced one is in, and the ids
    /// 1Password has given what was made here ([`Vault::renamed`]).
    Vaults {
        vaults: Vec<VaultOverview>,
        accounts: HashMap<String, String>,
        renamed: HashMap<String, String>,
    },
    Items {
        vault: String,
        items: Vec<ItemOverview>,
    },
    /// A refresh finished.
    Loaded,
    /// What searching and filtering need of every item (no secrets).
    Index(HashMap<String, Searchable>),
    Item(Box<Item>),
    /// Created or changed (`created`: it is new), by which editor, and what
    /// for.
    Saved {
        item: Box<Item>,
        created: bool,
        state: ItemState,
        editor: Option<u64>,
        tag: Option<Tag>,
    },
    /// An editor's Save wasn't made: the item is another one `now` (None:
    /// it isn't there any more).
    Stale {
        editor: u64,
        now: Option<Box<Item>>,
    },
    /// An editor's Save failed, and why.
    NotSaved {
        editor: u64,
        message: String,
    },
    /// Made or changed by `op` (`created`: it is new): in the list and
    /// Edit ▸ Undo, but the person's selection and editor left as they
    /// are.
    OpSaved {
        item: Box<Item>,
        created: bool,
        state: ItemState,
        tag: Option<Tag>,
    },
    /// One or more items archived, unarchived, moved, deleted, merged, or batch-undone
    /// (sent after a full `refresh` so vaults, items and index are already up to date).
    BatchDone {
        message: String,
        select: Vec<String>,
        inverse: Option<crate::undo::Change>,
        tag: Option<Tag>,
        reveal_vault: Option<String>,
    },
    Archived {
        item: String,
    },
    /// Deleted: as it was, and what for.
    Deleted {
        item: String,
        was: Option<Box<Item>>,
        tag: Option<Tag>,
    },
    /// An item has a new id (1Password gave it one).
    Renamed {
        old: String,
        new: String,
    },
    Sync(SyncState),
    /// A plan to review (`plan` is its id for [`Job::Approve`]).
    Review {
        plan: u64,
        rows: Vec<Row>,
        problems: Vec<crate::sync::Problem>,
    },
    /// The store was erased.
    Reset,
    /// A vault made (to be chosen), changed, or deleted (with `items`
    /// in it): said, the list sent again before it.
    VaultDone {
        vault: String,
        title: String,
        what: VaultDone,
    },
    /// An operation failed (the store is still good).
    Error(String),
    /// A file was saved where the person chose (`Job::SaveFile`).
    FileSaved {
        name: String,
    },
    /// A fetch failed: the item may be gone.
    Missing {
        item: String,
        error: String,
    },
    /// The programs allowed items for good, as kept now.
    Allowed(Vec<crate::vault::Allowed>),
    AppLogins(Vec<olo_keychain::app_login::Grant>),
    ChooseLogin(Box<crate::app_login::Offer>),
    /// The SSH agent signed using a legacy/weak key (e.g. RSA 2048-bit);
    /// signing succeeded, notify the user non-blockingly.
    WeakSshKeyUsed {
        title: String,
        algorithm: String,
    },
}

/// What was done to a vault.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum VaultDone {
    Made,
    Changed,
    Deleted { items: usize },
}

/// Never send the draft or its title to a locked window.
pub(crate) struct DraftCheck {
    pub serial: u32,
    pub generation: u64,
    pub sealed: bool,
}

pub struct FromStore {
    pub generation: u64,
    pub reply: Reply,
}

pub struct Store {
    tx: mpsc::Sender<(u64, Job)>,
    pub generation: u64,
    current: Arc<AtomicU64>,
    clients: sync::Clients,
}

/// The 1Password app's socket, or a stand-in's (`onepassword-fake`) for tests.
pub fn socket() -> String {
    std::env::var("OLO_1PASSWORD_SOCKET").unwrap_or_else(|_| onepassword::desktop::SOCKET.into())
}

// Only translate our own messages. The CLI receives the English errors.
fn selection_error(e: &Error) -> Option<&'static str> {
    let Error::Core(text) = e else { return None };
    [crate::vault::ITEM_CHANGED, crate::vault::VAULT_GONE, crate::vault::ID_CONFLICT].into_iter().find(|s| *s == text.as_str())
}

/// What to tell the person.
pub fn describe(e: &Error) -> String {
    if let Some(message) = selection_error(e) {
        return olo_kit::words::tr(message).into();
    }
    match e {
        // (Running, its socket isn't there: the setting is off, as on a
        // new computer.)
        Error::DesktopAppUnavailable if onepassword::desktop::app_running() => {
            olo_kit::words::tr("1Password is open but isn’t letting other apps in. In 1Password, turn on Settings ▸ Developer ▸ Integrate with other apps, then try again.").into()
        }
        Error::DesktopAppUnavailable => olo_kit::words::tr("1Password isn’t running. Open it (and turn on Settings ▸ Developer ▸ Integrate with other apps), then try again.").into(),
        Error::ConnectionDropped => olo_kit::words::tr("1Password closed the connection. If it asked whether to allow Passwords, choose Allow, then try again.").into(),
        other => other.to_string(),
    }
}

/// Only after the app accepts an open store. The worker serializes
/// successive unlocks, including one from the screen password.
fn announce_unlock() -> std::io::Result<()> {
    use std::io::Write;
    let path = olo_keychain::unlock_path();
    let generation = olo_keychain::unlock_generation().wrapping_add(1);
    let mut file = tempfile::NamedTempFile::new_in(path.parent().ok_or_else(|| std::io::Error::other("no socket folder"))?)?;
    write!(file, "{generation}")?;
    file.persist(path)?;
    Ok(())
}

impl Store {
    pub fn new(proxy: Proxy) -> Store {
        let (tx, rx) = mpsc::channel::<(u64, Job)>();
        let current = Arc::new(AtomicU64::new(0));
        let live = current.clone();
        let back = tx.clone();
        thread::Builder::new().name("passwords-store".into()).spawn(move || worker(rx, back, proxy, live)).expect("thread");
        Store { tx, generation: 0, current, clients: sync::Clients::default() }
    }

    /// Has what it is asked from now on go to `asked` in place of the worker,
    /// whose own sender this gives: for a test to pass on when it is time.
    #[cfg(test)]
    pub fn hold(&mut self, asked: mpsc::Sender<(u64, Job)>) -> mpsc::Sender<(u64, Job)> {
        std::mem::replace(&mut self.tx, asked)
    }

    pub fn check_draft(&self, serial: u32) -> bool {
        self.tx.send((self.generation, Job::CheckDraft(serial))).is_ok()
    }

    pub fn send(&self, job: Job) {
        let _ = self.tx.send((self.generation, job));
    }

    pub fn sync(&mut self, accounts: Vec<(String, String)>) {
        let access = self.clients.for_sync(&socket(), accounts.iter().map(|(id, _)| id.as_str()));
        self.send(Job::Sync { accounts, access });
    }

    pub fn remove_account(&mut self, account: String) {
        self.clients.remove(&account);
        self.send(Job::RemoveAccount { account });
    }

    /// Publish the change before queuing it. The worker may still have
    /// client requests ahead of Close in its own queue.
    fn transition(&mut self, job: Job) {
        self.generation += 1;
        self.current.store(self.generation, Ordering::Release);
        self.clients.clear();
        self.send(job);
    }

    pub fn connect(&mut self) {
        self.open(Open::Copy);
    }

    pub fn open(&mut self, access: Open) {
        self.transition(Job::Open(access));
    }

    pub fn close(&mut self, forget: bool) {
        self.close_with_draft(forget, None);
    }

    pub fn close_with_draft(&mut self, forget: bool, draft: Option<Box<crate::edit::Editor>>) {
        self.transition(Job::Close { forget, draft });
    }

    /// Enqueue after Close so local saves and the sealed edit come first.
    pub(crate) fn carry(&self) -> mpsc::Receiver<crate::reload::Held> {
        let (tx, rx) = mpsc::channel();
        self.send(Job::Carry(tx));
        rx
    }

    pub(crate) fn resume(&mut self, held: crate::reload::Held) {
        self.generation = self.generation.max(held.generation);
        self.transition(Job::Resume(held));
    }

    pub fn reset(&mut self) {
        self.transition(Job::Reset);
    }
}

impl Drop for Store {
    fn drop(&mut self) {
        // The worker holds a sender for sync replies.
        self.transition(Job::End);
    }
}

/// Why `title` wasn't saved, for its editor or for the status line.
fn not_saved(editor: Option<u64>, title: &str, e: &Error) -> Reply {
    let message = if selection_error(e).is_some() { describe(e) } else { olo_kit::tr!("Couldn’t save “{}”: {}", title, describe(e)) };
    match editor {
        Some(editor) => Reply::NotSaved { editor, message },
        None => Reply::Error(message),
    }
}

/// What became of the last Save an editor asked for: the item as it was saved,
/// or, not saved, as it is.
struct Answered {
    editor: u64,
    saved: bool,
    item: Option<Zeroizing<Item>>,
}

impl Answered {
    fn by(reply: &Reply) -> Option<Answered> {
        let (editor, saved, item) = match reply {
            Reply::Saved { editor: Some(editor), item, .. } => (editor, true, Some(item)),
            Reply::Stale { editor, now } => (editor, false, now.as_ref()),
            Reply::NotSaved { editor, .. } => (editor, false, None),
            _ => return None,
        };
        Some(Answered { editor: *editor, saved, item: item.map(|i| Zeroizing::new(Item::clone(i))) })
    }
}

/// The Save to make next of those pressed in `draft`, which Passwords locked
/// before it was told what became of the one on its way (`answered`). None once
/// each is made or can't be: what the draft still holds then isn't saved.
fn next_save(draft: &mut crate::edit::Editor, answered: Option<Answered>, renamed: &HashMap<String, String>) -> Option<Job> {
    draft.renamed(renamed);
    let sent = draft.saving.as_ref()?.sent.clone();
    let goes_on = match answered.filter(|a| a.editor == draft.number) {
        Some(Answered { saved: true, item: Some(item), .. }) => draft.saved(&item),
        Some(Answered { item: Some(now), .. }) => draft.refused(&now),
        // (Not found where 1Password has given it another id since it was
        // sent: the same again, to that one.)
        _ => draft.item_id().is_some_and(|id| id != sent),
    };
    if !goes_on {
        draft.end_save();
    }
    draft.renamed(renamed);
    draft.save_job(None)
}

/// An item made or changed for another program.
fn saved_for(v: &Vault, item: Item, created: bool) -> Reply {
    Reply::Saved { state: v.state(&item.id), item: Box::new(item), created, editor: None, tag: None }
}

/// What `job` is told while the file can't be read again after a write that
/// failed ([`Vault::recover`]): nothing is read from or added to what wasn't
/// written.
fn refuse(job: Job, e: &Error, pending: usize, reply: &impl Fn(Reply), answer: &impl Fn(Box<Incoming>, Response)) {
    match job {
        Job::AppSsh(work) => work.decline(),
        Job::AppLogin(work) => work.decline(),
        Job::Create { params, editor, .. } => reply(not_saved(editor.map(|(n, _)| n), &params.title, e)),
        Job::Put { item, editor, .. } => reply(not_saved(editor, &item.title, e)),
        Job::Get { item, .. } => reply(Reply::Missing { item, error: describe(e) }),
        Job::GetMany(items) => items.into_iter().for_each(|(_, item)| reply(Reply::Missing { item, error: describe(e) })),
        Job::ApproveVault { incoming, .. } | Job::Cli { incoming } | Job::Keychain { incoming, .. } | Job::OtpRead { incoming, .. } | Job::OtpSave { incoming, .. } => answer(incoming, error(e)),
        Job::Sync { .. } | Job::Approve { .. } | Job::Planned(_) | Job::SyncDone(_) => reply(Reply::Sync(SyncState::Failed { message: describe(e), pending })),
        _ => reply(Reply::Error(describe(e))),
    }
}

fn refresh(v: &Vault, reply: &impl Fn(Reply)) {
    load(v, reply, None);
}

fn load(v: &Vault, reply: &impl Fn(Reply), draft: Option<crate::edit::Editor>) {
    let vaults = v.vaults();
    reply(Reply::Vaults { vaults: vaults.clone(), accounts: v.data.vault_account.clone(), renamed: v.renamed.clone() });
    for vault in vaults {
        reply(Reply::Items { items: v.items(&vault.id), vault: vault.id });
    }
    reply(Reply::Index(index(v)));
    reply(Reply::Allowed(v.data.allowed.clone()));
    reply(Reply::AppLogins(v.app_login_grants()));
    if let Some(editor) = draft {
        reply(Reply::Draft(Box::new(editor)));
    }
    reply(Reply::Loaded);
}

/// What the list searches in an item besides its overview, and what its
/// filters ask of it. Never a secret: concealed fields, card numbers,
/// one-time codes and keys stay out, and of a password only whether it
/// is weak or used by another item too.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Searchable {
    pub username: String,
    /// Its sections' titles, its other fields' labels and values (a
    /// secret's label only) and its notes.
    pub text: String,
    /// Those fields one by one, to say where a search found something.
    pub fields: Vec<FieldText>,
    pub otp: bool,
    pub password: bool,
    pub files: bool,
    /// Its password is another item's too.
    pub reused: bool,
    /// Its password is short (under 12) or of one kind of character.
    pub weak: bool,
    /// Its passkey's public parts.
    pub passkey: Option<PasskeyInfo>,
    /// Its SSH key's fingerprint ("SHA256:…"), for the list's second line
    /// as 1Password has it there: worked out once, as the index is made.
    pub fingerprint: Option<String>,
    /// It has an SSH key that can't be read (under a passphrase in an
    /// older form, or not a key): its list line says so.
    pub key_unread: bool,
    /// Its attached files kept here (the rest come with the next sync).
    pub kept_files: HashSet<String>,
}

/// One of an item's fields as search sees it: its section's title (none
/// for the built-in ones and untitled sections), its label, and its
/// value unless that's secret.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct FieldText {
    pub id: String,
    pub section: String,
    pub label: String,
    pub value: String,
}

/// What may be said of a passkey while Passwords is unlocked (its key
/// stays in the store).
#[derive(Clone, Debug, PartialEq)]
pub struct PasskeyInfo {
    pub rp_id: String,
    pub user_name: String,
    pub credential_id: String,
}

/// Whether `pw` is weak: short, or only one kind of character.
fn weak(pw: &str) -> bool {
    let kinds = [pw.chars().any(|c| c.is_lowercase()), pw.chars().any(|c| c.is_uppercase()), pw.chars().any(|c| c.is_ascii_digit()), pw.chars().any(|c| !c.is_alphanumeric())];
    pw.chars().count() < 12 || kinds.iter().filter(|&&k| k).count() < 2
}

/// Every item's [`Searchable`].
fn index(v: &Vault) -> HashMap<String, Searchable> {
    let active = || v.data.entries.iter().filter(|e| e.state == ItemState::Active);
    // (Which attached files are here: a folder's names, read once.)
    let kept = v.kept_files();
    let mut uses: HashMap<&str, usize> = HashMap::new();
    for e in active() {
        if let Some(pw) = e.item.password() {
            *uses.entry(pw).or_default() += 1;
        }
    }
    let secret = |t: ItemFieldType| matches!(t, ItemFieldType::Concealed | ItemFieldType::Totp | ItemFieldType::CreditCardNumber | ItemFieldType::SshKey);
    v.data
        .entries
        .iter()
        .map(|e| {
            let item = &e.item;
            let mut text = String::new();
            for section in item.sections.iter().filter(|s| !s.title.is_empty() && item.fields.iter().any(|f| f.section_id.as_ref() == Some(&s.id))) {
                text.push_str(&section.title);
                text.push('\n');
            }
            let fields: Vec<FieldText> = item
                .fields
                .iter()
                .filter(|f| f.id != "username")
                .map(|f| FieldText {
                    id: f.id.clone(),
                    section: f.section_id.as_ref().and_then(|id| item.sections.iter().find(|s| &s.id == id)).map(|s| s.title.clone()).unwrap_or_default(),
                    label: f.title.clone(),
                    value: if secret(f.field_type) { String::new() } else { f.value.clone() },
                })
                .collect();
            for f in &fields {
                text.push_str(&f.label);
                text.push('\n');
                text.push_str(&f.value);
                text.push('\n');
            }
            text.push_str(&item.notes);
            let pw = item.password();
            let key = item.fields.iter().find(|f| f.field_type == ItemFieldType::SshKey && !f.value.is_empty());
            let s = Searchable {
                username: item.username().unwrap_or_default().to_owned(),
                text,
                fields,
                otp: item.fields.iter().any(|f| f.field_type == ItemFieldType::Totp && !f.value.is_empty()),
                password: pw.is_some(),
                files: !item.files.is_empty() || item.document.is_some(),
                reused: pw.is_some_and(|p| uses.get(p).copied().unwrap_or(0) > 1),
                weak: pw.is_some_and(weak),
                passkey: passkey::stored(item).map(|p| PasskeyInfo { rp_id: p.rp_id.clone(), user_name: p.user_name.clone(), credential_id: p.credential_id.clone() }),
                fingerprint: key.and_then(|f| crate::agent::derived(&f.value)).map(|d| d.fingerprint),
                key_unread: false,
                kept_files: item.files.iter().map(|f| &f.attributes.id).chain(item.document.as_ref().map(|d| &d.id)).filter(|id| kept.contains(*id)).cloned().collect(),
            };
            let s = Searchable { key_unread: key.is_some() && s.fingerprint.is_none(), ..s };
            (item.id.clone(), s)
        })
        .collect()
}

fn worker(rx: mpsc::Receiver<(u64, Job)>, back: mpsc::Sender<(u64, Job)>, proxy: Proxy, current: Arc<AtomicU64>) {
    let mut vault: Option<Vault> = None;
    let mut renames = crate::undo::Renames::default();
    let mut generation = 0;
    let mut syncing = false;
    let mut applying = false;
    let mut reopen = None;
    let mut session = session::Session::default();
    // A plan waiting for approval, and the last plan's id.
    let mut waiting: Option<Plan> = None;
    let mut plans = 0u64;
    let mut queue: VecDeque<(u64, Job)> = VecDeque::new();
    // What's shared with agent screens, written again after anything that
    // may have changed it (an unchanged copy isn't).
    let mut written: HashMap<std::path::PathBuf, u64> = HashMap::new();
    let mut closed_open = false;
    let mut copies_due = false;
    let answered: RefCell<Option<Answered>> = RefCell::default();
    loop {
        if std::mem::take(&mut copies_due)
            && let Some(v) = vault.as_ref().filter(|v| !v.is_shared() && !v.unwritten())
        {
            v.write_copies(&mut written);
        }
        if queue.is_empty() {
            match rx.recv() {
                Ok(job) => queue.push_back(job),
                Err(_) => return,
            }
        }
        queue.extend(rx.try_iter());
        let Some((gen_of_job, job)) = queue.pop_front() else { continue };
        let sending = applying;
        // An approved send holds the file lock until it writes its
        // receipt. Defer an open, never Close, and discard stale replies.
        if matches!(job, Job::SyncDone(_)) {
            applying = false;
            if let Some(open) = reopen.take() {
                queue.push_front(open);
            }
        }
        if let Job::CheckDraft(serial) = job {
            // Report an intervening lock or unlock too. The app can ask
            // again instead of leaving the session waiting for a reply.
            proxy.send(DraftCheck { serial, generation: gen_of_job, sealed: session.draft.is_some() });
            continue;
        }
        let fresh = || current.load(Ordering::Acquire) == gen_of_job;
        if gen_of_job < generation
            || matches!(&job, Job::AppSsh(work) if !fresh() || vault.is_none() || !work.live())
            || matches!(&job, Job::AppLogin(work) if !fresh() || vault.is_none() || !work.live())
        {
            // The approval's socket worker may still be watching for a disconnect.
            match job {
                Job::AppSsh(work) => work.decline(),
                Job::AppLogin(work) => work.decline(),
                _ => {}
            }
            continue;
        }
        // Finish edits the person saved. A later sync will compare any
        // remote changes with those edits after a Close.
        // A queued request, export or sync plan cannot cross a lock.
        match &job {
            Job::ApproveVault { incoming, .. } | Job::Cli { incoming } | Job::Keychain { incoming, .. } | Job::OtpRead { incoming, .. } | Job::OtpSave { incoming, .. }
                if !fresh() || incoming.gone() =>
            {
                continue;
            }
            Job::Open(_) | Job::Cleanup | Job::SaveFile { .. } | Job::Allow { .. } | Job::Sync { .. } | Job::TakeBackLogin(_) | Job::Approve { .. } if !fresh() => continue,
            _ => {}
        }
        // Only the latest selection's item is worth fetching.
        if matches!(job, Job::Get { .. }) && queue.iter().any(|(_, j)| matches!(j, Job::Get { .. })) {
            continue;
        }
        copies_due = !matches!(
            job,
            Job::Get { .. }
                | Job::GetMany(_)
                | Job::AnnounceUnlock
                | Job::DraftTaken
                | Job::Close { .. }
                | Job::Cli { .. }
                | Job::AppSsh(_)
                | Job::AppLogin(_)
                | Job::TakeBackLogin(_)
                | Job::Sync { .. }
                | Job::Decline
        );
        // What's shared with an agent screen is read only.
        if vault.as_ref().is_some_and(Vault::is_shared)
            && matches!(
                job,
                Job::Create { .. }
                    | Job::Put { .. }
                    | Job::ArchiveItems { .. }
                    | Job::UnarchiveItems { .. }
                    | Job::MoveItems { .. }
                    | Job::Delete { .. }
                    | Job::DeleteItems { .. }
                    | Job::MergeItems { .. }
                    | Job::ApplySteps { .. }
                    | Job::Sync { .. }
                    | Job::RemoveAccount { .. }
                    | Job::Approve { .. }
                    | Job::Reset
                    | Job::CreateVault { .. }
                    | Job::EditVault { .. }
                    | Job::DeleteVault { .. }
                    | Job::Allow { .. }
                    | Job::TakeBack { .. }
                    | Job::TakeBackLogin(_)
            )
        {
            proxy.send(FromStore { generation: gen_of_job, reply: Reply::Error(olo_kit::words::tr("Shared with this screen: change it in your own Passwords.").into()) });
            continue;
        }
        let reply = |reply: Reply| {
            if let Some(answer) = Answered::by(&reply) {
                answered.replace(Some(answer));
            }
            if fresh() {
                proxy.send(FromStore { generation: gen_of_job, reply });
            }
        };
        let answer = |incoming: Box<Incoming>, response| {
            if fresh() && !incoming.gone() {
                if matches!(response, Response::Vault { .. }) && (!incoming.vault_peer() || !fresh()) {
                    return incoming.reply(Response::Declined);
                }
                incoming.reply(response);
            }
        };
        // After a write that failed, what is kept is read again first, for
        // every job that reads or changes what is here.
        let apart = matches!(job, Job::End | Job::Cleanup | Job::Open(_) | Job::DraftTaken | Job::Carry(_) | Job::Resume(_) | Job::Close { .. } | Job::Reset | Job::AnnounceUnlock | Job::Decline);
        if let Some(v) = vault.as_mut().filter(|_| !apart) {
            match v.recover(sending) {
                Ok(false) => {}
                Ok(true) => {
                    copies_due = true;
                    refresh(v, &reply);
                }
                Err(e) => {
                    syncing &= !matches!(job, Job::Planned(_) | Job::SyncDone(_));
                    refuse(job, &e, v.pending(), &reply, &answer);
                    continue;
                }
            }
        }
        match job {
            Job::End => return,
            Job::Cleanup => {
                if let Some(v) = vault.as_mut() {
                    reply(Reply::Cleanup(session.retry(v)));
                }
                continue;
            }
            Job::Open(access) => {
                if applying {
                    reopen = Some((gen_of_job, Job::Open(access)));
                    continue;
                }
                generation = gen_of_job;
                waiting = None;
                syncing = false;
                vault = None;
                renames = crate::undo::Renames::default();
                let opened = if matches!(access, Open::Copy) {
                    // Only shared copies and explicit keyfile fixtures lack a password key.
                    if !crate::on_screen() && std::env::var_os("OLO_PASSWORDS_KEYFILE").is_none() {
                        reply(Reply::Locked(OpenSource::Prompt, Need::Password));
                        continue;
                    }
                    match Vault::open() {
                        Ok(v) => (v, Reply::Connected),
                        Err(e) => {
                            reply(Reply::Failed(e.to_string()));
                            continue;
                        }
                    }
                } else {
                    match session.open(access, generation, &fresh) {
                        Ok((v, opened)) => (v, Reply::Opened(opened)),
                        Err((source, need)) => {
                            reply(Reply::Locked(source, need));
                            continue;
                        }
                    }
                };
                let draft = if matches!(opened.1, Reply::Opened(_)) { session.draft(&opened.0, generation) } else { None };
                if fresh() {
                    reply(opened.1);
                    load(&opened.0, &reply, draft);
                    vault = Some(opened.0);
                }
                continue;
            }
            Job::DraftTaken => {
                // A lock can overtake the reply. Keep the sealed copy
                // until the app accepts it in the same generation.
                session.draft = None;
                continue;
            }
            Job::Carry(sender) => {
                if applying {
                    // The in-flight send owns the file lock until it writes
                    // its receipt. Close has already dropped the working key.
                    reopen = Some((gen_of_job, Job::Carry(sender)));
                } else if fresh() && vault.is_none() {
                    let _ = sender.send(session.carry(generation, closed_open));
                }
                continue;
            }
            Job::Resume(held) => {
                if generation == 0 && vault.is_none() {
                    session.resume(held);
                    generation = gen_of_job;
                }
                continue;
            }
            Job::Close { forget, mut draft } => {
                let answered = answered.take();
                if let (Some(editor), Some(v)) = (&mut draft, &vault) {
                    if let Some(save) = next_save(editor, answered, &v.renamed) {
                        queue.push_front((gen_of_job, Job::Close { forget, draft }));
                        // (Asked for before the lock, so nothing of it is told
                        // to the app after that.)
                        queue.push_front((generation, save));
                        continue;
                    }
                    if editor.changed() {
                        session.draft = crate::vault::draft::Draft::seal(v, gen_of_job, editor);
                    }
                }
                closed_open = vault.is_some() && !forget;
                generation = gen_of_job;
                waiting = None;
                syncing = false;
                reopen = None;
                session.close(forget);
                vault = None;
                renames = crate::undo::Renames::default();
                let marker = olo_keychain::rex::lock_path();
                if let Some(dir) = marker.parent()
                    && let Ok(file) = tempfile::NamedTempFile::new_in(dir)
                {
                    let _ = file.persist(marker);
                }
                continue;
            }
            Job::Reset => {
                generation = gen_of_job;
                if syncing {
                    reply(Reply::Error(olo_kit::words::tr("Wait for the sync to finish, then reset.").into()));
                    continue;
                }
                waiting = None;
                let Some(v) = vault.as_mut() else { continue };
                let done = v.reset();
                if done.is_ok() {
                    vault = None;
                    renames = crate::undo::Renames::default();
                    session = session::Session::default();
                    answered.take();
                }
                match done {
                    Ok(()) => reply(Reply::Reset),
                    Err(e) => reply(Reply::Error(olo_kit::tr!("Couldn’t reset: {}", describe(&e)))),
                }
                continue;
            }
            Job::Planned(result) => {
                syncing = false;
                let fresh = fresh();
                match vault.as_mut() {
                    Some(v) if fresh => match result {
                        Ok(plan) if plan.visible() => {
                            plans += 1;
                            let mut plan = plan;
                            plan.id = plans;
                            reply(Reply::Review { plan: plan.id, rows: plan.rows.clone(), problems: plan.problems.clone() });
                            reply(Reply::Sync(SyncState::Review { changes: plan.rows.len(), pending: v.pending() }));
                            waiting = Some(plan);
                        }
                        // Nothing the person would see: record what was
                        // looked at (and send any unchanged-looking edits).
                        Ok(plan) => {
                            syncing = true;
                            applying = true;
                            apply_plan(plan, v, gen_of_job, &back);
                        }
                        Err(message) => reply(Reply::Sync(SyncState::Failed { message, pending: v.pending() })),
                    },
                    _ => {}
                }
                continue;
            }
            Job::SyncDone(result) => {
                syncing = false;
                let Some(v) = vault.as_mut() else { continue };
                match result {
                    Ok(report) => {
                        let problems = report.problems;
                        match renames.apply(v, report.changes) {
                            Ok(renamed) => {
                                for (old, new) in renamed {
                                    reply(Reply::Renamed { old, new });
                                }
                                refresh(v, &reply);
                                reply(Reply::Sync(SyncState::Done { at: Utc::now(), received: report.received, sent: report.sent, problems, pending: v.pending() }));
                            }
                            Err(e) => reply(Reply::Sync(SyncState::Failed { message: describe(&e), pending: v.pending() })),
                        }
                    }
                    Err(message) => reply(Reply::Sync(SyncState::Failed { message, pending: v.pending() })),
                }
                continue;
            }
            _ => {}
        }
        let Some(v) = vault.as_mut() else { continue };
        match job {
            Job::Open(_) | Job::End | Job::Cleanup | Job::Carry(_) | Job::Resume(_) | Job::DraftTaken | Job::CheckDraft(_) | Job::Close { .. } | Job::SyncDone(_) | Job::Planned(_) | Job::Reset => {
                unreachable!()
            }
            Job::Sync { accounts, access } => {
                if syncing {
                    continue;
                }
                syncing = true;
                waiting = None;
                reply(Reply::Sync(SyncState::Running));
                let several = accounts.len() > 1;
                let snaps: Vec<_> = accounts
                    .iter()
                    .enumerate()
                    .map(|(i, (account, label))| {
                        let mut snap = v.snapshot(account, i == 0);
                        if several {
                            snap.label = label.clone();
                        }
                        snap
                    })
                    .collect();
                let back = back.clone();
                thread::Builder::new()
                    .name("onepassword-plan".into())
                    .spawn(move || {
                        let _ = back.send((gen_of_job, Job::Planned(sync::plan(&snaps, &access))));
                    })
                    .expect("thread");
            }
            Job::RemoveAccount { account } => {
                // A sync in flight would bring it back.
                if syncing {
                    reply(Reply::Error(olo_kit::words::tr("Wait for the sync to finish, then remove the account.").into()));
                    continue;
                }
                if waiting.take().is_some() {
                    reply(Reply::Sync(SyncState::Declined { pending: v.pending() }));
                }
                match v.remove_account(&account) {
                    Ok(()) => refresh(v, &reply),
                    Err(e) => reply(Reply::Error(olo_kit::tr!("Couldn’t remove the account: {}", describe(&e)))),
                }
            }
            Job::Approve { plan } => {
                // Only the plan that was shown.
                if syncing || waiting.as_ref().is_none_or(|p| p.id != plan) {
                    continue;
                }
                let Some(plan) = waiting.take() else { continue };
                syncing = true;
                reply(Reply::Sync(SyncState::Running));
                applying = true;
                apply_plan(plan, v, gen_of_job, &back);
            }
            Job::Decline => {
                if waiting.take().is_some() {
                    reply(Reply::Sync(SyncState::Declined { pending: v.pending() }));
                }
            }

            Job::SaveFile { file, name, to } => match v.file(&file) {
                Some(content) => {
                    let written = (|| {
                        use std::{io::Write as _, os::unix::fs::OpenOptionsExt as _};
                        let mut f = std::fs::OpenOptions::new().write(true).create(true).truncate(true).mode(0o600).open(&to)?;
                        f.write_all(&content)?;
                        f.sync_all()
                    })();
                    match written {
                        Ok(()) => reply(Reply::FileSaved { name }),
                        Err(e) => reply(Reply::Error(olo_kit::tr!("Couldn’t save “{}”: {}", name, e).into())),
                    }
                }
                None => reply(Reply::Error(olo_kit::tr!("“{}” isn’t here yet: it comes from 1Password with the next sync.", name).into())),
            },
            Job::Get { vault, item } => match v.get(&vault, &item) {
                Ok(i) => reply(Reply::Item(Box::new(i))),
                Err(e) => reply(Reply::Missing { item, error: describe(&e) }),
            },
            Job::GetMany(items) => {
                for (vault, item) in items {
                    match v.get(&vault, &item) {
                        Ok(i) => reply(Reply::Item(Box::new(i))),
                        Err(e) => reply(Reply::Missing { item, error: describe(&e) }),
                    }
                }
            }
            Job::Create { mut params, editor, tag } => {
                params.vault_id = renames.vault(&params.vault_id).to_owned();
                let result = v.add(&params, editor.as_ref().map(|(_, c)| c));
                let editor = editor.map(|(n, _)| n);
                match result {
                    Ok(i) => {
                        reply(Reply::Saved { item: Box::new(i), created: true, state: ItemState::Active, editor, tag });
                        reply(Reply::Index(index(v)));
                    }
                    Err(e) => reply(not_saved(editor, &params.title, &e)),
                }
            }
            Job::Put { mut base, mut item, editor, tag } => {
                let now = match (renames.item(v, &crate::undo::Target::from(base.as_ref())), editor) {
                    (Ok(now), _) => now.clone(),
                    (Err(_), Some(editor)) => {
                        reply(Reply::Stale { editor, now: None });
                        continue;
                    }
                    (Err(e), None) => {
                        reply(not_saved(None, &item.title, &e));
                        continue;
                    }
                };
                base.id.clone_from(&now.id);
                base.vault_id.clone_from(&now.vault_id);
                item.id.clone_from(&now.id);
                item.vault_id = renames.vault(&item.vault_id).to_owned();
                let item = match editor {
                    Some(editor) => match crate::edit::merged(&base, &item, &now) {
                        Some(item) => item,
                        None => {
                            reply(Reply::Stale { editor, now: Some(Box::new(now)) });
                            continue;
                        }
                    },
                    None => crate::edit::undone(&base, &item, &now),
                };
                match v.put(&item) {
                    Ok(i) => {
                        if i.id != item.id {
                            reply(Reply::Renamed { old: item.id.clone(), new: i.id.clone() });
                        }
                        let state = v.state(&i.id);
                        // (To go back to: the item this one took the place of.)
                        let tag = tag.map(|t| Tag { before: Some(Box::new(now)), ..t });
                        reply(Reply::Saved { item: Box::new(i), created: false, state, editor, tag });
                        reply(Reply::Index(index(v)));
                    }
                    Err(e) => reply(not_saved(editor, &item.title, &e)),
                }
            }
            Job::ArchiveItems { targets, tag } => {
                let titles: HashMap<String, String> = v.data.entries.iter().map(|e| (e.item.id.clone(), e.item.title.clone())).collect();
                match renames.ids(v, &targets).and_then(|ids| v.archive_items(&ids)) {
                    Ok(done) => {
                        let message = match done.as_slice() {
                            [] => String::new(),
                            [one] => olo_kit::tr!("Moved “{}” to the Archive.", titles.get(one).map(String::as_str).unwrap_or("item")),
                            many => olo_kit::words::count(many.len() as u64, "Moved 1 item to the Archive.", "Moved {n} items to the Archive."),
                        };
                        let inverse = (!done.is_empty()).then(|| crate::undo::Change::batch(v, done.iter().cloned().map(crate::undo::Step::Unarchive).collect()));
                        refresh(v, &reply);
                        reply(Reply::BatchDone { message, select: Vec::new(), inverse, tag, reveal_vault: None });
                    }
                    Err(e) => reply(Reply::Error(describe(&e))),
                }
            }
            Job::UnarchiveItems { targets, tag } => match renames.ids(v, &targets).and_then(|ids| v.unarchive_items(&ids)) {
                Ok(restored) => {
                    for (old, item) in &restored {
                        if old != &item.id {
                            reply(Reply::Renamed { old: old.clone(), new: item.id.clone() });
                        }
                    }
                    let message = match restored.as_slice() {
                        [] => String::new(),
                        [(_, one)] => olo_kit::tr!("Restored “{}” from the Archive.", one.title),
                        many => olo_kit::words::count(many.len() as u64, "Restored 1 item from the Archive.", "Restored {n} items from the Archive."),
                    };
                    let select = restored.iter().map(|(_, i)| i.id.clone()).collect();
                    let inverse = (!restored.is_empty()).then(|| crate::undo::Change::batch(v, restored.iter().map(|(_, i)| crate::undo::Step::Archive(i.id.clone())).collect()));
                    refresh(v, &reply);
                    reply(Reply::BatchDone { message, select, inverse, tag, reveal_vault: None });
                }
                Err(e) => reply(Reply::Error(describe(&e))),
            },
            Job::MoveItems { targets, to_vault, to_title, unarchive, tag } => match renames.ids(v, &targets).and_then(|ids| v.move_items(&ids, renames.vault(&to_vault), unarchive)) {
                Ok(moved) => {
                    for m in &moved {
                        if m.old_id != m.item.id {
                            reply(Reply::Renamed { old: m.old_id.clone(), new: m.item.id.clone() });
                        }
                    }
                    let message = match moved.as_slice() {
                        [] => olo_kit::tr!("Already in {}.", to_title),
                        [one] => olo_kit::tr!("Moved “{}” to {}.", one.item.title, to_title),
                        many => {
                            let notice = olo_kit::words::count(many.len() as u64, "Moved 1 item to {}.", "Moved {n} items to {}.");
                            olo_kit::words::fill(&notice, &[&to_title])
                        }
                    };
                    let select = moved.iter().map(|m| m.item.id.clone()).collect();
                    let inverse = (!moved.is_empty())
                        .then(|| crate::undo::Change::batch(v, moved.iter().map(|m| crate::undo::Step::Move { id: m.item.id.clone(), to_vault: m.old_vault.clone(), state: m.old_state }).collect()));
                    refresh(v, &reply);
                    reply(Reply::BatchDone { message, select, inverse, tag, reveal_vault: None });
                }
                Err(e) => reply(Reply::Error(describe(&e))),
            },
            Job::Delete { target, tag } => match renames.item(v, &target).map(|i| (i.vault_id.clone(), i.id.clone())).and_then(|(vault, id)| v.delete(&vault, &id)) {
                Ok(was) => {
                    reply(Reply::Deleted { item: was.id.clone(), was: Some(Box::new(was)), tag });
                    reply(Reply::Index(index(v)));
                }
                Err(e) => reply(Reply::Error(describe(&e))),
            },
            Job::DeleteItems { targets, tag } => {
                let ids = renames.ids(v, &targets);
                match ids.and_then(|ids| v.delete_items(&ids)) {
                    Ok(removed) => {
                        let message = match removed.as_slice() {
                            [] => String::new(),
                            [(one, _)] => olo_kit::tr!("Deleted “{}”.", one.title),
                            many => olo_kit::words::count(many.len() as u64, "Deleted 1 item.", "Deleted {n} items."),
                        };
                        let can_undo = !removed.is_empty() && removed.iter().all(|(i, _)| crate::undo::can_come_back(i));
                        let inverse = can_undo.then(|| crate::undo::Change::batch(v, removed.iter().map(|(i, st)| crate::undo::Step::Recreate { item: Box::new(i.clone()), state: *st }).collect()));
                        refresh(v, &reply);
                        reply(Reply::BatchDone { message, select: Vec::new(), inverse, tag, reveal_vault: None });
                    }
                    Err(e) => reply(Reply::Error(describe(&e))),
                }
            }
            Job::MergeItems { mut merged, targets, delete_others, tag } => match renames.ids(v, &targets).and_then(|ids| {
                let (primary, others) = ids.split_first().ok_or_else(|| Error::Core(crate::vault::ITEM_CHANGED.into()))?;
                merged.vault_id = renames.vault(&merged.vault_id).to_owned();
                v.merge_items(&merged, primary, others, delete_others)
            }) {
                Ok(outcome) => {
                    if outcome.primary_old_id != outcome.primary_after.id {
                        reply(Reply::Renamed { old: outcome.primary_old_id.clone(), new: outcome.primary_after.id.clone() });
                    }
                    let total = 1 + outcome.archived_others.len() + outcome.deleted_others.len();
                    let notice = olo_kit::words::count(total as u64, "Merged 1 item into “{}”.", "Merged {n} items into “{}”.");
                    let message = olo_kit::words::fill(&notice, &[&outcome.primary_after.title]);
                    let can_undo = outcome.deleted_others.iter().all(|(i, _)| crate::undo::can_come_back(i));
                    let inverse = can_undo.then(|| {
                        let mut steps =
                            vec![crate::undo::Step::RestoreItem { current_id: outcome.primary_after.id.clone(), target: Box::new(outcome.primary_before), state: outcome.primary_was_state }];
                        for oid in &outcome.archived_others {
                            steps.push(crate::undo::Step::Unarchive(oid.clone()));
                        }
                        for (item, st) in &outcome.deleted_others {
                            steps.push(crate::undo::Step::Recreate { item: Box::new(item.clone()), state: *st });
                        }
                        crate::undo::Change::batch(v, steps)
                    });
                    let target_vault = outcome.primary_after.vault_id.clone();
                    let primary_new = outcome.primary_after.id.clone();
                    refresh(v, &reply);
                    reply(Reply::BatchDone { message, select: vec![primary_new], inverse, tag, reveal_vault: Some(target_vault) });
                }
                Err(e) => reply(Reply::Error(describe(&e))),
            },
            Job::ApplySteps { batch, tag } => match batch.checked(v, &renames).and_then(|steps| v.apply_undo_steps(&steps)) {
                Ok((inverse_steps, select)) => {
                    let message = match &tag {
                        Some(t) if t.purpose == olo_kit::undo::Purpose::Undo => olo_kit::tr!("Undid {}.", t.name),
                        Some(t) => olo_kit::tr!("Redid {}.", t.name),
                        None => String::new(),
                    };
                    let inverse = (!inverse_steps.is_empty()).then_some(crate::undo::Change::batch(v, inverse_steps));
                    refresh(v, &reply);
                    reply(Reply::BatchDone { message, select, inverse, tag, reveal_vault: None });
                }
                Err(e) => reply(Reply::Error(describe(&e))),
            },
            Job::CreateVault { title, description } => match v.create_vault(&title, &description) {
                Ok(made) => {
                    refresh(v, &reply);
                    reply(Reply::VaultDone { vault: made.id, title: made.title, what: VaultDone::Made });
                }
                Err(e) => reply(Reply::Error(describe(&e))),
            },
            Job::EditVault { id, title, description } => match v.edit_vault(&id, &title, &description) {
                Ok(changed) => {
                    refresh(v, &reply);
                    reply(Reply::VaultDone { vault: id, title: changed.title, what: VaultDone::Changed });
                }
                Err(e) => reply(Reply::Error(describe(&e))),
            },
            Job::DeleteVault { id } => {
                let title = v.data.vaults.iter().find(|x| x.id == id).map(|x| x.title.clone()).unwrap_or_default();
                match v.delete_vault(&id) {
                    Ok(items) => {
                        refresh(v, &reply);
                        reply(Reply::VaultDone { vault: id, title, what: VaultDone::Deleted { items } });
                    }
                    Err(e) => reply(Reply::Error(describe(&e))),
                }
            }
            Job::Allow { program, reference } => {
                v.data.allowed.retain(|a| (&a.program, &a.reference) != (&program, &reference));
                v.data.allowed.push(crate::vault::Allowed { program, reference, since: Utc::now() });
                match v.save() {
                    Ok(()) => reply(Reply::Allowed(v.data.allowed.clone())),
                    Err(e) => reply(Reply::Error(olo_kit::tr!("Couldn’t keep the approval: {}", describe(&e)))),
                }
            }
            Job::TakeBack { program, reference } => {
                v.data.allowed.retain(|a| (&a.program, &a.reference) != (&program, &reference));
                match v.save() {
                    Ok(()) => reply(Reply::Allowed(v.data.allowed.clone())),
                    Err(e) => reply(Reply::Error(olo_kit::tr!("Couldn’t take the approval back: {}", describe(&e)))),
                }
            }
            Job::AnnounceUnlock => {
                if fresh()
                    && let Err(e) = announce_unlock()
                {
                    tracing::warn!("could not tell widgets that Passwords unlocked: {e}");
                }
            }
            Job::AppSsh(work) => work.run(v, fresh, &reply),
            Job::AppLogin(work) => work.run(v, fresh, &reply),
            Job::TakeBackLogin(id) => match v.take_back_app_login(None, id) {
                Ok(_) => reply(Reply::AppLogins(v.app_login_grants())),
                Err(e) => reply(Reply::Error(olo_kit::tr!("Couldn’t take the approval back: {}", describe(&e)))),
            },
            Job::ApproveVault { incoming, remember } => {
                let response = match &incoming.request {
                    Request::Vault { query } if incoming.vault_peer() => v.rex_reply(query, Some(remember)),
                    _ => Response::Declined,
                };
                answer(incoming, response);
            }
            Job::Keychain { incoming, candidates, vault } => {
                if matches!(incoming.request, Request::Vault { .. }) && !incoming.vault_peer() {
                    answer(incoming, Response::Declined);
                    continue;
                }
                let response = keychain(v, &incoming.request, &candidates, &vault, &reply);
                // A login or passkey saved: searched and offered from now.
                if matches!(response, Response::Saved { .. } | Response::PasskeyCreated { .. }) {
                    reply(Reply::Index(index(v)));
                }
                answer(incoming, response);
            }
            Job::OtpRead { incoming, candidates } => match otp_read(v, &incoming.request, &candidates) {
                Ok((uri, logins)) => reply(Reply::OtpFound { incoming, uri, logins }),
                Err(response) => answer(incoming, response),
            },
            Job::OtpSave { incoming, item, vault, uri } => {
                let response = otp_save(v, &incoming.request, item.as_ref(), &vault, &uri, &reply);
                if matches!(response, Response::Saved { .. }) {
                    reply(Reply::Index(index(v)));
                }
                answer(incoming, response);
            }
            Job::Cli { incoming } => {
                let response = match &incoming.request {
                    Request::Cli { query: query @ (CliQuery::Create { .. } | CliQuery::Edit { .. } | CliQuery::Delete { .. } | CliQuery::Move { .. } | CliQuery::Unarchive { .. }) } => {
                        op_change(v, query, &reply)
                    }
                    Request::Cli { query: CliQuery::DocumentGet { vault, item, include_archive } } => match crate::cli_write::document(v, vault.as_deref(), item, *include_archive) {
                        Ok(json) => Response::Cli { json },
                        Err(message) => Response::Error { message },
                    },
                    Request::Cli { query: CliQuery::FileGet { reference } } => match crate::cli_write::attachment(v, reference) {
                        Ok(json) => Response::Cli { json },
                        Err(message) => Response::Error { message },
                    },
                    Request::Cli { query } => crate::cli::answer(&v.data, query),
                    _ => Response::Error { message: "unexpected".into() },
                };
                answer(incoming, response);
            }
        }
        // A single edit needn't reload the whole list of items.
        if v.app_logins_changed() {
            reply(Reply::AppLogins(v.app_login_grants()));
        }
    }
}

/// A change `op` asked for (approved), made as the window's would be:
/// the window told (Edit ▸ Undo names it as `op`'s), the index anew, and
/// `op` answered with the item.
fn op_change(v: &mut Vault, query: &CliQuery, reply: &impl Fn(Reply)) -> Response {
    use crate::cli_write::Done;
    let tag = |name: String, before: Option<Box<Item>>| Some(Tag { purpose: olo_kit::undo::Purpose::Do, name, before });
    let (json, done) = match crate::cli_write::write(v, query) {
        Ok(x) => x,
        Err(message) => return Response::Error { message },
    };
    match done {
        Done::Nothing => return Response::Cli { json },
        Done::Made(item) => {
            let name = olo_kit::tr!("op’s New “{}”", item.title);
            reply(Reply::OpSaved { item, created: true, state: ItemState::Active, tag: tag(name, None) });
        }
        Done::Changed { item, was, state } => {
            if item.id != was.id {
                reply(Reply::Renamed { old: was.id.clone(), new: item.id.clone() });
            }
            let name = olo_kit::tr!("op’s Changes to “{}”", was.title);
            reply(Reply::OpSaved { item, created: false, state, tag: tag(name, Some(was)) });
        }
        Done::Deleted { was } => {
            let name = olo_kit::tr!("op’s Deletion of “{}”", was.title);
            reply(Reply::Deleted { item: was.id.clone(), was: Some(was), tag: tag(name, None) });
        }
        Done::Archived { item } => reply(Reply::Archived { item }),
        Done::Unarchived { item, old_id } => {
            if item.id != old_id {
                reply(Reply::Renamed { old: old_id, new: item.id.clone() });
            }
            let name = olo_kit::tr!("op’s Restore of “{}”", item.title);
            let inverse = Some(crate::undo::Change::batch(v, vec![crate::undo::Step::Archive(item.id.clone())]));
            let message = olo_kit::tr!("op restored “{}” from the Archive.", item.title);
            refresh(v, reply);
            reply(Reply::BatchDone { message, select: Vec::new(), inverse, tag: tag(name, None), reveal_vault: None });
            return Response::Cli { json };
        }
    }
    reply(Reply::Index(index(v)));
    Response::Cli { json }
}

/// Make an approved plan's changes on a thread of its own.
fn apply_plan(plan: Plan, vault: &mut Vault, generation: u64, back: &mpsc::Sender<(u64, Job)>) {
    let send = match plan.prepare(vault) {
        Ok(send) => send,
        Err(e) => {
            let _ = back.send((generation, Job::SyncDone(Err(describe(&e)))));
            return;
        }
    };
    let back = back.clone();
    thread::Builder::new()
        .name("onepassword-sync".into())
        .spawn(move || {
            let _ = back.send((generation, Job::SyncDone(send.send(&socket()))));
        })
        .expect("thread");
}

fn error(e: &Error) -> Response {
    Response::Error { message: selection_error(e).map(str::to_owned).unwrap_or_else(|| describe(e)) }
}

/// A credit card's fields, as a card form takes them.
#[derive(Default)]
struct CardFields {
    /// Digits only.
    number: String,
    cardholder: String,
    brand: String,
    /// "08" and "2029".
    month: String,
    year: String,
    code: String,
}

/// A card's fields: 1Password's built-in ones by their ids (`ccnum`,
/// `cardholder`, `type`, `expiry`, `cvv`), else by their types and labels
/// (an older card's, or one made by hand).
fn card_fields(item: &Item) -> CardFields {
    let by = |id: &str, kind: Option<ItemFieldType>, words: &[&str]| {
        item.field(id)
            .or_else(|| kind.and_then(|k| item.fields.iter().find(|f| f.field_type == k)))
            .or_else(|| item.fields.iter().find(|f| words.iter().any(|w| f.title.to_lowercase().contains(w))))
            .map(|f| f.value.trim().to_owned())
            .filter(|v| !v.is_empty())
    };
    let number: String = by("ccnum", Some(ItemFieldType::CreditCardNumber), &["card number"]).unwrap_or_default().chars().filter(char::is_ascii_digit).collect();
    let (month, year) = by("expiry", Some(ItemFieldType::MonthYear), &["expir", "valid thru", "valid until"])
        .and_then(|v| onepassword::fields::month_year(&v))
        .and_then(|my| my.split_once('/').map(|(m, y)| (m.to_owned(), y.to_owned())))
        .unwrap_or_default();
    CardFields {
        number,
        cardholder: by("cardholder", None, &["cardholder", "name on card", "card holder"]).unwrap_or_default(),
        brand: by("type", Some(ItemFieldType::CreditCardType), &["brand", "card type"]).unwrap_or_default(),
        month,
        year,
        code: by("cvv", None, &["verification", "cvv", "cvc", "security code"]).unwrap_or_default(),
    }
}

/// The username and password of a login, by the built-in fields or else
/// the first text and concealed ones (not a passkey's key, which
/// 1Password keeps in a section of that name).
fn login_fields(item: &Item) -> (Option<&ItemField>, Option<&ItemField>) {
    let user = item.field("username").or_else(|| item.fields.iter().find(|f| matches!(f.field_type, ItemFieldType::Text | ItemFieldType::Email) && f.section_id.is_none()));
    let password = item.field("password").or_else(|| item.fields.iter().find(|f| f.field_type == ItemFieldType::Concealed && f.section_id.as_deref() != Some(passkey::SECTION)));
    (user, password)
}

/// The one-time code's set-up URI a page's picture shows, and the
/// site's logins it could go in; or the answer when there's nothing to
/// ask: no code shown, or a login has that very one already.
fn otp_read(c: &mut Vault, request: &Request, candidates: &[(String, String)]) -> Result<(String, Vec<OtpLogin>), Response> {
    let Request::OtpScan { image, .. } = request else { return Err(Response::Error { message: "unexpected".into() }) };
    let file = base64::engine::general_purpose::STANDARD.decode(image.trim()).map_err(|_| Response::Error { message: "The page’s picture was malformed.".into() })?;
    let uri = crate::qr::otpauth_in(&file).ok_or(Response::NoCode)?;
    let new = onepassword::totp::Totp::parse(&uri).map_err(|_| Response::NoCode)?;
    let mut logins = Vec::new();
    for (vault, id) in candidates {
        let Ok(item) = c.get(vault, id) else { continue };
        if item.category != ItemCategory::Login {
            continue;
        }
        let codes: Vec<onepassword::totp::Totp> =
            item.fields.iter().filter(|f| f.field_type == ItemFieldType::Totp && !f.value.is_empty()).filter_map(|f| onepassword::totp::Totp::parse(&f.value).ok()).collect();
        if codes.iter().any(|t| t.secret == new.secret) {
            return Err(Response::Known);
        }
        let has = item.fields.iter().any(|f| f.field_type == ItemFieldType::Totp && !f.value.is_empty());
        logins.push(OtpLogin { vault: vault.clone(), id: id.clone(), title: item.title.clone(), username: login_fields(&item).0.map(|f| f.value.clone()).unwrap_or_default(), has });
    }
    Ok((uri, logins))
}

/// A one-time code's set-up URI kept: in login `item` (its one-time code
/// field's value, the first if it has several; a new field if none), or
/// in a new login for the page's site.
fn otp_save(c: &mut Vault, request: &Request, item: Option<&(String, String)>, vault: &str, uri: &str, reply: &impl Fn(Reply)) -> Response {
    let Request::OtpScan { url, title, .. } = request else { return Response::Error { message: "unexpected".into() } };
    let Ok(code) = onepassword::totp::Totp::parse(uri) else { return Response::NoCode };
    let field = || ItemField::new("otp", "one-time password", ItemFieldType::Totp, uri);
    let saved = match item {
        Some((vault, id)) => {
            let mut item = match c.get(vault, id) {
                Ok(i) => i,
                Err(e) => return error(&e),
            };
            match item.fields.iter_mut().find(|f| f.field_type == ItemFieldType::Totp) {
                Some(f) => f.value = uri.to_owned(),
                None => item.fields.push(field()),
            }
            c.put(&item).map(|i| (i, false))
        }
        None => {
            let named = code.issuer.clone().filter(|i| !i.trim().is_empty()).or_else(|| Some(title.trim().to_owned()).filter(|t| !t.is_empty()));
            let host = url::Url::parse(url).ok().and_then(|u| u.host_str().map(str::to_owned)).unwrap_or_else(|| url.clone());
            let mut params = ItemCreateParams::new(ItemCategory::Login, vault, named.unwrap_or(host));
            params.fields = vec![ItemField::new("username", "username", ItemFieldType::Text, code.account.clone().unwrap_or_default()), field()];
            let site = url::Url::parse(url).map(|u| u.origin().ascii_serialization()).unwrap_or_else(|_| url.clone());
            params.websites = vec![Website { url: site, label: "website".into(), autofill_behavior: AutofillBehavior::AnywhereOnWebsite }];
            c.create(&params).map(|i| (i, true))
        }
    };
    match saved {
        Ok((item, created)) => {
            let title = item.title.clone();
            reply(saved_for(c, item, created));
            Response::Saved { title, updated: !created }
        }
        Err(e) => error(&e),
    }
}

fn keychain(c: &mut Vault, request: &Request, candidates: &[(String, String)], vault: &str, reply: &impl Fn(Reply)) -> Response {
    let b64 = base64::engine::general_purpose::STANDARD;
    match request {
        // An Olo program's own secret (DiskBackup's key): a Password item.
        Request::KeepSecret { title, secret, note } => {
            let kept = candidates.iter().filter_map(|(v, id)| c.get(v, id).ok()).any(|item| login_fields(&item).1.is_some_and(|f| f.value == *secret));
            if kept {
                return Response::Saved { title: title.clone(), updated: false };
            }
            let mut params = ItemCreateParams::new(ItemCategory::Password, vault, title.clone());
            params.fields = vec![ItemField::new("password", "password", ItemFieldType::Concealed, secret)];
            params.notes = Some(note.clone());
            match c.create(&params) {
                Ok(item) => {
                    reply(saved_for(c, item, true));
                    Response::Saved { title: title.clone(), updated: false }
                }
                Err(e) => error(&e),
            }
        }
        Request::Secrets { .. } | Request::BackgroundSecrets { .. } => {
            let values = candidates.iter().filter_map(|(v, id)| c.get(v, id).ok()).filter_map(|item| login_fields(&item).1.map(|f| f.value.clone())).collect();
            Response::Secrets { values }
        }
        // A secret by its reference, for a program allowed it (main.rs).
        Request::Reference { reference, .. } | Request::BackgroundReference { reference } => match crate::cli::resolve(&c.data, reference) {
            Ok(value) => Response::Secrets { values: vec![value] },
            Err(message) => Response::Error { message },
        },
        // The SSH agent's (`agent`): the keys never leave this thread.
        // (For a host's terminals too, carried here by Rex: who may
        // ask is main.rs's to decide; what is answered is the same.)
        Request::SshKeys | Request::SshKeysFor { .. } => Response::SshKeys { keys: crate::agent::keys(&c.data) },
        Request::SshSign { key, data, flags } | Request::SshSignFor { key, data, flags, .. } => {
            let (Ok(key), Ok(data)) = (b64.decode(key), b64.decode(data)) else {
                return Response::Error { message: "not base64".into() };
            };
            match crate::agent::sign(&c.data, &key, &data, *flags) {
                Ok(signed) => {
                    tracing::info!(key = signed.title, weak = ?signed.weak_algorithm, "signed for the SSH agent");
                    if let Some(algorithm) = signed.weak_algorithm {
                        reply(Reply::WeakSshKeyUsed { title: signed.title, algorithm });
                    }
                    Response::SshSignature { signature: b64.encode(signed.signature) }
                }
                Err(message) => Response::Error { message },
            }
        }
        Request::Fill { url, vault, id } => {
            let item = match c.get(vault, id) {
                Ok(i) => i,
                Err(e) => return error(&e),
            };
            // Only into a page the login is for, whatever the caller says.
            if !item.websites.iter().any(|w| fits(w, url)) {
                return Response::Error { message: format!("“{}” isn’t saved for this site.", item.title) };
            }
            let (user, password) = login_fields(&item);
            let otp = item.fields.iter().find(|f| f.field_type == ItemFieldType::Totp).and_then(|f| crate::otp_code(&f.value));
            Response::Credentials { username: user.map(|f| f.value.clone()).unwrap_or_default(), password: password.map(|f| f.value.clone()).unwrap_or_default(), otp }
        }
        // Its one-time code alone, as it is now: for a field waiting
        // for one on a page the login is for.
        Request::Code { url, vault, id } => {
            let item = match c.get(vault, id) {
                Ok(i) => i,
                Err(e) => return error(&e),
            };
            if !item.websites.iter().any(|w| fits(w, url)) {
                return Response::Error { message: format!("“{}” isn’t saved for this site.", item.title) };
            }
            match item.fields.iter().find(|f| f.field_type == ItemFieldType::Totp).and_then(|f| onepassword::totp::Totp::parse(&f.value).ok()) {
                Some(totp) => {
                    let (code, seconds) = totp.now();
                    Response::Code { code, seconds }
                }
                None => Response::Error { message: format!("“{}” has no one-time code.", item.title) },
            }
        }
        Request::Cards { .. } => {
            let mut cards: Vec<olo_keychain::Card> = candidates
                .iter()
                .filter_map(|(vault, id)| c.get(vault, id).ok())
                .map(|item| {
                    let f = card_fields(&item);
                    olo_keychain::Card {
                        vault: item.vault_id.clone(),
                        id: item.id.clone(),
                        title: item.title.clone(),
                        cardholder: f.cardholder,
                        brand: f.brand,
                        last4: f.number[f.number.len().saturating_sub(4)..].to_owned(),
                        expiry: if f.month.is_empty() { String::new() } else { format!("{}/{}", f.month, f.year) },
                    }
                })
                .collect();
            cards.sort_by_cached_key(|c| (c.title.to_lowercase(), c.id.clone()));
            Response::Cards { cards }
        }
        Request::FillCard { vault, id, .. } => {
            // (Only a card: the candidates are the one chosen, if it is.)
            if !candidates.iter().any(|(v, i)| v == vault && i == id) {
                return Response::Error { message: "That isn’t a credit card in Passwords.".into() };
            }
            let item = match c.get(vault, id) {
                Ok(i) => i,
                Err(e) => return error(&e),
            };
            let f = card_fields(&item);
            if f.number.is_empty() {
                return Response::Error { message: format!("“{}” has no card number.", item.title) };
            }
            Response::CardDetails { number: f.number, cardholder: f.cardholder, expiry_month: f.month, expiry_year: f.year, code: f.code, brand: f.brand }
        }
        Request::Check { username, password, .. } => {
            let mut changed = None;
            for (vault, id) in candidates {
                let Ok(item) = c.get(vault, id) else { continue };
                let (user, saved) = login_fields(&item);
                if !user.is_some_and(|u| u.value.eq_ignore_ascii_case(username)) {
                    continue;
                }
                if saved.is_some_and(|p| &p.value == password) {
                    return Response::Known;
                }
                changed.get_or_insert(Response::Changed { vault: vault.clone(), id: id.clone(), title: item.title.clone() });
            }
            changed.unwrap_or(Response::New)
        }
        Request::Save { url, title, username, password, replace } => {
            if let Some((vault, id)) = replace {
                let mut item = match c.get(vault, id) {
                    Ok(i) => i,
                    Err(e) => return error(&e),
                };
                let field = match login_fields(&item).1.map(|f| f.id.clone()) {
                    Some(fid) => item.field_mut(&fid),
                    None => {
                        item.fields.push(ItemField::new("password", "password", ItemFieldType::Concealed, ""));
                        item.fields.last_mut()
                    }
                };
                if let Some(f) = field {
                    f.value = password.clone();
                }
                return match c.put(&item) {
                    Ok(saved) => {
                        let title = saved.title.clone();
                        reply(saved_for(c, saved, false));
                        Response::Saved { title, updated: true }
                    }
                    Err(e) => error(&e),
                };
            }
            let mut params = ItemCreateParams::new(ItemCategory::Login, vault, title.clone());
            params.fields = vec![ItemField::new("username", "username", ItemFieldType::Text, username), ItemField::new("password", "password", ItemFieldType::Concealed, password)];
            let site = url::Url::parse(url).map(|u| u.origin().ascii_serialization()).unwrap_or_else(|_| url.clone());
            params.websites = vec![Website { url: site, label: "website".into(), autofill_behavior: AutofillBehavior::AnywhereOnWebsite }];
            match c.create(&params) {
                Ok(item) => {
                    let title = item.title.clone();
                    reply(saved_for(c, item, true));
                    Response::Saved { title, updated: false }
                }
                Err(e) => error(&e),
            }
        }
        Request::Logins { url } => {
            let mut logins: Vec<olo_keychain::Login> = candidates
                .iter()
                .filter_map(|(vault, id)| c.get(vault, id).map_err(|e| tracing::warn!("login {id} for a page: couldn't read it: {e}")).ok())
                .map(|item| olo_keychain::Login {
                    vault: item.vault_id.clone(),
                    id: item.id.clone(),
                    username: login_fields(&item).0.map(|f| f.value.clone()).unwrap_or_default(),
                    title: item.title.clone(),
                    otp: item.fields.iter().any(|f| f.field_type == ItemFieldType::Totp && !f.value.is_empty()),
                })
                .collect();
            // Nearest first (this host, then its parent domains, then the
            // site's other hosts), then by title.
            let near: std::collections::HashMap<String, u32> = candidates
                .iter()
                .filter_map(|(vault, id)| c.get(vault, id).ok())
                .map(|item| {
                    let best = item.websites.iter().filter(|w| fits(w, url)).filter_map(|w| olo_keychain::closeness(&w.url, url)).min();
                    (item.id.clone(), best.unwrap_or(u32::MAX))
                })
                .collect();
            logins.sort_by_cached_key(|l| (near.get(&l.id).copied().unwrap_or(u32::MAX), l.title.to_lowercase(), l.username.to_lowercase()));
            Response::Logins { logins }
        }
        Request::PasskeyCreate { url, rp_id, rp_name, user_id, user_name, exclude, .. } => {
            if !olo_keychain::rp_id_fits(rp_id, url) {
                return Response::Error { message: format!("This page can’t make passkeys for {rp_id}.") };
            }
            let items: Vec<Item> = candidates.iter().filter_map(|(vault, id)| c.get(vault, id).ok()).collect();
            let theirs = |i: &&Item| passkey::stored(i).is_some_and(|s| s.rp_id.eq_ignore_ascii_case(rp_id));
            if items.iter().filter(theirs).any(|i| passkey::stored(i).is_some_and(|s| exclude.contains(&s.credential_id))) {
                return Response::PasskeyExists;
            }
            // The same account's passkey is replaced; else it joins the
            // account's login, or gets a login of its own.
            let same_user = items.iter().filter(theirs).find(|i| passkey::stored(i).is_some_and(|s| &s.user_handle == user_id));
            let login = items.iter().find(|i| passkey::stored(i).is_none() && login_fields(i).0.is_some_and(|u| !u.value.is_empty() && u.value.eq_ignore_ascii_case(user_name)));
            let new = passkey::New::generate();
            let saved = match same_user.or(login) {
                Some(item) => {
                    let mut item = item.clone();
                    new.store(&mut item, rp_id, user_id, user_name);
                    c.put(&item).map(|i| (i, false))
                }
                None => {
                    let title = if rp_name.trim().is_empty() { rp_id.clone() } else { rp_name.trim().to_string() };
                    let mut params = ItemCreateParams::new(ItemCategory::Login, vault, title);
                    params.fields = vec![ItemField::new("username", "username", ItemFieldType::Text, user_name)];
                    params.fields.extend(new.fields(rp_id, user_id, user_name));
                    params.sections = vec![passkey::section()];
                    let site = url::Url::parse(url)
                        .ok()
                        .filter(|u| u.host_str().is_some_and(|h| h.eq_ignore_ascii_case(rp_id)))
                        .map(|u| u.origin().ascii_serialization())
                        .unwrap_or_else(|| format!("https://{rp_id}"));
                    params.websites = vec![Website { url: site, label: "website".into(), autofill_behavior: AutofillBehavior::AnywhereOnWebsite }];
                    c.create(&params).map(|i| (i, true))
                }
            };
            match saved {
                Ok((item, created)) => {
                    let title = item.title.clone();
                    reply(saved_for(c, item, created));
                    let auth_data = new.auth_data(rp_id);
                    Response::PasskeyCreated {
                        title,
                        credential_id: B64.encode(&new.credential_id),
                        attestation_object: B64.encode(passkey::attestation_object(&auth_data)),
                        authenticator_data: B64.encode(&auth_data),
                        public_key: B64.encode(new.public_key_der()),
                    }
                }
                Err(e) => error(&e),
            }
        }
        Request::PasskeySign { url, rp_id, client_data_hash, .. } => {
            if !olo_keychain::rp_id_fits(rp_id, url) {
                return Response::Error { message: format!("This page can’t use passkeys for {rp_id}.") };
            }
            let Some((vault, id)) = candidates.first() else { return Response::NoPasskey };
            let Ok(hash) = B64.decode(client_data_hash) else {
                return Response::Error { message: "The page’s request was malformed.".into() };
            };
            let item = match c.get(vault, id) {
                Ok(i) => i,
                Err(e) => return error(&e),
            };
            let Some(stored) = passkey::stored(&item).filter(|s| s.rp_id.eq_ignore_ascii_case(rp_id)) else {
                return Response::Error { message: format!("“{}” has no passkey for {rp_id}.", item.title) };
            };
            let Some(key) = stored.signing_key() else {
                return Response::Error { message: format!("The passkey in “{}” is damaged.", item.title) };
            };
            let auth_data = passkey::auth_data(rp_id, 0);
            // On an agent's screen nobody was asked (what's shared with a
            // screen is its agents' to use): each use is written in the
            // screen's history instead, the site and the entry.
            if let Some(screen) = olo_keychain::shared::this_screen() {
                let who = if stored.user_name.is_empty() { item.title.clone() } else { format!("{} ({})", item.title, stored.user_name) };
                tracing::info!(screen, rp_id, item = item.title, "a passkey shared with this screen was used");
                olo_keychain::shared::log(&screen, "passkey", &[rp_id.clone(), who]);
            }
            Response::Assertion {
                credential_id: stored.credential_id.clone(),
                signature: B64.encode(passkey::sign(&key, &auth_data, &hash)),
                authenticator_data: B64.encode(&auth_data),
                user_handle: stored.user_handle.clone(),
            }
        }
        // (Its own jobs: `OtpRead`, `OtpSave`.)
        Request::OtpScan { .. } => Response::Error { message: "unexpected".into() },
        // App requests need a live, verified connection.
        Request::AppSsh { .. } | Request::AppLogin { .. } => Response::Declined,
        Request::Vault { query } => c.rex_reply(query, None),
        // What's shared with agent screens (the app checked who asks).
        Request::Shares => shares(c),
        Request::SetShares { everywhere, screen } => {
            let shares = &mut c.data.shares;
            if let Some(ids) = everywhere {
                shares.everywhere = dedup(ids);
            }
            if let Some((name, s)) = screen {
                let s = olo_keychain::ScreenShares { add: dedup(&s.add), remove: dedup(&s.remove) };
                if s.is_empty() {
                    shares.screens.remove(name);
                } else {
                    shares.screens.insert(name.clone(), s);
                }
            }
            match c.save() {
                Ok(()) => Response::Shared,
                Err(e) => error(&e),
            }
        }
        // Answered by the app itself.
        Request::Unlock => Response::Unlocked,
        // Answered on the UI thread.
        Request::Search { .. } | Request::Show { .. } | Request::Cli { .. } | Request::Passkeys { .. } => Response::Error { message: "unexpected".into() },
    }
}

/// Every item that could be shared with agent screens (no secrets), and
/// what's shared.
fn shares(c: &Vault) -> Response {
    let vault_title = |id: &str| c.data.vaults.iter().find(|v| v.id == id).map(|v| v.title.clone()).unwrap_or_default();
    let mut items: Vec<olo_keychain::Shareable> = c
        .data
        .entries
        .iter()
        .filter(|e| e.state == ItemState::Active)
        .map(|e| {
            let i = &e.item;
            let subtitle = i.username().filter(|u| !u.is_empty()).map(str::to_owned).or_else(|| i.websites.first().and_then(|w| olo_keychain::host(&w.url))).unwrap_or_default();
            olo_keychain::Shareable { vault: i.vault_id.clone(), vault_title: vault_title(&i.vault_id), id: i.id.clone(), title: i.title.clone(), subtitle, kind: i.category.label().to_string() }
        })
        .collect();
    items.sort_by_cached_key(|i| (i.title.to_lowercase(), i.id.clone()));
    Response::Shares { items, everywhere: c.data.shares.everywhere.clone(), screens: c.data.shares.screens.clone() }
}

/// `ids` once each, in their order.
fn dedup(ids: &[String]) -> Vec<String> {
    let mut seen = std::collections::HashSet::new();
    ids.iter().filter(|id| seen.insert(id.as_str())).cloned().collect()
}

/// Whether a login's website lets it fill the page at `url`.
pub fn fits(w: &Website, url: &str) -> bool {
    match w.autofill_behavior {
        AutofillBehavior::Never => false,
        AutofillBehavior::ExactDomain => {
            let parts = |u: &str| url::Url::parse(u).ok().map(|u| (u.host_str().map(str::to_ascii_lowercase), u.port_or_known_default()));
            olo_keychain::matches(&w.url, url) && parts(&w.url).is_some() && parts(&w.url) == parts(url)
        }
        _ => olo_keychain::matches(&w.url, url),
    }
}

#[cfg(test)]
mod tests {
    use olo_keychain::{Request, Response};
    use onepassword::{AutofillBehavior, ItemCategory, ItemCreateParams, ItemField, ItemFieldType, Website};

    use crate::vault::Vault;

    #[test]
    fn retrying_add_after_deletion_cannot_restore_a_passwords_link() {
        use super::{Job, session::Session};
        use crate::{edit::Editor, vault::draft::Draft};
        use olo_keychain::rex::{Query, Reply};

        let dir = crate::test_dir::TestDir::new("deleted-add");
        let file = dir.join("passwords.vault");
        let key = crate::test_app::verified_key();
        let mut v = Vault::verified(file.clone(), &key, None).unwrap();
        let mut editor = Editor::new_item(ItemCategory::Login, v.vaults()[0].id.clone(), Some("first".into()));
        editor.change(|e| e.title = "Maps".into());
        let request = |e: &mut Editor| {
            assert!(e.press_save());
            let Some(Job::Create { params, editor: Some((_, creation)), .. }) = e.save_job(None) else { panic!("expected Add") };
            (params, creation)
        };
        let (params, creation) = request(&mut editor);
        let mut session = Session::default();
        // This snapshot cannot know whether the worker published the Add.
        session.draft = Draft::seal(&v, 1, &editor);
        let first = v.add(&params, Some(&creation)).unwrap();
        let owner = "rex/test".to_owned();
        let Response::Vault { reply: Reply::Choices(ref selected) } = v.rex_reply(&Query::List, None) else { panic!("no choices") };
        assert_eq!(selected.len(), 1);
        let link = Query::Link { owner: owner.clone(), app: "rex".into(), scope: None, proof: None, selected: selected.clone() };
        let Response::Vault { reply: Reply::Entries { ref records, .. } } = v.rex_reply(&link, Some(false)) else { panic!("no link") };
        let refresh = Query::Refresh { owner, approved: vec![records[0].approved.clone()] };
        v.data.shares.everywhere.push(first.id.clone());

        // The editor missed the reply. Its retry can still update the
        // original row until someone deletes it.
        editor.end_save();
        let (params, retry) = request(&mut editor);
        assert_eq!(v.add(&params, Some(&retry)).unwrap().id, first.id);
        v.delete(&first.vault_id, &first.id).unwrap();
        editor.end_save();
        let (params, retry) = request(&mut editor);
        assert!(v.add(&params, Some(&retry)).is_err());
        drop(v);

        // Rex was closed for the deletion. Its first refresh sees the new Add.
        let mut v = Vault::verified(file, &key, None).unwrap();
        let mut editor = session.draft(&v, 2).unwrap();
        editor.put_value("password", "second".into(), false);
        let (params, retry) = request(&mut editor);
        let new = v.add(&params, Some(&retry)).unwrap();
        assert_ne!(new.id, first.id);
        assert!(!v.data.shares.of(None).contains(&new.id));
        assert!(matches!(v.rex_reply(&link, Some(false)), Response::Declined));
        let Response::Vault { reply: Reply::Entries { ref records, ref removed, .. } } = v.rex_reply(&refresh, None) else { panic!("no refresh") };
        assert!(records.is_empty());
        assert_eq!(removed, &[selected[0].id.clone()]);
    }

    #[test]
    fn retrying_add_after_two_locks_keeps_the_id_assigned_during_the_first_lock() {
        use super::{Job, session::Session};
        use crate::{
            edit::Editor,
            vault::{Change, draft::Draft},
        };

        let dir = crate::test_dir::TestDir::new("store-add-");
        let file = dir.join("passwords.vault");
        let key = crate::test_app::verified_key();
        let mut v = Vault::verified(file.clone(), &key, None).unwrap();
        let mut vault = v.vaults().remove(0);
        vault.id = "work".into();
        v.apply(vec![Change::Vaults { account: "sam".into(), vaults: vec![vault.clone()], home: true }]).unwrap();
        let mut editor = Editor::new_item(ItemCategory::Login, vault.id.clone(), None);
        editor.change(|e| e.title = "Maps".into());
        let request = |e: &mut Editor| {
            assert!(e.press_save());
            let Some(Job::Create { params, editor: Some((_, creation)), .. }) = e.save_job(None) else { panic!("expected Add") };
            (params, creation)
        };
        let (params, creation) = request(&mut editor);
        let mut item = v.add(&params, Some(&creation)).unwrap();
        editor.end_save();
        editor.change(|e| e.notes = "unsaved".into());
        let mut session = Session::default();
        session.draft = Draft::seal(&v, 1, &editor);
        let rev = v.data.entries[0].rev;
        let receipt = v.prepare_send().unwrap().unwrap();
        drop(v);
        let local_id = std::mem::replace(&mut item.id, "uploaded".into());
        receipt.write(&[Change::Pushed { local_id, rev, item: Box::new(item), state: onepassword::ItemState::Active }]).unwrap();

        // A second lock overtakes delivery of the restored draft.
        let v = Vault::verified(file.clone(), &key, None).unwrap();
        assert_eq!(v.items(&vault.id)[0].id, "uploaded");
        assert!(session.draft(&v, 2).is_some());
        session.close(true);
        drop(v);
        let mut v = Vault::verified(file, &key, None).unwrap();
        let mut editor = session.draft(&v, 3).unwrap();
        assert_eq!(editor.notes, "unsaved");
        let (params, creation) = request(&mut editor);
        assert!(v.add(&params, Some(&creation)).is_err(), "Add recreated the login under its old ID");
        assert_eq!(v.items(&vault.id).len(), 1);
    }

    /// An Olo program's secret (DiskBackup's key): kept as a Password item
    /// once (the same again leaves it), and read back by its title.
    #[test]
    fn programs_keep_their_secrets() {
        let dir = crate::test_dir::TestDir::new("store-secret-");
        let mut v = Vault::open_at(dir.join("passwords.vault"), Some(&dir.join("key"))).unwrap();
        let vault = v.data.vaults[0].id.clone();
        let keep = Request::KeepSecret { title: "DiskBackup Key".into(), secret: "abc123".into(), note: "the key".into() };
        assert!(matches!(super::keychain(&mut v, &keep, &[], &vault, &|_| {}), Response::Saved { .. }));
        let ids: Vec<(String, String)> = v.items(&vault).into_iter().filter(|i| i.title == "DiskBackup Key").map(|i| (vault.clone(), i.id)).collect();
        assert_eq!(ids.len(), 1);
        let item = v.get(&vault, &ids[0].1).unwrap();
        assert_eq!((item.category, item.notes.as_str()), (ItemCategory::Password, "the key"));
        // The same again: still one.
        super::keychain(&mut v, &keep, &ids, &vault, &|_| {});
        assert_eq!(v.items(&vault).iter().filter(|i| i.title == "DiskBackup Key").count(), 1);
        let r = super::keychain(&mut v, &Request::Secrets { title: "DiskBackup Key".into() }, &ids, &vault, &|_| {});
        let Response::Secrets { values } = &r else { panic!("not secrets") };
        assert_eq!(values, &["abc123"]);
    }

    /// A one-time code a page shows to be set up: read from its picture
    /// with the site's logins it could go in; added to a login, put in
    /// place of the one it has, or kept in a new login; one a login has
    /// already is known, and a picture with none says so.
    /// A login's one-time code alone, for a page it's for: the code as
    /// it is now and how long it has; refused for another site, and for
    /// a login with none. Nothing else of the login comes with it.
    #[test]
    fn a_logins_code_alone() {
        let dir = crate::test_dir::TestDir::new("store-code-");
        let mut v = Vault::open_at(dir.join("passwords.vault"), Some(&dir.join("key"))).unwrap();
        let vault = v.data.vaults[0].id.clone();
        let site = |url: &str| vec![Website { url: url.into(), label: "website".into(), autofill_behavior: AutofillBehavior::AnywhereOnWebsite }];
        let uri = "otpauth://totp/Example:ann?secret=GEZDGNBVGY3TQOJQGEZDGNBVGY3TQOJQ&issuer=Example";
        let mut p = ItemCreateParams::new(ItemCategory::Login, vault.clone(), "Example");
        p.fields = vec![
            ItemField::new("username", "username", ItemFieldType::Text, "ann"),
            ItemField::new("password", "password", ItemFieldType::Concealed, "hunter2"),
            ItemField::new("one-time password", "one-time password", ItemFieldType::Totp, uri),
        ];
        p.websites = site("https://example.com");
        let with = v.create(&p).unwrap();
        let mut p = ItemCreateParams::new(ItemCategory::Login, vault.clone(), "Plain");
        p.fields = vec![ItemField::new("password", "password", ItemFieldType::Concealed, "hunter2")];
        p.websites = site("https://example.com");
        let without = v.create(&p).unwrap();
        let ids = vec![(vault.clone(), with.id.clone()), (vault.clone(), without.id.clone())];
        let ask = |v: &mut Vault, url: &str, id: &str| super::keychain(v, &Request::Code { url: url.into(), vault: vault.clone(), id: id.into() }, &ids, "", &|_| {});
        // (Asked either side of working it out here: a code that turned
        // over between is one of the two.)
        let totp = onepassword::totp::Totp::parse(uri).unwrap();
        let before = totp.now().0;
        let got = ask(&mut v, "https://example.com/login/two-step", &with.id);
        let after = totp.now().0;
        assert!(matches!(&got, Response::Code { code, seconds } if (*code == before || *code == after) && (1..=30).contains(seconds) && code.len() == 6), "{:?}", std::mem::discriminant(&got));
        let said = serde_json::to_string(&got).unwrap();
        assert!(!said.contains("hunter2") && !said.contains("ann"), "the code and nothing else");
        assert!(matches!(ask(&mut v, "https://elsewhere.example/", &with.id), Response::Error { .. }));
        assert!(matches!(&ask(&mut v, "https://example.com/", &without.id), Response::Error { message } if message.contains("no one-time code")));
    }

    #[test]
    fn a_pages_one_time_code_is_kept() {
        use base64::Engine as _;
        // (On disk: /tmp is memory here.)
        let dir = crate::test_dir::TestDir::new("store-otp-");
        let mut v = Vault::open_at(dir.join("passwords.vault"), Some(&dir.join("key"))).unwrap();
        let vault = v.data.vaults[0].id.clone();
        let mut p = ItemCreateParams::new(ItemCategory::Login, vault.clone(), "Example");
        p.fields = vec![ItemField::new("username", "username", ItemFieldType::Text, "ann@example.com"), ItemField::new("password", "password", ItemFieldType::Concealed, "hunter2")];
        p.websites = vec![Website { url: "https://example.com".into(), label: "website".into(), autofill_behavior: AutofillBehavior::AnywhereOnWebsite }];
        let login = v.create(&p).unwrap();
        let ids = vec![(vault.clone(), login.id.clone())];
        let b64 = |file: Vec<u8>| base64::engine::general_purpose::STANDARD.encode(file);
        let scan =
            |uri: &str| Request::OtpScan { url: "https://example.com/settings/security".into(), title: "Security".into(), image: b64(crate::qr::tests::page_with(uri, 4, (300, 200), (1200, 800))) };
        let first = crate::qr::tests::URI;
        // Shown, and the login has none: found, to ask about.
        let (uri, logins) = super::otp_read(&mut v, &scan(first), &ids).unwrap();
        assert_eq!(uri, first);
        assert_eq!(logins, [super::OtpLogin { vault: vault.clone(), id: login.id.clone(), title: "Example".into(), username: "ann@example.com".into(), has: false }]);
        // Agreed: added to the login, whose password stays.
        let saved = super::otp_save(&mut v, &scan(first), Some(&ids[0]), &vault, &uri, &|_| {});
        assert!(matches!(&saved, Response::Saved { title, updated: true } if title == "Example"), "{saved:?}");
        let item = v.get(&vault, &login.id).unwrap();
        let codes: Vec<&str> = item.fields.iter().filter(|f| f.field_type == ItemFieldType::Totp).map(|f| f.value.as_str()).collect();
        assert_eq!(codes, [first]);
        assert_eq!(item.field("password").map(|f| f.value.as_str()), Some("hunter2"));
        // Shown again: the login has that very one.
        assert!(matches!(super::otp_read(&mut v, &scan(first), &ids).unwrap_err(), Response::Known));
        // Another (set up again at the site): the login has one; in its place.
        let second = "otpauth://totp/Example:ann@example.com?secret=GEZDGNBVGY3TQOJQ&issuer=Example";
        let (uri, logins) = super::otp_read(&mut v, &scan(second), &ids).unwrap();
        assert!(logins[0].has);
        super::otp_save(&mut v, &scan(second), Some(&ids[0]), &vault, &uri, &|_| {});
        let item = v.get(&vault, &login.id).unwrap();
        assert_eq!(item.fields.iter().filter(|f| f.field_type == ItemFieldType::Totp).map(|f| f.value.as_str()).collect::<Vec<_>>(), [second]);
        // No login for the site: a new one, named and with the account as the code says.
        let other = "otpauth://totp/Shop:bob@shop.test?secret=JBSWY3DPEHPK3PXP&issuer=Shop";
        let at_shop = Request::OtpScan { url: "https://shop.test/2fa".into(), title: "Two-factor".into(), image: b64(crate::qr::tests::page_with(other, 4, (20, 20), (500, 500))) };
        let (uri, logins) = super::otp_read(&mut v, &at_shop, &[]).unwrap();
        assert!(logins.is_empty());
        assert!(matches!(&super::otp_save(&mut v, &at_shop, None, &vault, &uri, &|_| {}), Response::Saved { title, updated: false } if title == "Shop"));
        let shop = v.items(&vault).into_iter().find(|i| i.title == "Shop").unwrap();
        let shop = v.get(&vault, &shop.id).unwrap();
        assert_eq!((shop.field("username").map(|f| f.value.as_str()), shop.websites[0].url.as_str()), (Some("bob@shop.test"), "https://shop.test"));
        // A picture with no such code, and one that isn't a picture.
        let none = Request::OtpScan { url: "https://example.com".into(), title: String::new(), image: b64(crate::qr::tests::page_with("https://example.com", 4, (20, 20), (300, 300))) };
        assert!(matches!(super::otp_read(&mut v, &none, &ids).unwrap_err(), Response::NoCode));
        let bad = Request::OtpScan { url: "https://example.com".into(), title: String::new(), image: "!!".into() };
        assert!(matches!(super::otp_read(&mut v, &bad, &ids).unwrap_err(), Response::Error { .. }));
    }

    /// A page's logins come nearest first: its own host, its parent
    /// domains, then the site's other hosts.
    #[test]
    fn logins_nearest_first() {
        let dir = crate::test_dir::TestDir::new("store-test-");
        let mut v = Vault::open_at(dir.join("passwords.vault"), Some(&dir.join("key"))).unwrap();
        let vault = v.data.vaults[0].id.clone();
        let mut ids = Vec::new();
        for (title, site) in [("A mail", "https://mail.google.com"), ("B root", "https://google.com"), ("C accounts", "https://accounts.google.com")] {
            let mut p = ItemCreateParams::new(ItemCategory::Login, vault.clone(), title);
            p.fields = vec![ItemField::new("username", "username", ItemFieldType::Text, "me")];
            p.websites = vec![Website { url: site.into(), label: "website".into(), autofill_behavior: AutofillBehavior::AnywhereOnWebsite }];
            ids.push((vault.clone(), v.create(&p).unwrap().id));
        }
        let request = Request::Logins { url: "https://accounts.google.com/signin".into() };
        let response = super::keychain(&mut v, &request, &ids, &vault, &|_| {});
        let Response::Logins { logins } = &response else { panic!("not logins") };
        let titles: Vec<&str> = logins.iter().map(|l| l.title.as_str()).collect();
        assert_eq!(titles, ["C accounts", "B root", "A mail"]);
    }

    /// A page's card menu gets each card's title, name, brand, last four
    /// digits and expiry, never its number or code; filling gets those,
    /// and only for a card.
    #[test]
    fn cards_for_a_card_form() {
        let dir = crate::test_dir::TestDir::new("store-cards-");
        let mut v = Vault::open_at(dir.join("passwords.vault"), Some(&dir.join("key"))).unwrap();
        let vault = v.data.vaults[0].id.clone();
        let mut p = ItemCreateParams::new(ItemCategory::CreditCard, vault.clone(), "Travel Visa");
        p.fields = vec![
            ItemField::new("cardholder", "cardholder name", ItemFieldType::Text, "Jane Doe"),
            ItemField::new("type", "type", ItemFieldType::CreditCardType, "Visa"),
            ItemField::new("ccnum", "number", ItemFieldType::CreditCardNumber, "4111 1111 1111 1234"),
            ItemField::new("cvv", "verification number", ItemFieldType::Concealed, "321"),
            ItemField::new("expiry", "expiry date", ItemFieldType::MonthYear, "08/2029"),
        ];
        let card = v.create(&p).unwrap().id;
        let mut l = ItemCreateParams::new(ItemCategory::Login, vault.clone(), "Mail");
        l.fields = vec![ItemField::new("username", "username", ItemFieldType::Text, "me")];
        let login = v.create(&l).unwrap().id;
        let cards = vec![(vault.clone(), card.clone())];
        let r = super::keychain(&mut v, &Request::Cards { url: "https://shop.example/pay".into() }, &cards, &vault, &|_| {});
        let Response::Cards { cards: listed } = &r else { panic!("not cards") };
        assert_eq!(listed.len(), 1);
        let c = &listed[0];
        assert_eq!((c.title.as_str(), c.cardholder.as_str(), c.brand.as_str(), c.last4.as_str(), c.expiry.as_str()), ("Travel Visa", "Jane Doe", "Visa", "1234", "08/2029"));
        assert!(!serde_json::to_string(&r).unwrap().contains("4111"), "never the number");
        let mut fill = |id: &str, candidates: &[(String, String)]| {
            super::keychain(&mut v, &Request::FillCard { url: "https://shop.example/pay".into(), vault: vault.clone(), id: id.into() }, candidates, &vault, &|_| {})
        };
        match &fill(&card, &cards) {
            Response::CardDetails { number, cardholder, expiry_month, expiry_year, code, brand } => {
                assert_eq!(
                    (number.as_str(), cardholder.as_str(), expiry_month.as_str(), expiry_year.as_str(), code.as_str(), brand.as_str()),
                    ("4111111111111234", "Jane Doe", "08", "2029", "321", "Visa")
                );
            }
            other => panic!("{other:?}"),
        }
        // A login isn't a card, whatever the extension asks.
        assert!(matches!(fill(&login, &cards), Response::Error { .. }));
    }

    /// Search sees each field with its section's title, a secret's
    /// label but never its value, and sections by their titles.
    #[test]
    fn search_sees_sections_and_fields() {
        let dir = crate::test_dir::TestDir::new("store-index-");
        let mut v = Vault::open_at(dir.join("passwords.vault"), Some(&dir.join("key"))).unwrap();
        let mut p = ItemCreateParams::new(ItemCategory::Server, v.data.vaults[0].id.clone(), "Box");
        p.sections = vec![onepassword::ItemSection { id: "admin".into(), title: "Admin Console".into() }, onepassword::ItemSection { id: "empty".into(), title: "Unused".into() }];
        p.fields = vec![
            ItemField::new("username", "username", ItemFieldType::Text, "deploy"),
            ItemField::new("url", "admin console URL", ItemFieldType::Text, "console.example.net").in_section("admin"),
            ItemField::new("pw", "console password", ItemFieldType::Concealed, "Quarry-Fable-88").in_section("admin"),
        ];
        let id = v.create(&p).unwrap().id;
        let index = super::index(&v);
        let s = &index[&id];
        let fields: Vec<(&str, &str, &str)> = s.fields.iter().map(|f| (f.section.as_str(), f.label.as_str(), f.value.as_str())).collect();
        assert_eq!(fields, [("Admin Console", "admin console URL", "console.example.net"), ("Admin Console", "console password", "")]);
        assert!(s.text.contains("Admin Console") && s.text.contains("console password"));
        assert!(!s.text.contains("Quarry") && !s.text.contains("Unused"), "{}", s.text);
    }
}
