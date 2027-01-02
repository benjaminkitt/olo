//! Answers for `op` (Olo's stand-in for 1Password's command-line tool,
//! apps/op): vaults, items and `op://` references from the store, in the
//! JSON shapes 1Password's `op` prints, and which terminal sessions the
//! person has allowed.
//!
//! As with 1Password's own app integration, `op` gets nothing until the
//! person allows the terminal session it runs in (its process session
//! and terminal, read from the kernel, not taken from `op`'s word). An
//! allowed session stays allowed while it keeps asking at least every
//! 10 minutes, for at most 12 hours, and until Passwords locks.
//!
//! Rex runs `op` here for the hosts it is connected to. One answer covers
//! one host, for as long as a terminal session's would.

use std::{
    collections::HashMap,
    time::{Duration, Instant},
};

use olo_keychain::{
    CliQuery, Response, SshOrigin,
    carrier::{Carrier, HostOp},
};
use onepassword::{Item, ItemCategory, ItemField, ItemFieldType, ItemState, VaultOverview, reference, totp::Totp};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::vault::{Data, Entry};

/// How long an allowed session may go without asking.
const IDLE: Duration = Duration::from_secs(10 * 60);
/// How long it stays allowed however often it asks.
const MOST: Duration = Duration::from_secs(12 * 60 * 60);

/// What one approval covers.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Session {
    /// A terminal session: the kernel's session id and controlling
    /// terminal (0: none).
    Terminal { sid: i32, tty: u64 },
    /// One of Olo's own apps that sign in to hosts by themselves, by its
    /// name: Rex, or Token Manager, which keeps its pool on a host in step
    /// with no window and no terminal. It can ask from any session of the
    /// kernel's. Another app has an answer of its own.
    Olo(&'static str),
    /// The SSH keys, for a host's terminals ([`Session::of_host`]).
    Host([u8; 32]),
    /// The same for a host that nobody gave a key for. An answer covers
    /// one request ([`Session::lasts`]).
    UnknownHost([u8; 32]),
    /// A host's `op` ([`Session::of_op`]).
    Op([u8; 32]),
}

impl Session {
    /// A command that runs on this computer. Rex runs a host's `op` here,
    /// so the settings for local commands apply to it too.
    pub fn is_local(self) -> bool {
        matches!(self, Session::Terminal { .. } | Session::Op(_))
    }

    pub fn has_terminal(self) -> bool {
        matches!(self, Session::Terminal { tty: 1.., .. })
    }

    /// A host whose terminals ask through Rex or Armada, allowed and
    /// forgotten as a terminal session of this computer is. Another
    /// machine at the same address has another key, so it is asked about
    /// again.
    pub fn of_host(origin: &SshOrigin) -> Session {
        let key = origin.key.as_deref().filter(|key| !key.trim().is_empty());
        let covered = Sha256::digest(json!([origin.address, key]).to_string()).into();
        if key.is_some() { Session::Host(covered) } else { Session::UnknownHost(covered) }
    }

    /// Whether an answer covers later requests too. Another machine can
    /// answer at the address of a host that gave no key.
    pub fn lasts(self) -> bool {
        !matches!(self, Session::UnknownHost(_))
    }

    /// A host's `op`. Another machine at the same address has another
    /// key, so it is asked about again. A host with no key is known by
    /// Rex's connection to it, and the next connection is asked about
    /// again. Both of Rex's own clients share the answer for a host with a
    /// key. A personal OTalk app needs its own, which ends with the app's
    /// process. With nothing to tell the host by, the answer covers the
    /// one command.
    pub fn of_op(op: &HostOp) -> Session {
        let covered = match (&op.host, &op.carrier) {
            (Some(host), Carrier::Rex) => json!(["host", host]),
            (Some(host), Carrier::App { process, .. }) => json!(["app", host, process.pid, process.started]),
            _ => json!(["command", op.process.pid, op.process.started]),
        };
        Session::Op(Sha256::digest(covered.to_string()).into())
    }
}

/// The session process `pid` is in (from `/proc/PID/stat`).
pub fn session_of(pid: i32) -> Option<Session> {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    // After the command name (which may hold spaces and parentheses):
    // state, ppid, pgrp, session, tty_nr.
    let rest = &stat[stat.rfind(')')? + 2..];
    let f: Vec<&str> = rest.split_whitespace().collect();
    Some(Session::Terminal { sid: f.get(3)?.parse().ok()?, tty: f.get(4)?.parse().ok()? })
}

/// For the alert: what is asking, e.g. "op inject -i .env.example -o .env",
/// run by "zsh" in "~/src/app".
pub struct Asker {
    pub command: String,
    pub parent: Option<String>,
    pub cwd: Option<String>,
}

pub fn asker(pid: i32) -> Asker {
    let cmdline = std::fs::read(format!("/proc/{pid}/cmdline")).unwrap_or_default();
    let mut args: Vec<String> = cmdline.split(|&b| b == 0).filter(|a| !a.is_empty()).map(|a| String::from_utf8_lossy(a).into_owned()).collect();
    if let Some(first) = args.first_mut() {
        *first = first.rsplit('/').next().unwrap_or(first).to_string();
    }
    let mut command = args.join(" ");
    if command.chars().count() > 120 {
        command = command.chars().take(119).collect::<String>() + "…";
    }
    let ppid = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok().and_then(|s| s[s.rfind(')')? + 2..].split_whitespace().nth(1)?.parse::<i32>().ok());
    let parent = ppid.and_then(|p| std::fs::read_to_string(format!("/proc/{p}/comm")).ok()).map(|s| s.trim().to_string());
    let home = std::env::var("HOME").unwrap_or_default();
    let cwd = std::fs::read_link(format!("/proc/{pid}/cwd")).ok().map(|p| {
        let p = p.to_string_lossy().into_owned();
        match p.strip_prefix(&home) {
            Some(rest) if !home.is_empty() => format!("~{rest}"),
            _ => p,
        }
    });
    Asker { command, parent, cwd }
}

/// When each session was approved and when it last used that approval.
type Approvals = HashMap<Session, (Instant, Instant)>;

