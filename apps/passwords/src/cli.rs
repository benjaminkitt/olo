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

use std::{
    collections::HashMap,
    time::{Duration, Instant},
};

use olo_keychain::{CliQuery, Response};
use onepassword::{Item, ItemCategory, ItemField, ItemFieldType, ItemState, VaultOverview, reference, totp::Totp};
use serde_json::{Value, json};

use crate::vault::{Data, Entry};

/// How long an allowed session may go without asking.
const IDLE: Duration = Duration::from_secs(10 * 60);
/// How long it stays allowed however often it asks.
const MOST: Duration = Duration::from_secs(12 * 60 * 60);

/// A terminal session: the kernel's session id and controlling terminal.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Session {
    pub sid: i32,
    pub tty: u64,
}

impl Session {
    /// Olo's own apps that sign in to hosts by themselves (Rex, the
    /// Token Manager, which keeps its pool on a host in step with no
    /// window and no terminal): one leave for them all, so the pool's
    /// sign-in counts as Rex's own does, whatever session of the
    /// kernel's each happens to be in. (No session of the kernel's has
    /// a number below 1.)
    pub fn of_olo() -> Session {
        Session { sid: -2, tty: 0 }
    }

    /// A host whose terminals ask through Rex (`address`: as Rex
    /// reaches it), allowed and forgotten as a terminal session of this
    /// computer is. (No session of the kernel's has a number below
    /// nothing; the address is the rest of it.)
    pub fn of_host(address: &str) -> Session {
        let hash = address.bytes().fold(0xcbf2_9ce4_8422_2325u64, |hash, byte| (hash ^ u64::from(byte)).wrapping_mul(0x0000_0100_0000_01b3));
        Session { sid: -1, tty: hash }
    }
}

/// The session process `pid` is in (from `/proc/PID/stat`).
pub fn session_of(pid: i32) -> Option<Session> {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    // After the command name (which may hold spaces and parentheses):
    // state, ppid, pgrp, session, tty_nr.
    let rest = &stat[stat.rfind(')')? + 2..];
    let f: Vec<&str> = rest.split_whitespace().collect();
    Some(Session { sid: f.get(3)?.parse().ok()?, tty: f.get(4)?.parse().ok()? })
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

/// The sessions the person has allowed.
#[derive(Default)]
pub struct Grants {
    allowed: HashMap<Session, (Instant, Instant)>,
    /// Sessions whose changes (`op item create`, `edit`, `delete`,
    /// `move`) the person let through until Passwords locks (Allow Until
    /// Locked), as long as they may read too.
    writes: std::collections::HashSet<Session>,
}

impl Grants {
    /// Whether `session` may ask now (and it just did).
    pub fn check(&mut self, session: Session) -> bool {
        let now = Instant::now();
        self.allowed.retain(|_, (since, last)| now - *since < MOST && now - *last < IDLE);
        match self.allowed.get_mut(&session) {
            Some((_, last)) => {
                *last = now;
                true
            }
            None => false,
        }
    }

    pub fn allow(&mut self, session: Session) {
        let now = Instant::now();
        self.allowed.insert(session, (now, now));
    }

    /// Whether `session` may change items now without being asked (and
    /// it just asked).
    pub fn check_writes(&mut self, session: Session) -> bool {
        self.check(session) && self.writes.contains(&session)
    }

    /// `session` may change items until Passwords locks.
    pub fn allow_writes(&mut self, session: Session) {
        self.allow(session);
        self.writes.insert(session);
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

fn find<'a, T>(list: impl Iterator<Item = &'a T> + Clone, key: &str, id: impl Fn(&T) -> &str, name: impl Fn(&T) -> &str) -> Result<&'a T, String>
where
    T: 'a,
{
    if let Some(x) = list.clone().find(|x| id(x) == key) {
        return Ok(x);
    }
    let named: Vec<&T> = list.filter(|x| name(x).eq_ignore_ascii_case(key)).collect();
    match named[..] {
        [x] => Ok(x),
        [] => Err("not found".into()),
        _ => Err("more than one matches; use its ID".into()),
    }
}

pub(crate) fn vault<'a>(data: &'a Data, key: &str) -> Result<&'a VaultOverview, String> {
    find(data.vaults.iter(), key, |v| &v.id, |v| &v.title).map_err(|e| format!("\"{key}\" isn't a vault in this account: {e}"))
}

fn item<'a>(data: &'a Data, vault_key: Option<&str>, key: &str) -> Result<&'a Entry, String> {
    item_in(data, vault_key, key, false)
}

/// An item by its ID or name, in a vault or any, the archived too where
/// asked (`--include-archive`).
pub(crate) fn item_in<'a>(data: &'a Data, vault_key: Option<&str>, key: &str, include_archive: bool) -> Result<&'a Entry, String> {
    let in_vault = match vault_key {
        Some(v) => Some(vault(data, v)?.id.clone()),
        None => None,
    };
    let list =
        data.entries.iter().filter(move |e| e.state == ItemState::Active || include_archive && e.state == ItemState::Archived).filter(move |e| in_vault.as_ref().is_none_or(|v| &e.item.vault_id == v));
    find(list, key, |e| &e.item.id, |e| &e.item.title).map_err(|e| {
        format!(
            "\"{key}\" isn't an item{}: {e}",
            match vault_key {
                Some(v) => format!(" in vault {v}"),
                None => String::new(),
            }
        )
    })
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