/// Reading and signing share one approval. A terminal's changes have
/// their own approval and lifetime.
#[derive(Default)]
pub struct Grants {
    allowed: Approvals,
    writes: Approvals,
}

impl Grants {
    fn use_approval(approvals: &mut Approvals, session: Session) -> bool {
        let now = Instant::now();
        approvals.retain(|_, (since, last)| now - *since < MOST && now - *last < IDLE);
        match approvals.get_mut(&session) {
            Some((_, last)) => {
                *last = now;
                true
            }
            None => false,
        }
    }

    pub fn check(&mut self, session: Session) -> bool {
        Self::use_approval(&mut self.allowed, session)
    }

    pub fn allow(&mut self, session: Session) {
        let now = Instant::now();
        self.allowed.insert(session, (now, now));
    }

    /// Archive and Delete always need their own answer.
    pub fn check_writes(&mut self, session: Session) -> bool {
        Self::use_approval(&mut self.writes, session)
    }

    pub fn allow_writes(&mut self, session: Session) {
        let now = Instant::now();
        self.writes.insert(session, (now, now));
    }

    /// The services available to local commands changed.
    pub fn clear_local(&mut self) {
        self.allowed.retain(|session, _| !session.is_local());
        self.writes.retain(|session, _| !session.is_local());
    }

    /// Locking ends every session's permission.
    pub fn clear(&mut self) {
        self.allowed.clear();
        self.writes.clear();
    }
}

/// `op`'s name for a category.
pub fn category(c: ItemCategory) -> &'static str {
    match c {
        ItemCategory::Login => "LOGIN",
        ItemCategory::SecureNote => "SECURE_NOTE",
        ItemCategory::CreditCard => "CREDIT_CARD",
        ItemCategory::CryptoWallet => "CRYPTO_WALLET",
        ItemCategory::Identity => "IDENTITY",
        ItemCategory::Password => "PASSWORD",
        ItemCategory::Document => "DOCUMENT",
        ItemCategory::ApiCredentials => "API_CREDENTIAL",
        ItemCategory::BankAccount => "BANK_ACCOUNT",
        ItemCategory::Database => "DATABASE",
        ItemCategory::DriverLicense => "DRIVER_LICENSE",
        ItemCategory::Email => "EMAIL_ACCOUNT",
        ItemCategory::MedicalRecord => "MEDICAL_RECORD",
        ItemCategory::Membership => "MEMBERSHIP",
        ItemCategory::OutdoorLicense => "OUTDOOR_LICENSE",
        ItemCategory::Passport => "PASSPORT",
        ItemCategory::Rewards => "REWARD_PROGRAM",
        ItemCategory::Router => "WIRELESS_ROUTER",
        ItemCategory::Server => "SERVER",
        ItemCategory::SshKey => "SSH_KEY",
        ItemCategory::SocialSecurityNumber => "SOCIAL_SECURITY_NUMBER",
        ItemCategory::SoftwareLicense => "SOFTWARE_LICENSE",
        ItemCategory::Person => "CUSTOM",
        ItemCategory::Unsupported => "CUSTOM",
    }
}

pub(crate) fn field_type(t: ItemFieldType) -> &'static str {
    match t {
        ItemFieldType::Text => "STRING",
        ItemFieldType::Concealed => "CONCEALED",
        ItemFieldType::CreditCardType => "CREDIT_CARD_TYPE",
        ItemFieldType::CreditCardNumber => "CREDIT_CARD_NUMBER",
        ItemFieldType::Phone => "PHONE",
        ItemFieldType::Url => "URL",
        ItemFieldType::Totp => "OTP",
        ItemFieldType::Email => "EMAIL",
        ItemFieldType::Reference => "REFERENCE",
        ItemFieldType::SshKey => "SSHKEY",
        ItemFieldType::Menu => "MENU",
        ItemFieldType::MonthYear => "MONTH_YEAR",
        ItemFieldType::Address => "ADDRESS",
        ItemFieldType::Date => "DATE",
        _ => "UNKNOWN",
    }
}

/// Only a missing name lets a caller try another store. Keep the
/// distinction until the whole reference has been checked.
enum LookupError {
    Missing(String),
    Failed(String),
}

impl LookupError {
    fn message(self) -> String {
        match self {
            Self::Missing(message) | Self::Failed(message) => message,
        }
    }
}

impl From<String> for LookupError {
    fn from(message: String) -> Self {
        Self::Failed(message)
    }
}

/// Older callers take the first match by ID, or the first field or
/// file by name. A local-first lookup needs one unambiguous match.
fn first_match<T>(mut matches: impl Iterator<Item = T>, local_first: bool) -> Result<Option<T>, LookupError> {
    let first = matches.next();
    if local_first && first.is_some() && matches.next().is_some() {
        return Err(LookupError::Failed("more than one matches. Use its ID.".into()));
    }
    Ok(first)
}

fn find<'a, T: 'a>(
    list: impl Iterator<Item = &'a T> + Clone,
    key: &str,
    id: impl Fn(&T) -> &str,
    name: impl Fn(&T) -> &str,
    local_first: bool,
    what: impl FnOnce() -> String,
) -> Result<&'a T, LookupError> {
    if let Some(x) = first_match(list.clone().filter(|x| id(x) == key), local_first)? {
        return Ok(x);
    }
    let mut named = list.filter(|x| name(x).eq_ignore_ascii_case(key));
    match (named.next(), named.next()) {
        (Some(x), None) => Ok(x),
        (None, _) => Err(LookupError::Missing(format!("{}: not found", what()))),
        _ => Err(LookupError::Failed(format!("{}: more than one matches; use its ID", what()))),
    }
}

fn lookup_vault<'a>(data: &'a Data, key: &str, local_first: bool) -> Result<&'a VaultOverview, LookupError> {
    find(data.vaults.iter(), key, |v| &v.id, |v| &v.title, local_first, || format!("\"{key}\" isn't a vault in this account"))
}

pub(crate) fn vault<'a>(data: &'a Data, key: &str) -> Result<&'a VaultOverview, String> {
    lookup_vault(data, key, false).map_err(LookupError::message)
}

fn item<'a>(data: &'a Data, vault_key: Option<&str>, key: &str) -> Result<&'a Entry, String> {
    item_in(data, vault_key, key, false)
}

/// An item by its ID or name, in a vault or any, the archived too where
/// asked (`--include-archive`).
pub(crate) fn item_in<'a>(data: &'a Data, vault_key: Option<&str>, key: &str, include_archive: bool) -> Result<&'a Entry, String> {
    lookup_item(data, vault_key, key, include_archive, false).map_err(LookupError::message)
}

fn lookup_item<'a>(data: &'a Data, vault_key: Option<&str>, key: &str, include_archive: bool, local_first: bool) -> Result<&'a Entry, LookupError> {
    let in_vault = vault_key.map(|v| lookup_vault(data, v, local_first)).transpose()?;
    let list = data.entries.iter().filter(|e| e.state == ItemState::Active || include_archive && e.state == ItemState::Archived).filter(|e| in_vault.is_none_or(|v| e.item.vault_id == v.id));
    find(
        list,
        key,
        |e| &e.item.id,
        |e| &e.item.title,
        local_first,
        || {
            let location = vault_key.map(|v| format!(" in vault {v}")).unwrap_or_default();
            format!("\"{key}\" isn't an item{location}")
        },
    )
}

fn vault_name(data: &Data, id: &str) -> String {
    data.vaults.iter().find(|v| v.id == id).map_or_else(|| id.to_string(), |v| v.title.clone())
}

fn time(t: chrono::DateTime<chrono::Utc>) -> String {
    t.to_rfc3339_opts(chrono::SecondsFormat::Secs, true)
}

fn part(name: &str, id: &str) -> String {
    if reference::SecretReference::is_valid_name(name) { name.to_string() } else { id.to_string() }
}

pub(crate) fn overview(data: &Data, e: &Entry) -> Value {
    let i = &e.item;
    let mut v = json!({
        "id": i.id,
        "title": i.title,
        "version": i.version,
        "vault": { "id": i.vault_id, "name": vault_name(data, &i.vault_id) },
        "category": category(i.category),
        "last_edited_by": "",
        "created_at": time(i.created_at),
        "updated_at": time(i.updated_at),
        "additional_information": additional(i),
    });
    if e.state == ItemState::Archived {
        v["state"] = json!("ARCHIVED");
    }
    if !i.tags.is_empty() {
        v["tags"] = json!(i.tags);
    }
    if !i.websites.is_empty() {
        v["urls"] = urls(i);
    }
    v
}

/// What `op item list` shows under a title: a login's username.
fn additional(i: &Item) -> String {
    i.fields.iter().find(|f| f.section_id.is_none() && f.id == "username").map(|f| f.value.clone()).unwrap_or_default()
}

fn urls(i: &Item) -> Value {
    Value::Array(
        i.websites
            .iter()
            .enumerate()
            .map(|(n, w)| {
                let mut u = json!({ "label": w.label, "href": w.url });
                if n == 0 {
                    u["primary"] = json!(true);
                }
                u
            })
            .collect(),
    )
}

/// The `op://` reference to field `field` of item `i` in the vault named
/// `vault` (as `op item get` gives it, and as `op read` and `op inject`
/// take it): names where they make a valid reference, else ids. What
/// Passwords' Copy Reference copies too.
pub fn reference(vault: &str, i: &Item, field: &ItemField) -> String {
    let vault = part(vault, &i.vault_id);
    let title = part(&i.title, &i.id);
    let section = field.section_id.as_ref().and_then(|s| i.sections.iter().find(|x| &x.id == s));
    let label = if field.title.is_empty() { field.id.clone() } else { field.title.clone() };
    match section {
        Some(s) => format!("op://{vault}/{title}/{}/{}", part(&s.title, &s.id), part(&label, &field.id)),
        None => format!("op://{vault}/{title}/{}", part(&label, &field.id)),
    }
}

/// The reference to item `i`'s notes.
pub fn notes_reference(vault: &str, i: &Item) -> String {
    format!("op://{}/{}/notesPlain", part(vault, &i.vault_id), part(&i.title, &i.id))
}

/// The field an item's reference is to, when no field is named: its
/// password, else its first secret (an API key's credential, a card's
/// number, an SSH key), else its first field with a value.
pub fn main_field(i: &Item) -> Option<&ItemField> {
    let secret = |t: ItemFieldType| matches!(t, ItemFieldType::Concealed | ItemFieldType::SshKey | ItemFieldType::CreditCardNumber | ItemFieldType::Totp);
    i.fields
        .iter()
        .find(|f| f.id == "password" && f.section_id.is_none() && !f.value.is_empty())
        .or_else(|| i.fields.iter().find(|f| secret(f.field_type) && !f.value.is_empty()))
        .or_else(|| i.fields.iter().find(|f| !f.value.is_empty()))
}

/// SSH key `value` as OpenSSH's own text.
fn openssh(value: &str) -> Result<String, String> {
    let key = crate::agent::private_key(value)?;
    key.to_openssh(ssh_key::LineEnding::LF).map(|t| t.to_string()).map_err(|e| e.to_string())
}

pub(crate) fn private_key_field(category: ItemCategory, id: &str) -> bool {
    category == ItemCategory::SshKey && id == "private_key"
}