/// The file an `op://` reference names, `(its id, its name)`: one of the
/// item's attachments (in the section it names, if it names one), or a
/// Document item's file, by ID, else by name.
pub fn attachment(data: &Data, text: &str) -> Result<(String, String), String> {
    let r = reference::validate(text).map_err(|e| e.to_string())?;
    let e = item(data, Some(&r.vault), &r.item)?;
    let i = &e.item;
    let in_section = |id: &str| match &r.section {
        None => true,
        Some(s) => i.sections.iter().any(|x| x.id == id && (x.id == *s || x.title.eq_ignore_ascii_case(s))),
    };
    let files: Vec<&onepassword::FileAttributes> = i.document.iter().filter(|_| r.section.is_none()).chain(i.files.iter().filter(|f| in_section(&f.section_id)).map(|f| &f.attributes)).collect();
    let found = files.iter().find(|f| f.id == r.field).or_else(|| files.iter().find(|f| f.name == r.field)).or_else(|| files.iter().find(|f| f.name.eq_ignore_ascii_case(&r.field)));
    found.map(|f| (f.id.clone(), f.name.clone())).ok_or_else(|| format!("{text}: no field or file \"{}\" in item \"{}\"", r.field, i.title))
}

/// The value an `op://` reference names.
pub fn resolve(data: &Data, text: &str) -> Result<String, String> {
    let r = reference::validate(text).map_err(|e| e.to_string())?;
    let e = item(data, Some(&r.vault), &r.item)?;
    let i = &e.item;
    let not_found = || format!("{text}: no field \"{}\" in item \"{}\"", r.field, i.title);
    // The notes, which aren't a field in Passwords.
    if r.section.is_none() && (r.field == "notesPlain" || r.field.eq_ignore_ascii_case("notes")) {
        return Ok(i.notes.clone());
    }
    // Sections and fields are taken by ID, else by name; when several
    // share a name, every one is looked in and the first match wins.
    let sections: Option<Vec<&str>> = match &r.section {
        Some(s) => {
            let by_id: Vec<&str> = i.sections.iter().filter(|x| x.id == *s).map(|x| x.id.as_str()).collect();
            let found = if by_id.is_empty() { i.sections.iter().filter(|x| x.title.eq_ignore_ascii_case(s)).map(|x| x.id.as_str()).collect() } else { by_id };
            if found.is_empty() {
                return Err(format!("{text}: no section \"{s}\" in item \"{}\"", i.title));
            }
            Some(found)
        }
        None => None,
    };
    let candidates = || i.fields.iter().filter(|f| sections.as_ref().is_none_or(|ids| f.section_id.as_deref().is_some_and(|id| ids.contains(&id))));
    // (Else one 1Password works out from an SSH key: `public key`,
    // `fingerprint`, `key type`.)
    let derived;
    let field = match candidates().find(|f| f.id == r.field).or_else(|| candidates().find(|f| f.title.eq_ignore_ascii_case(&r.field))) {
        Some(f) => f,
        None => {
            derived = crate::agent::derived_field(i, &r.field).filter(|f| sections.as_ref().is_none_or(|ids| f.section_id.as_deref().is_some_and(|id| ids.contains(&id)))).ok_or_else(not_found)?;
            &derived
        }
    };
    // An SSH key in OpenSSH's own format, as `ssh` and `ssh-add` read it
    // (1Password keeps keys as PKCS#8, which OpenSSH reads for RSA alone).
    if r.openssh {
        if field.field_type != ItemFieldType::SshKey {
            return Err(format!("{text}: ssh-format is only for an SSH key's private key"));
        }
        return openssh(&field.value).map_err(|e| format!("{text}: {e}"));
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
        Some(reference::Attribute::Content) => return Err(format!("{text}: names a file, which only op read gives")),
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
        CliQuery::Resolve { references } => references.iter().map(|r| resolve(data, r).map(Value::String)).collect::<Result<Vec<_>, _>>().map(Value::Array),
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
        data.entries.push(Entry { item, state: ItemState::Active, remote: None, dirty: false, rev: 1 });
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
        d.entries.push(Entry { item, state: ItemState::Active, remote: None, dirty: false, rev: 1 });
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
        let mut g = Grants::default();
        assert!(!g.check(me));
        g.allow(me);
        assert!(g.check(me));
        assert!(!g.check(Session { sid: me.sid + 1, tty: me.tty }));
        g.clear();
        assert!(!g.check(me));
    }
}

#[cfg(test)]
mod host_tests {
    use super::*;

    /// A host is allowed and forgotten as a terminal session is, by its
    /// address: the same host is the same session, another host
    /// another, and none is a session of the kernel's.
    #[test]
    fn a_host_is_a_session_of_its_own() {
        let build = Session::of_host("you@build.example");
        assert_eq!(build, Session::of_host("you@build.example"));
        assert_ne!(build, Session::of_host("you@staging.example"));
        assert_ne!(build, Session::of_host("root@build.example"));
        assert!(build.sid < 0, "no terminal session of this computer has a number below nothing");
        let mut grants = Grants::default();
        assert!(!grants.check(build));
        grants.allow(build);
        assert!(grants.check(build) && !grants.check(Session::of_host("you@staging.example")));
        grants.clear();
        assert!(!grants.check(build), "locking ends a host's leave as it ends a terminal's");
    }
}