/// An item as `op item get --format json` prints it, values included.
pub fn full(data: &Data, e: &Entry) -> Value {
    let i = &e.item;
    let mut v = overview(data, e);
    let vault_title = vault_name(data, &i.vault_id);
    let sections: Vec<Value> = i.sections.iter().map(|s| json!({ "id": s.id, "label": s.title })).collect();
    let mut fields: Vec<Value> = Vec::new();
    // (An SSH key's public key and fingerprint before it and its type
    // after it, worked out from it, as 1Password lists them.)
    let shown: Vec<ItemField> = i
        .fields
        .iter()
        .flat_map(|f| {
            let derived = (f.field_type == ItemFieldType::SshKey).then(|| crate::agent::derived(&f.value)).flatten().map(|d| crate::agent::derived_fields(i, f, &d)).unwrap_or_default();
            let (over, under): (Vec<ItemField>, Vec<ItemField>) = derived.into_iter().partition(|x| x.id != crate::agent::KEY_TYPE);
            over.into_iter().chain([f.clone()]).chain(under)
        })
        .collect();
    for f in &shown {
        let section = f.section_id.as_ref().and_then(|s| i.sections.iter().find(|x| &x.id == s));
        let label = if f.title.is_empty() { f.id.clone() } else { f.title.clone() };
        let path = reference(&vault_title, i, f);
        // Older templates could save the private key as text. Keep it
        // hidden without making it a key the SSH agent can use.
        let kind = if private_key_field(i.category, &f.id) && f.field_type != ItemFieldType::SshKey { ItemFieldType::Concealed } else { f.field_type };
        let mut x = json!({ "id": f.id, "type": field_type(kind), "label": label, "value": f.value, "reference": path });
        if let Some(s) = section {
            x["section"] = json!({ "id": s.id, "label": s.title });
        }
        if section.is_none() {
            match f.id.as_str() {
                "username" => x["purpose"] = json!("USERNAME"),
                "password" => x["purpose"] = json!("PASSWORD"),
                _ => {}
            }
        }
        if f.field_type == ItemFieldType::Totp
            && let Ok(t) = Totp::parse(&f.value)
        {
            x["totp"] = json!(t.now().0);
        }
        if f.field_type == ItemFieldType::SshKey
            && let Ok(text) = openssh(&f.value)
        {
            x["ssh_formats"] = json!({ "openssh": { "reference": format!("{path}?ssh-format=openssh"), "value": text } });
        }
        fields.push(x);
    }
    if !i.notes.is_empty() || i.category == ItemCategory::SecureNote {
        fields.push(json!({
            "id": "notesPlain", "type": "STRING", "purpose": "NOTES", "label": "notesPlain",
            "value": i.notes, "reference": notes_reference(&vault_title, i),
        }));
    }
    v["sections"] = Value::Array(sections);
    v["fields"] = Value::Array(fields);
    // (Its attachments, and a Document item's file, as 1Password lists
    // them: read by `op read` of the reference, `CliQuery::FileGet`.)
    let files: Vec<Value> = i
        .document
        .iter()
        .map(|d| json!({ "id": d.id, "name": d.name, "size": d.size }))
        .chain(i.files.iter().map(|f| {
            let mut x = json!({ "id": f.attributes.id, "name": f.attributes.name, "size": f.attributes.size });
            if let Some(s) = i.sections.iter().find(|s| !f.section_id.is_empty() && s.id == f.section_id) {
                x["section"] = json!({ "id": s.id, "label": s.title });
            }
            x
        }))
        .collect();
    if !files.is_empty() {
        v["files"] = Value::Array(files);
    }
    v
}

fn named_file<'a>(i: &'a Item, r: &reference::SecretReference, local_first: bool) -> Result<Option<&'a onepassword::FileAttributes>, LookupError> {
    // FileGet accepts either an ID or a name for a section. Do not
    // offer a file if that request could reach two sections.
    if local_first
        && let Some(s) = &r.section
        && first_match(i.sections.iter().filter(|x| x.id == *s || x.title.eq_ignore_ascii_case(s)), true)?.is_none()
    {
        return Ok(None);
    }
    let in_section = |id: &str| match &r.section {
        None => true,
        Some(s) => i.sections.iter().any(|x| x.id == id && (x.id == *s || x.title.eq_ignore_ascii_case(s))),
    };
    let files = || i.document.iter().filter(|_| r.section.is_none()).chain(i.files.iter().filter(|f| in_section(&f.section_id)).map(|f| &f.attributes));
    if let Some(f) = first_match(files().filter(|f| f.id == r.field), local_first)? {
        return Ok(Some(f));
    }
    if let Some(f) = first_match(files().filter(|f| f.name == r.field), local_first)? {
        return Ok(Some(f));
    }
    first_match(files().filter(|f| f.name.eq_ignore_ascii_case(&r.field)), local_first)
}

/// The file an `op://` reference names, `(its id, its name)`: one of the
/// item's attachments (in the section it names, if it names one), or a
/// Document item's file, by ID, else by name.
pub fn attachment(data: &Data, text: &str) -> Result<(String, String), String> {
    let r = reference::validate(text).map_err(|e| e.to_string())?;
    let e = item(data, Some(&r.vault), &r.item)?;
    let i = &e.item;
    let found = named_file(i, &r, false).map_err(LookupError::message)?;
    found.map(|f| (f.id.clone(), f.name.clone())).ok_or_else(|| format!("{text}: no field or file \"{}\" in item \"{}\"", r.field, i.title))
}

/// The value an `op://` reference names.
pub fn resolve(data: &Data, text: &str) -> Result<String, String> {
    let r = reference::validate(text).map_err(|e| e.to_string())?;
    let e = item(data, Some(&r.vault), &r.item)?;
    field_value(&e.item, text, &r, false).map_err(LookupError::message)
}

fn local_value(data: &Data, text: &str) -> Result<Value, LookupError> {
    let r = reference::validate(text).map_err(|e| e.to_string())?;
    if r.openssh && !matches!(r.attribute, None | Some(reference::Attribute::Value)) {
        return Err(format!("{text}: ssh-format requires the value of an SSH key").into());
    }
    let i = &lookup_item(data, Some(&r.vault), &r.item, false, true)?.item;
    // FileGet takes an explicit content request even when a field has
    // the same name. Otherwise a field, including an empty one, wins.
    let content = r.attribute == Some(reference::Attribute::Content);
    if content && named_file(i, &r, true)?.is_some() {
        return Ok(json!({"attachment": true}));
    }
    match field_value(i, text, &r, true) {
        Ok(value) => Ok(Value::String(value)),
        Err(LookupError::Missing(_)) if !content && named_file(i, &r, true)?.is_some() => {
            if r.attribute.is_some() || r.openssh {
                return Err(format!("{text}: the requested format requires a field").into());
            }
            Ok(json!({"attachment": true}))
        }
        Err(e) => Err(e),
    }
}

/// A key that could not be read is a local failure. Trying the
/// connected desktop in that case could return a different key.
fn local_derived(i: &Item, name: &str, in_section: impl Fn(&ItemField) -> bool) -> Result<Option<ItemField>, LookupError> {
    use crate::agent::{FINGERPRINT, KEY_TYPE, PUBLIC_KEY};
    if !matches!(name, PUBLIC_KEY | FINGERPRINT | KEY_TYPE) && !["public key", "fingerprint", "key type"].iter().any(|label| label.eq_ignore_ascii_case(name)) {
        return Ok(None);
    }
    let keys = i.fields.iter().filter(|f| f.field_type == ItemFieldType::SshKey && in_section(f));
    let Some(key) = first_match(keys, true)? else { return Ok(None) };
    let derived = crate::agent::derived(&key.value).ok_or_else(|| LookupError::Failed("could not read the item's SSH key".into()))?;
    Ok(crate::agent::derived_fields(i, key, &derived).into_iter().find(|f| f.id == name || f.title.eq_ignore_ascii_case(name)))
}

fn field_value(i: &Item, text: &str, r: &reference::SecretReference, local_first: bool) -> Result<String, LookupError> {
    // The notes aren't a field in Passwords.
    if r.section.is_none() && (r.field == "notesPlain" || r.field.eq_ignore_ascii_case("notes")) {
        if local_first && (r.openssh || !matches!(r.attribute, None | Some(reference::Attribute::Value))) {
            return Err(format!("{text}: the requested format requires a field").into());
        }
        return Ok(i.notes.clone());
    }
    let sections: Option<Vec<&str>> = match &r.section {
        Some(s) => {
            let by_id: Vec<&str> = i.sections.iter().filter(|x| x.id == *s).map(|x| x.id.as_str()).collect();
            let found = if by_id.is_empty() { i.sections.iter().filter(|x| x.title.eq_ignore_ascii_case(s)).map(|x| x.id.as_str()).collect() } else { by_id };
            if found.is_empty() {
                return Err(LookupError::Missing(format!("{text}: no section \"{s}\" in item \"{}\"", i.title)));
            }
            if local_first && found.len() > 1 {
                return Err(format!("{text}: more than one section matches. Use its ID.").into());
            }
            Some(found)
        }
        None => None,
    };
    let in_section = |f: &ItemField| sections.as_ref().is_none_or(|ids| f.section_id.as_deref().is_some_and(|id| ids.contains(&id)));
    let candidates = || i.fields.iter().filter(|f| in_section(f));
    let stored = match first_match(candidates().filter(|f| f.id == r.field), local_first)? {
        Some(f) => Some(f),
        None => first_match(candidates().filter(|f| f.title.eq_ignore_ascii_case(&r.field)), local_first)?,
    };
    let derived;
    let field = if let Some(field) = stored {
        field
    } else {
        derived = if local_first { local_derived(i, &r.field, in_section)? } else { crate::agent::derived_field(i, &r.field).filter(in_section) };
        derived.as_ref().ok_or_else(|| LookupError::Missing(format!("{text}: no field \"{}\" in item \"{}\"", r.field, i.title)))?
    };
    // An SSH key in OpenSSH's own format, as `ssh` and `ssh-add` read it
    // (1Password keeps keys as PKCS#8, which OpenSSH reads for RSA alone).
    if r.openssh {
        if field.field_type != ItemFieldType::SshKey {
            return Err(format!("{text}: ssh-format is only for an SSH key's private key").into());
        }
        return openssh(&field.value).map_err(|e| LookupError::Failed(format!("{text}: {e}")));
    }
    Ok(match r.attribute {
        Some(reference::Attribute::Otp) => Totp::parse(&field.value).map_err(|e| format!("{text}: {e}"))?.now().0,
        Some(reference::Attribute::Type) => field_type(field.field_type).to_string(),
        Some(reference::Attribute::Id) => field.id.clone(),
        Some(reference::Attribute::Label) => field.title.clone(),
        Some(reference::Attribute::Purpose) => match (field.section_id.is_none(), field.id.as_str()) {
            (true, "username") => "USERNAME".into(),
            (true, "password") => "PASSWORD".into(),
            _ => String::new(),
        },
        Some(reference::Attribute::Content) => return Err(format!("{text}: names a file, which only op read gives").into()),
        Some(reference::Attribute::Value) | None => field.value.clone(),
    })
}

/// Answer `query` from the store (everything but accounts and signing in).
pub fn answer(data: &Data, query: &CliQuery) -> Response {
    let result = match query {
        CliQuery::Vaults => Ok(Value::Array(data.vaults.iter().map(|v| json!({ "id": v.id, "name": v.title, "content_version": v.content_version })).collect())),
        CliQuery::Items { vault: v, include_archive } => (|| {
            let only = match v {
                Some(v) => Some(vault(data, v)?.id.clone()),
                None => None,
            };
            let mut list: Vec<&Entry> = data
                .entries
                .iter()
                .filter(|e| e.state == ItemState::Active || (*include_archive && e.state == ItemState::Archived))
                .filter(|e| only.as_ref().is_none_or(|v| &e.item.vault_id == v))
                .collect();
            list.sort_by_key(|e| std::cmp::Reverse(e.item.updated_at));
            Ok(Value::Array(list.into_iter().map(|e| overview(data, e)).collect()))
        })(),
        CliQuery::Item { vault: v, item: key, include_archive } => item_in(data, v.as_deref(), key, *include_archive).map(|e| full(data, e)),
        CliQuery::Resolve { references, local_first } => references
            .iter()
            .map(|text| {
                if !*local_first {
                    return resolve(data, text).map(Value::String);
                }
                match local_value(data, text) {
                    Ok(value) => Ok(value),
                    Err(LookupError::Missing(_)) => Ok(Value::Null),
                    Err(LookupError::Failed(why)) => Err(why),
                }
            })
            .collect::<Result<Vec<_>, _>>()
            .map(Value::Array),
        CliQuery::Template { category: Some(c) } => crate::cli_write::category_named(c).map(crate::cli_write::template),
        CliQuery::Template { category: None } => Ok(crate::cli_write::templates()),
        CliQuery::Documents { vault, include_archive } => crate::cli_write::documents(data, vault.as_deref(), *include_archive),
        // (Changes, and a document's file, are the store's: `store::cli`.)
        CliQuery::Accounts
        | CliQuery::Signin
        | CliQuery::Create { .. }
        | CliQuery::Edit { .. }
        | CliQuery::Delete { .. }
        | CliQuery::Move { .. }
        | CliQuery::Unarchive { .. }
        | CliQuery::DocumentGet { .. }
        | CliQuery::FileGet { .. } => Err("unexpected".into()),
    };
    match result {
        Ok(json) => Response::Cli { json },
        Err(message) => Response::Error { message },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use onepassword::{ItemSection, VaultType, Website};

    fn data() -> Data {
        let now = chrono::Utc::now();
        let vault = VaultOverview {
            id: "v1".into(),
            title: "Developers".into(),
            description: String::new(),
            vault_type: VaultType::UserCreated,
            active_item_count: 1,
            content_version: 3,
            attribute_version: 1,
            created_at: now,
            updated_at: now,
        };
        let item = Item {
            id: "i1".into(),
            title: "App Env".into(),
            category: ItemCategory::Login,
            vault_id: "v1".into(),
            fields: vec![
                ItemField::new("username", "username", ItemFieldType::Text, "me"),
                ItemField::new("password", "password", ItemFieldType::Concealed, "hunter2"),
                ItemField::new("f1", "OPENAI_API_KEY", ItemFieldType::Concealed, "sk-1").in_section("s1"),
                ItemField::new("f2", "OPENAI_API_KEY", ItemFieldType::Concealed, "sk-2").in_section("s2"),
                ItemField::new("otp", "one-time password", ItemFieldType::Totp, "JBSWY3DPEHPK3PXP"),
            ],
            sections: vec![ItemSection { id: "s1".into(), title: "ai".into() }, ItemSection { id: "s2".into(), title: "old".into() }],
            notes: "a note".into(),
            tags: vec![],
            websites: vec![Website { url: "https://example.com".into(), label: "website".into(), autofill_behavior: onepassword::AutofillBehavior::AnywhereOnWebsite }],
            version: 2,
            files: vec![],
            document: None,
            created_at: now,
            updated_at: now,
        };
        let mut data = Data::default();
        data.vaults.push(vault);
        data.entries.push(Entry { item, state: ItemState::Active, remote: None, dirty: false, rev: 1, added: None });
        data
    }

    #[test]
    fn an_old_private_key_saved_as_text_stays_hidden() {
        let mut d = data();
        let item = &mut d.entries[0].item;
        item.category = ItemCategory::SshKey;
        item.fields = vec![ItemField::new("private_key", "private key", ItemFieldType::Text, "fixture"), ItemField::new("public_key", "public key", ItemFieldType::Text, "public")];
        let fields = &full(&d, &d.entries[0])["fields"];
        assert_eq!(fields[0]["type"], "CONCEALED");
        assert_eq!(fields[0]["value"], "fixture");
        assert_eq!(fields[1]["type"], "STRING");
    }

    /// An SSH key as 1Password's `op` gives it: its public key, fingerprint
    /// and type read by their labels and listed around it, and its
    /// private key in OpenSSH's format when asked (1Password keeps PKCS#8).
    #[test]
    fn an_ssh_keys_fields_as_op_gives_them() {
        use ssh_key::private::{Ed25519Keypair, KeypairData};
        let mut d = data();
        let key = ssh_key::PrivateKey::new(KeypairData::Ed25519(Ed25519Keypair::from_seed(&[7u8; 32])), "").unwrap();
        // (As 1Password keeps it: PKCS#8, the seed after a fixed head.)
        let pkcs8 = {
            use base64::Engine as _;
            let mut der = vec![0x30, 0x2e, 0x02, 0x01, 0x00, 0x30, 0x05, 0x06, 0x03, 0x2b, 0x65, 0x70, 0x04, 0x22, 0x04, 0x20];
            der.extend_from_slice(&[7u8; 32]);
            format!("-----BEGIN PRIVATE KEY-----\n{}\n-----END PRIVATE KEY-----\n", base64::engine::general_purpose::STANDARD.encode(&der))
        };
        let mut item = d.entries[0].item.clone();
        item.id = "i2".into();
        item.title = "Deploy".into();
        item.category = ItemCategory::SshKey;
        item.sections = vec![];
        item.notes = String::new();
        item.fields = vec![ItemField::new("private_key", "private key", ItemFieldType::SshKey, pkcs8.as_str())];
        d.entries.push(Entry { item, state: ItemState::Active, remote: None, dirty: false, rev: 1, added: None });
        let public = key.public_key().to_openssh().unwrap();
        let public = public.trim_end();
        assert_eq!(resolve(&d, "op://Developers/Deploy/public key").unwrap(), public);
        assert_eq!(resolve(&d, "op://Developers/Deploy/fingerprint").unwrap(), key.public_key().fingerprint(ssh_key::HashAlg::Sha256).to_string());
        assert_eq!(resolve(&d, "op://Developers/Deploy/key type").unwrap(), "Ed25519");
        assert_eq!(resolve(&d, "op://Developers/Deploy/private key").unwrap(), pkcs8);
        let openssh = resolve(&d, "op://Developers/Deploy/private key?ssh-format=openssh").unwrap();
        assert!(openssh.starts_with("-----BEGIN OPENSSH PRIVATE KEY-----"), "{openssh}");
        assert_eq!(ssh_key::PrivateKey::from_openssh(&openssh).unwrap().public_key().key_data(), key.public_key().key_data());
        assert!(resolve(&d, "op://Developers/Deploy/fingerprint?ssh-format=openssh").is_err());
        let json = full(&d, &d.entries[1]);
        let labels: Vec<&str> = json["fields"].as_array().unwrap().iter().map(|f| f["label"].as_str().unwrap()).collect();
        assert_eq!(labels, ["public key", "fingerprint", "private key", "key type"]);
        assert_eq!(json["fields"][0]["reference"], "op://Developers/Deploy/public key");
        assert_eq!(json["fields"][2]["ssh_formats"]["openssh"]["reference"], "op://Developers/Deploy/private key?ssh-format=openssh");
        assert_eq!(json["fields"][2]["ssh_formats"]["openssh"]["value"], openssh);
    }

    /// An item's attachments as `op item get` lists them, with their
    /// sections, and found by the reference Armada's Vault import reads
    /// each by (`op read op://VAULT_ID/ITEM_ID/[SECTION_ID/]FILE_ID`).
    /// (Fault: `op item get` listed no file, so an import left every
    /// attachment behind.)
    #[test]
    fn attachments_are_listed_and_found_by_their_reference() {
        use onepassword::{FileAttributes, ItemFile};
        let mut d = data();
        let attached =
            |id: &str, name: &str, size, section: &str| ItemFile { attributes: FileAttributes { id: id.into(), name: name.into(), size }, section_id: section.into(), field_id: String::new() };
        d.entries[0].item.files = vec![attached("fa", "cert.der", 7, "s1"), attached("fb", "cert.der", 9, "s2"), attached("fc", "notes.txt", 0, "")];
        let json = full(&d, &d.entries[0]);
        let files: Vec<(&str, &str, u64, Option<&str>)> =
            json["files"].as_array().unwrap().iter().map(|f| (f["id"].as_str().unwrap(), f["name"].as_str().unwrap(), f["size"].as_u64().unwrap(), f["section"]["label"].as_str())).collect();
        assert_eq!(files, [("fa", "cert.der", 7, Some("ai")), ("fb", "cert.der", 9, Some("old")), ("fc", "notes.txt", 0, None)]);
        assert_eq!(attachment(&d, "op://v1/i1/s2/cert.der").unwrap().0, "fb");
        assert_eq!(attachment(&d, "op://Developers/App Env/ai/cert.der").unwrap().0, "fa");
        assert_eq!(attachment(&d, "op://v1/i1/notes.txt").unwrap().0, "fc");
        assert_eq!(attachment(&d, "op://v1/i1/fb").unwrap().0, "fb");
        assert_eq!(attachment(&d, "op://v1/i1/s2/fb").unwrap().0, "fb");
        assert!(attachment(&d, "op://v1/i1/s1/notes.txt").is_err(), "a file was found outside the section named");
        // (A field is still a field: `op read` asks for a file only where no field has the name.)
        assert!(attachment(&d, "op://v1/i1/password").is_err());
    }

    #[test]
    fn local_first_resolve_marks_only_absent_parts_and_local_files_in_order() {
        use onepassword::{FileAttributes, ItemFile};
        let mut d = data();
        let i = &mut d.entries[0].item;
        i.fields.push(ItemField::new("empty", "Empty", ItemFieldType::Text, ""));
        let file = |id: &str, name: &str| FileAttributes { id: id.into(), name: name.into(), size: 1 };
        i.files.push(ItemFile { attributes: file("fa", "cert.der"), section_id: "s1".into(), field_id: String::new() });
        i.document = Some(file("document", "username"));
        let query = CliQuery::Resolve {
            references: [
                "op://Developers/App Env/username",
                "op://other/i1/username",
                "op://v1/other/username",
                "op://v1/i1/other/username",
                "op://v1/i1/other",
                "op://v1/i1/empty",
                "op://v1/i1/ai/cert.der",
                "op://v1/i1/old/cert.der",
                "op://v1/i1/fa",
                "op://v1/i1/username?attribute=content",
                "op://v1/i1/username",
            ]
            .map(String::from)
            .into(),
            local_first: true,
        };
        let encoded = serde_json::to_value(&query).unwrap();
        assert!(encoded["local_first"] == true && !query.writes());
        let Response::Cli { ref json } = answer(&d, &query) else { panic!("one miss failed the batch") };
        let Some(results) = json.as_array() else { panic!("missing result array") };
        assert_eq!(results.len(), 11);
        assert!(results[0].as_str().is_some_and(|v| !v.is_empty()) && results[0] == results[10]);
        assert!([1, 2, 3, 4, 7].into_iter().all(|n| results[n].is_null()));
        assert!(results[5].as_str() == Some(""));
        assert!([6, 8, 9].into_iter().all(|n| results[n] == json!({"attachment": true})));
    }

    #[test]
    fn local_first_resolve_refuses_ambiguity_and_calculation_errors() {
        use onepassword::{FileAttributes, ItemFile};
        let mut d = data();
        let i = &mut d.entries[0].item;
        i.fields.push(ItemField::new("bad", "Bad", ItemFieldType::Totp, ""));
        i.fields.push(ItemField::new("key", "Key", ItemFieldType::SshKey, "invalid"));
        for id in ["a", "b"] {
            i.files.push(ItemFile { attributes: FileAttributes { id: id.into(), name: "same".into(), size: 0 }, section_id: "s1".into(), field_id: String::new() });
        }
        i.sections.push(ItemSection { id: "s3".into(), title: "old".into() });
        let mut second = d.entries[0].clone();
        second.item.id = "i2".into();
        d.entries.push(second);
        let mut other = d.vaults[0].clone();
        other.id = "v2".into();
        d.vaults.push(other);
        for (n, reference) in [
            "invalid",
            "op://v1/i1/username?attribute=unknown",
            "op://v1/i1/bad?attribute=otp",
            "op://v1/i1/username?ssh-format=openssh",
            "op://v1/i1/key?ssh-format=openssh",
            "op://v1/i1/fingerprint",
            "op://v1/i1/username?attribute=content",
            "op://Developers/i1/username",
            "op://v1/App Env/username",
            "op://v1/i1/OPENAI_API_KEY",
            "op://v1/i1/ai/same",
            "op://v1/i1/old/absent",
        ]
        .into_iter()
        .enumerate()
        {
            let query = CliQuery::Resolve { references: vec!["op://v1/i1/username".into(), reference.into()], local_first: true };
            assert!(matches!(answer(&d, &query), Response::Error { .. }), "case {n} did not stop the batch");
        }
    }

    #[test]
    fn resolve_from_an_older_sender_still_requires_every_reference() {
        let d = data();
        let old = json!({"kind": "resolve", "references": ["op://v1/i1/username"]});
        let query: CliQuery = serde_json::from_value(old.clone()).unwrap();
        assert!(serde_json::to_value(&query).unwrap() == old);
        assert!(matches!(answer(&d, &query), Response::Cli { ref json } if json[0].is_string()));
        let missing = "op://v1/i1/missing";
        let batch = CliQuery::Resolve { references: vec!["op://v1/i1/username".into(), missing.into()], local_first: false };
        assert!(matches!(answer(&d, &batch), Response::Error { ref message } if message == "op://v1/i1/missing: no field \"missing\" in item \"App Env\""));
    }

    #[test]
    fn copy_reference_resolves_back() {
        // Every field's reference (Passwords' Copy Reference) is one `op
        // read` takes, back to the field's own value.
        let d = data();
        let e = &d.entries[0];
        let vault = vault_name(&d, &e.item.vault_id);
        for f in e.item.fields.iter().filter(|f| !f.value.is_empty()) {
            let r = reference(&vault, &e.item, f);
            assert_eq!(resolve(&d, &r).as_deref(), Ok(f.value.as_str()), "{r}");
        }
        // With no field named: the password.
        assert_eq!(main_field(&e.item).map(|f| f.id.as_str()), Some("password"));
        assert_eq!(reference(&vault, &e.item, main_field(&e.item).unwrap()), "op://Developers/App Env/password");
    }

    #[test]
    fn references() {
        let d = data();
        assert_eq!(resolve(&d, "op://Developers/App Env/password").unwrap(), "hunter2");
        assert_eq!(resolve(&d, "op://developers/app env/username").unwrap(), "me");
        assert_eq!(resolve(&d, "op://Developers/App Env/ai/OPENAI_API_KEY").unwrap(), "sk-1");
        assert_eq!(resolve(&d, "op://v1/i1/s2/f2").unwrap(), "sk-2");
        // Without its section, the label is in two sections: the first.
        assert_eq!(resolve(&d, "op://Developers/App Env/OPENAI_API_KEY").unwrap(), "sk-1");
        // Two sections with one name: both are looked in.
        let mut two = data();
        two.entries[0].item.sections[1].title = "ai".into();
        two.entries[0].item.fields[2].section_id = Some("s2".into());
        two.entries[0].item.fields[2].title = "OTHER".into();
        assert_eq!(resolve(&two, "op://Developers/App Env/ai/OPENAI_API_KEY").unwrap(), "sk-2");
        assert_eq!(resolve(&two, "op://Developers/App Env/ai/OTHER").unwrap(), "sk-1");
        assert!(resolve(&d, "op://Developers/App Env/nope/OPENAI_API_KEY").unwrap_err().contains("no section"));
        assert_eq!(resolve(&d, "op://Developers/App Env/notesPlain").unwrap(), "a note");
        assert_eq!(resolve(&d, "op://Developers/App Env/password?attribute=type").unwrap(), "CONCEALED");
        assert_eq!(resolve(&d, "op://Developers/App Env/one-time password?attribute=otp").unwrap().len(), 6);
        assert!(resolve(&d, "op://Nope/App Env/password").unwrap_err().contains("isn't a vault"));
        assert!(resolve(&d, "op://Developers/App Env/nothing").unwrap_err().contains("no field"));
    }

    #[test]
    fn item_json() {
        let d = data();
        let v = full(&d, &d.entries[0]);
        assert_eq!(v["category"], "LOGIN");
        assert_eq!(v["vault"]["name"], "Developers");
        assert_eq!(v["additional_information"], "me");
        assert_eq!(v["urls"][0]["primary"], true);
        let fields = v["fields"].as_array().unwrap();
        assert_eq!(fields[1]["purpose"], "PASSWORD");
        assert_eq!(fields[2]["reference"], "op://Developers/App Env/ai/OPENAI_API_KEY");
        assert_eq!(fields[2]["section"]["label"], "ai");
        assert_eq!(fields[4]["type"], "OTP");
        assert!(fields[4]["totp"].as_str().is_some());
        assert_eq!(fields.last().unwrap()["purpose"], "NOTES");
        let r = answer(&d, &CliQuery::Items { vault: Some("developers".into()), include_archive: false });
        let Response::Cli { json } = &r else { panic!() };
        assert_eq!(json[0]["id"], "i1");
        assert!(json[0].get("fields").is_none());
    }

    #[test]
    fn sessions() {
        let me = session_of(std::process::id() as i32).unwrap();
        let Session::Terminal { sid, tty } = me else { panic!("{me:?}") };
        let mut g = Grants::default();
        assert!(!g.check(me));
        g.allow(me);
        assert!(g.check(me));
        assert!(!g.check(Session::Terminal { sid: sid + 1, tty }));
        g.clear();
        assert!(!g.check(me));
    }

    #[test]
    fn reading_and_writing_expire_independently() {
        let session = Session::Terminal { sid: 42, tty: 7 };
        let mut grants = Grants::default();
        let now = Instant::now();
        for expired in [(now - IDLE, now - IDLE), (now - MOST, now)] {
            grants.writes.insert(session, expired);
            grants.allow(session);
            assert!(grants.check(session));
            assert!(!grants.check_writes(session), "a read approval revived expired writes");

            grants.allowed.insert(session, expired);
            grants.allow_writes(session);
            assert!(grants.check_writes(session));
            assert!(!grants.check(session), "a write approval revived expired reads and signing");
        }
        grants.allow(session);
        assert!(grants.check_writes(session) && grants.check(session));
        grants.clear();
        assert!(!grants.check(session) && !grants.check_writes(session));
    }
}

#[cfg(test)]
mod host_tests {
    use super::*;

    /// A host is allowed and forgotten as a terminal session is, by its
    /// address and key: the same host is the same session, another host
    /// another.
    #[test]
    fn a_host_is_a_session_of_its_own() {
        let host = |address: &str, key: &str| Session::of_host(&SshOrigin { host: "build".into(), address: address.into(), terminal: None, key: Some(key.into()) });
        let build = host("you@build.example", "ssh-ed25519 AAAA");
        assert_eq!(build, host("you@build.example", "ssh-ed25519 AAAA"));
        let others = [host("you@staging.example", "ssh-ed25519 AAAA"), host("root@build.example", "ssh-ed25519 AAAA"), host("you@build.example", "ssh-ed25519 BBBB"), host("you@build.example", "")];
        let mut grants = Grants::default();
        assert!(!grants.check(build));
        grants.allow(build);
        assert!(grants.check(build) && others.into_iter().all(|other| !grants.check(other)));
        grants.clear();
        assert!(!grants.check(build), "locking ends a host's leave as it ends a terminal's");
    }
}
