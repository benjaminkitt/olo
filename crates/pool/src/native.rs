//! The pool keeps a native sign-in in its original form. Only the program
//! that wrote it can renew it. Never derive Debug for a record or include
//! the input or a parser error in a reply.
use super::{Document, LOCAL, Mode};
use crate::{gateway::Shared, model::Provider, store::Store, upstream::jwt_claims};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};
use zeroize::{Zeroize, Zeroizing};

#[derive(Debug, PartialEq)]
pub(crate) enum Failure {
    /// A run's file changed while a check held it: which one, on the
    /// socket. agy's unified file is `auth_unified`, which an older daemon
    /// doesn't know, so it shows a plain conflict, never the older file.
    Repair(&'static str),
    Invalid,
    /// No sign-in where its program keeps it.
    Missing,
    /// The files don't say whose sign-in they hold.
    Unnamed,
    /// The files name different accounts or organizations.
    Mixed,
    /// An API key, or an account of a kind the pool doesn't take.
    OtherKind,
    Stale,
    Duplicate,
    SharedRefresh,
    Busy,
    Temporary,
    Store,
}

use Failure::{Duplicate, Invalid, Missing, Mixed, OtherKind, SharedRefresh, Stale, Unnamed};

impl Failure {
    /// Whether the files hold no sign-in that the pool can save. Add Account
    /// tells the person which of these it is. To a run they are all the same.
    pub(super) fn unusable(&self) -> bool {
        matches!(self, Invalid | Missing | Unnamed | Mixed | OtherKind)
    }

    /// Whether the same request can go through later with the same files.
    pub(super) fn passing(&self) -> bool {
        matches!(self, Self::Busy | Self::Temporary | Self::Store)
    }
}

type Result<T> = std::result::Result<T, Failure>;

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Accounts {
    pub(super) active: String,
    #[serde(default)]
    order: Vec<String>,
    records: BTreeMap<String, Record>,
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    disabled: BTreeSet<String>,
}

#[derive(Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub(crate) struct Record {
    pub revision: u64,
    // The revision at which the person signed in. Renewals keep this number.
    #[serde(default)]
    sign_in: u64,
    operation: String,
    pub auth: Value,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub metadata: Option<Value>,
    // Antigravity only: the sign-in belongs in agy's unified slot, which
    // agy reads while its marker exists. A record an older build saved has
    // no field and is in the legacy slot. A legacy record is written as
    // before, so older builds read it; they refuse a unified one.
    #[serde(default, skip_serializing_if = "is_false")]
    pub unified: bool,
}

fn is_false(b: &bool) -> bool {
    !*b
}

// A watcher waits with only an operation ID and a revision. Clear the
// sign-in strings as soon as each read or save finishes.
pub(super) fn wipe(v: &mut Value) {
    match v {
        Value::String(s) => s.zeroize(),
        Value::Object(fields) => fields.values_mut().for_each(wipe),
        Value::Array(items) => items.iter_mut().for_each(wipe),
        _ => {}
    }
}

impl Drop for Record {
    fn drop(&mut self) {
        wipe(&mut self.auth);
        if let Some(profile) = &mut self.metadata {
            wipe(profile);
        }
    }
}

// Derive identity from the saved files so a second copy cannot disagree.
// (Codex itself makes a new `login_owner_id` at each sign-in and keeps it
// when it renews. It tells two sign-ins apart, never two accounts.)
#[derive(PartialEq)]
enum Identity<'a> {
    Codex { workspace: &'a str, user: String },
    Claude { account: &'a str, org: &'a str },
    Agy { method: &'a str, email: &'a str },
}

fn text(v: &Value) -> Result<&str> {
    v.as_str().filter(|s| !s.is_empty() && s.trim() == *s).ok_or(Invalid)
}

fn require(ok: bool) -> Result<()> {
    if ok { Ok(()) } else { Err(Invalid) }
}

// What a sign-in calls its account: an ID or an address.
fn named<'a>(v: &'a Value, key: &str) -> Result<&'a str> {
    text(&v[key]).map_err(|_| Unnamed)
}

fn same(a: &str, b: &str) -> Result<()> {
    if a == b { Ok(()) } else { Err(Mixed) }
}

fn timestamp(v: &Value) -> Result<()> {
    require(chrono::DateTime::parse_from_rfc3339(text(v)?).is_ok())
}

// Both files live under CLAUDE_CONFIG_DIR. A sign-in writes its account and
// organization in each, and nothing else ties the tokens to the profile, so
// both must name the same two. Only that account and organization travel
// with the credentials. The rest of the profile belongs to the folder where
// the person signed in.
fn claude_profile(oauth: &Value, profile: &Value) -> Result<Value> {
    let (account, org) = (named(oauth, "accountUuid")?, named(oauth, "organizationUuid")?);
    let user = &profile["oauthAccount"];
    same(named(user, "accountUuid")?, account)?;
    same(named(user, "organizationUuid")?, org)?;
    let email = named(user, "emailAddress")?;
    let mut kept = json!({"oauthAccount": user});
    // Claude Code can also list accounts it has met. A sign-in writes no such
    // list. An organization in it is a name or, in records that older builds
    // saved, an object. The list proves nothing about the tokens, so an entry
    // that is missing or disagrees stays out and refuses nothing.
    let known = &profile["knownAccounts"][account];
    let organization = &known["organizations"][org];
    let ours = organization.is_string() || organization.is_object() && organization.get("organizationUuid").is_none_or(|id| id == org);
    if ours && known["emailAddress"] == email {
        kept["knownAccounts"] = json!({(account): {"emailAddress": email, "organizations": {(org): organization}}});
    }
    Ok(kept)
}

impl Record {
    pub(super) fn files(p: Provider, auth: Value, metadata: Option<Value>, unified: bool) -> Result<Self> {
        require(!unified || p == Provider::Antigravity)?;
        let mut record = Record { revision: 0, sign_in: 0, operation: String::new(), auth, metadata, unified };
        if p == Provider::Claude {
            let profile = record.metadata.as_mut().ok_or(Unnamed)?;
            let oauth = &record.auth["claudeAiOauth"];
            if oauth.is_null() {
                // (A Console sign-in leaves this file empty and an API key in
                // the profile.)
                return Err(if profile["primaryApiKey"].is_string() { OtherKind } else { Missing });
            }
            let filtered = claude_profile(oauth, profile)?;
            wipe(profile);
            *profile = filtered;
            let fields = record.auth.as_object_mut().ok_or(Invalid)?;
            let oauth = fields.remove("claudeAiOauth").ok_or(Invalid)?;
            wipe(&mut record.auth);
            record.auth = Value::Object(serde_json::Map::from_iter([("claudeAiOauth".into(), oauth)]));
        }
        Ok(record)
    }

    pub(super) fn saved_by(&self, operation: &str) -> bool {
        self.operation == operation
    }

    /// Whether `other` holds the same files: the sign-in, the profile and
    /// the slot. (A revision or a receipt is not a file.)
    pub(super) fn same_files(&self, other: &Record) -> bool {
        self.auth == other.auth && self.metadata == other.metadata && self.unified == other.unified
    }

    /// Claude Code empties both tokens in its file when its provider refuses to renew
    /// them. (Codex and Antigravity leave theirs as they were.)
    pub(super) fn signed_out(&self) -> bool {
        let tokens = &self.auth["claudeAiOauth"];
        tokens["accessToken"] == "" && tokens["refreshToken"] == ""
    }

    pub(super) fn signed_in_after(&self, revision: u64) -> bool {
        self.sign_in > revision
    }

    fn identity(&self, p: Provider) -> Result<Identity<'_>> {
        require(!self.unified || p == Provider::Antigravity)?;
        let a = &self.auth;
        match p {
            Provider::Codex => {
                if a["auth_mode"].as_str().is_some_and(|mode| mode != "chatgpt") || a["tokens"].is_null() && a["OPENAI_API_KEY"].is_string() {
                    return Err(OtherKind);
                }
                require(self.metadata.is_none() && a["auth_mode"] == "chatgpt" && a.get("OPENAI_API_KEY") == Some(&Value::Null))?;
                require(a.as_object().ok_or(Invalid)?.keys().all(|k| matches!(k.as_str(), "auth_mode" | "OPENAI_API_KEY" | "last_refresh" | "tokens")))?;
                timestamp(&a["last_refresh"])?;
                let tokens = &a["tokens"];
                let workspace = named(tokens, "account_id")?;
                text(&tokens["login_owner_id"])?;
                let provenance = &tokens["oauth_provenance"];
                let issuer = text(&provenance["issuer"])?;
                let client = text(&provenance["client_id"])?;
                let claims = jwt_claims(text(&tokens["id_token"])?).ok_or(Invalid)?;
                let key = "https://api.openai.com/auth";
                let user = named(&claims[key], "chatgpt_user_id")?;
                let email = named(&claims, "email")?;
                same(named(&claims[key], "chatgpt_account_id")?, workspace)?;
                // Local claims can reveal a mixed pair. They are not proof
                // that the provider accepts either token.
                let access = jwt_claims(text(&tokens["access_token"])?);
                for c in std::iter::once(&claims).chain(access.as_ref()) {
                    let whose = &c[key];
                    let sign_in = [(c.get("iss"), issuer), (c.get("client_id"), client), (c.get("email"), email)];
                    let account = [(whose.get("chatgpt_user_id"), user), (whose.get("chatgpt_account_id"), workspace)];
                    if sign_in.into_iter().chain(account).any(|(claim, expected)| claim.is_some_and(|claim| claim != expected)) {
                        return Err(Mixed);
                    }
                }
                Ok(Identity::Codex { workspace, user: user.to_owned() })
            }
            Provider::Claude => {
                let o = &a["claudeAiOauth"];
                let profile = self.metadata.as_ref().ok_or(Invalid)?;
                require(a.as_object().is_some_and(|m| m.len() == 1) && claude_profile(o, profile)? == *profile)?;
                text(&o["accessToken"])?;
                require(o["expiresAt"].is_u64() && o["scopes"].is_array())?;
                Ok(Identity::Claude { account: text(&o["accountUuid"])?, org: text(&o["organizationUuid"])? })
            }
            Provider::Antigravity => {
                let method = text(&a["auth_method"])?;
                if method != "consumer" {
                    return Err(OtherKind);
                }
                let email = named(a, "id_token_email")?;
                let token = &a["token"];
                require(self.metadata.is_none() && token["token_type"] == "Bearer")?;
                text(&token["access_token"])?;
                timestamp(&token["expiry"])?;
                for id in [a.get("id_token"), token.get("id_token")].into_iter().flatten() {
                    same(named(&jwt_claims(text(id)?).ok_or(Invalid)?, "email")?, email)?;
                }
                Ok(Identity::Agy { method, email })
            }
        }
    }

    fn label(&self, p: Provider) -> Option<String> {
        let claims;
        let value = match p {
            Provider::Codex => {
                claims = jwt_claims(self.auth["tokens"]["id_token"].as_str()?)?;
                &claims["email"]
            }
            Provider::Claude => &self.metadata.as_ref()?["oauthAccount"]["emailAddress"],
            Provider::Antigravity => &self.auth["id_token_email"],
        };
        value.as_str().filter(|s| s.len() <= 254 && s.contains('@')
            && !s.chars().any(|c| c.is_control() || c.is_whitespace())).map(str::to_owned)
    }

    fn refresh(&self, p: Provider) -> Result<&str> {
        text(match p {
            Provider::Codex => &self.auth["tokens"]["refresh_token"],
            Provider::Claude => &self.auth["claudeAiOauth"]["refreshToken"],
            Provider::Antigravity => &self.auth["token"]["refresh_token"],
        })
    }
}

pub(super) fn valid_id(id: &str) -> bool {
    id.len() == 16 && id.bytes().all(|b| b.is_ascii_hexdigit())
}

impl Accounts {
    pub(super) fn decode(p: Provider, value: Value) -> Result<Self> {
        let legacy = value.get("order").is_none();
        let mut saved: Self = serde_json::from_value(value).map_err(|_| Invalid)?;
        require(saved.records.contains_key(&saved.active) && !saved.disabled.contains(&saved.active)
            && saved.disabled.iter().all(|id| saved.records.contains_key(id)))?;
        if legacy {
            // The previous format kept only the map's key order.
            saved.order = saved.records.keys().cloned().collect();
            for record in saved.records.values_mut() {
                require(record.sign_in == 0)?;
                record.sign_in = record.revision;
            }
        } else {
            let mut ids: Vec<_> = saved.order.iter().collect();
            ids.sort_unstable();
            require(ids.into_iter().eq(saved.records.keys()))?;
        }
        for (id, r) in &saved.records {
            require(valid_id(id) && (1..=r.revision).contains(&r.sign_in) && !r.operation.is_empty())?;
            // (A fault in a saved record says nothing of a new sign-in.)
            r.identity(p).map_err(|_| Invalid)?;
            r.refresh(p)?;
        }
        Ok(saved)
    }
}

/// Only pool code working on an owned folder gets the previous record.
/// The daemon names an account by ID and generation.
#[derive(Clone, Copy)]
pub(crate) struct Account<'a> {
    pub provider: Provider,
    pub generation: u64,
    pub id: &'a str,
}

fn write_error(error: std::io::Error) -> Failure {
    match error.kind() {
        std::io::ErrorKind::Interrupted | std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut => Failure::Temporary,
        _ => Failure::Store,
    }
}

fn store_error(message: String) -> Failure {
    if message == super::BUSY { Failure::Busy } else { Failure::Store }
}

pub(super) enum Save<'a> {
    First,
    Replace(&'a Record),
    Renew(&'a Record),
}

impl Account<'_> {
    fn with_store<T>(&self, pool: &Shared, f: impl FnOnce(&Store, Document, Option<Accounts>) -> Result<T>) -> Result<T> {
        pool.ownership_step(false, |_| Ok(()), |store, ()| Ok(Self::open(store, self.provider, self.generation, false).and_then(|(doc, accounts)| f(store, doc, accounts)))).map_err(store_error)?
    }

    fn open(store: &Store, provider: Provider, generation: u64, switching: bool) -> Result<(Document, Option<Accounts>)> {
        let bytes = store.read_ownership().map_err(|_| Failure::Store)?.ok_or(Stale)?;
        let doc: Document = serde_json::from_slice(&bytes).map_err(|_| Invalid)?;
        let (row, accounts) = doc.program_accounts(provider).map_err(|_| Invalid)?;
        let local = LOCAL.get().ok_or(Stale)?;
        if row.mode != Mode::AccountPool
            || row.pending.is_some()
            || row.generation != generation
            || (!switching && row.switching())
            || local.entries.lock().unwrap()[&provider].program.as_ref() != Ok(&row)
        {
            return Err(Stale);
        }
        Ok((doc, accounts))
    }

    // Only the verified local daemon receives these opaque references.
    pub(crate) fn roster(pool: &Shared, provider: Provider) -> Result<Value> {
        Self::listing(pool, provider, false)
    }

    // Only a versioned private request may include account labels.
    pub(super) fn directory(pool: &Shared, provider: Provider) -> Result<Value> {
        Self::listing(pool, provider, true)
    }

    fn listing(pool: &Shared, provider: Provider, directory: bool) -> Result<Value> {
        let generation = Self::login_generation(provider)?;
        let read = |store: &Store| {
            let (_, native) = Self::open(store, provider, generation, false)?;
            let mut active = None;
            let mut accounts = Vec::new();
            if let Some(saved) = native {
                active = Some(saved.active);
                for id in saved.order {
                    let record = &saved.records[&id];
                    let mut entry = json!({"id":id, "sign_in":record.sign_in, "revision":record.revision});
                    if directory {
                        entry["label"] = json!(record.label(provider));
                        entry["disabled"] = json!(saved.disabled.contains(&id));
                    }
                    accounts.push(entry);
                }
            }
            let mut result = json!({"managed":"ok", "generation":generation, "active":active, "accounts":accounts});
            if directory {
                result["revision"] = json!(super::REVISION);
                result["provider"] = json!(provider);
            }
            Ok(result)
        };
        pool.ownership_step(false, |_| Ok(()), |store, ()| Ok(read(store))).map_err(store_error)?
    }

    pub(super) fn availability(&self, pool: &Shared, version: &Version, enabled: bool) -> Result<()> {
        let _folder = super::Change::lock_change().map_err(store_error)?;
        self.with_store(pool, |store, mut doc, saved| {
            let mut saved = saved.ok_or(Stale)?;
            if self.id != version.id || saved.active == self.id
                || !saved.records.get(self.id).is_some_and(|r| version.matches(r)) {
                return Err(Stale);
            }
            let changed = if enabled {
                saved.disabled.remove(self.id)
            } else {
                saved.disabled.insert(self.id.to_owned())
            };
            if changed {
                let native = &mut doc.programs.get_mut(&self.provider).ok_or(Stale)?["native"];
                if saved.disabled.is_empty() {
                    native.as_object_mut().ok_or(Invalid)?.remove("disabled");
                } else {
                    native["disabled"] = json!(saved.disabled);
                }
                let bytes = Zeroizing::new(serde_json::to_vec(&doc).map_err(|_| Invalid)?);
                store.write_ownership_io(&bytes).map_err(write_error)?;
            } else {
                // A retry can follow a successful rename and failed directory sync.
                std::fs::File::open(olo_xdg::config_dir()).and_then(|dir| dir.sync_all()).map_err(|_| Failure::Store)?;
            }
            Ok(())
        })
    }

    pub fn active(&self, pool: &Shared) -> Result<Record> {
        self.load(pool, true)
    }

    pub(crate) fn read(&self, pool: &Shared) -> Result<Record> {
        self.load(pool, false)
    }

    fn load(&self, pool: &Shared, active_only: bool) -> Result<Record> {
        self.with_store(pool, |_, _, native| {
            let mut saved = native.ok_or(Stale)?;
            if active_only && saved.active != self.id {
                return Err(Stale);
            }
            saved.records.remove(self.id).ok_or(Stale)
        })
    }

    #[cfg(test)]
    pub fn save(&self, pool: &Shared, operation: &str, previous: Option<&Record>, auth: Value, metadata: Option<Value>) -> Result<u64> {
        self.commit(pool, operation, previous.map_or(Save::First, Save::Renew), Record::files(self.provider, auth, metadata, false)?)
    }

    pub(super) fn commit(&self, pool: &Shared, operation: &str, save: Save<'_>, mut new: Record) -> Result<u64> {
        require(valid_id(self.id) && !operation.is_empty())?;
        let previous = match save {
            Save::First => None,
            Save::Replace(old) | Save::Renew(old) => Some(old),
        };
        let revision = previous.map_or(0, |r| r.revision).checked_add(1).ok_or(Stale)?;
        new.revision = revision;
        new.sign_in = match save {
            Save::First | Save::Replace(_) => revision,
            Save::Renew(old) => old.sign_in,
        };
        new.operation = operation.into();
        let _folder = super::Change::lock_change().map_err(store_error)?;
        self.with_store(pool, |store, mut doc, mut current_program| {
            let identity = new.identity(self.provider)?;
            let refresh = new.refresh(self.provider)?;
            if let Some(prior) = previous {
                require(prior.identity(self.provider)? == identity)?;
            }
            let mut accounts = Accounts { active: self.id.to_owned(), order: Vec::new(), records: BTreeMap::new(), disabled: BTreeSet::new() };
            for (&provider, value) in &doc.programs {
                let Some(native) = value.get("native") else { continue };
                let saved = if provider == self.provider { current_program.take().ok_or(Invalid)? } else { Accounts::decode(provider, native.clone())? };
                for (id, other) in &saved.records {
                    if provider == self.provider && id == self.id {
                        continue;
                    }
                    // (Builds up to v2027.01.01 could save one Codex account
                    // twice. Each of the two still renews.)
                    if other.operation == operation || previous.is_none() && other.identity(provider)? == identity {
                        return Err(Duplicate);
                    }
                    if other.refresh(provider)? == refresh {
                        return Err(SharedRefresh);
                    }
                }
                if provider == self.provider {
                    accounts = saved;
                }
            }
            let current = accounts.records.get(self.id);
            if current == Some(&new) {
                // A rename can have succeeded before syncing the directory
                // failed. Confirm durability before acknowledging a retry.
                std::fs::File::open(olo_xdg::config_dir()).and_then(|dir| dir.sync_all()).map_err(|_| Failure::Store)?;
                return Ok(revision);
            }
            if current != previous || current.is_some_and(|r| r.operation == operation) {
                return Err(Stale);
            }
            let proxy = store.read().map_err(|_| Failure::Store)?;
            if pool.uses_refresh(refresh) || proxy.credentials.values().any(|c| c.refresh.as_deref() == Some(refresh)) {
                return Err(SharedRefresh);
            }
            if current.is_none() {
                accounts.order.push(self.id.to_owned());
            }
            // Replacing a sign-in preserves the host's choice to disable this ID.
            accounts.records.insert(self.id.to_owned(), new);
            let native = &mut doc.programs.get_mut(&self.provider).ok_or(Stale)?["native"];
            wipe(native);
            *native = serde_json::to_value(accounts).map_err(|_| Invalid)?;
            let bytes = Zeroizing::new(serde_json::to_vec(&doc).map_err(|_| Invalid)?);
            store.write_ownership_io(&bytes).map_err(write_error)?;
            Ok(revision)
        })
    }
}

/// A confirmation names one record at the revision the person was shown.
/// The program's own files carry the identity. The daemon supplies no name.
pub(super) enum Match {
    New,
    Saved,
    /// The account is here already, with this record.
    Known {
        id: String,
        record: Box<Record>,
        active: bool,
    },
}

impl Account<'_> {
    pub(super) fn login_generation(provider: Provider) -> Result<u64> {
        let local = LOCAL.get().ok_or(Stale)?;
        let entries = local.entries.lock().unwrap();
        let row = entries[&provider].program.as_ref().map_err(|_| Stale)?;
        if row.mode != Mode::AccountPool || row.pending.is_some() || row.switching() {
            return Err(Invalid);
        }
        Ok(row.generation)
    }

    pub(super) fn matches(&self, pool: &Shared, candidate: &Record) -> Result<Match> {
        self.with_store(pool, |_, _, native| {
            let Some(Accounts { active, order, mut records, .. }) = native else { return Ok(Match::New) };
            let identity = candidate.identity(self.provider)?;
            // (An earlier build could have saved this account twice. The
            // active copy answers, or else the one listed first.)
            let mut found = Match::New;
            for id in order {
                let record = records.remove(&id).ok_or(Invalid)?;
                if record.saved_by(self.id) {
                    if !candidate.same_files(&record) {
                        return Err(Stale);
                    }
                    std::fs::File::open(olo_xdg::config_dir()).and_then(|dir| dir.sync_all()).map_err(|_| Failure::Store)?;
                    return Ok(Match::Saved);
                }
                if record.identity(self.provider)? == identity {
                    let active = id == active;
                    if active || matches!(found, Match::New) {
                        found = Match::Known { id, record: Box::new(record), active };
                    }
                    if active {
                        break;
                    }
                }
            }
            Ok(found)
        })
    }
}

// A saved revision identifies one complete set of files. Sign-in alone
// cannot distinguish those files from a later renewal.
#[derive(Clone, Debug, Eq, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Version {
    pub id: String,
    sign_in: u64,
    revision: u64,
}

impl Version {
    fn matches(&self, record: &Record) -> bool {
        self.sign_in == record.sign_in && self.revision == record.revision
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Switch {
    pub provider: Provider,
    pub generation: u64,
    pub operation: String,
    pub(super) from: Version,
    pub(super) to: Version,
}

impl Switch {
    pub(super) fn next(&self) -> Result<u64> {
        require(self.generation > 0 && self.from.id != self.to.id && valid_id(&self.operation) && valid_id(&self.from.id) && valid_id(&self.to.id))?;
        self.generation.checked_add(1).ok_or(Invalid)
    }

    // The caller holds the program lease. Keep the store lock only for
    // this step and its bounded local file checks. Never wait on the daemon here.
    pub(super) fn step<T>(&self, pool: &Shared, apply: impl FnOnce(&mut Option<super::managed::Publication>, &Record, &Record) -> Result<T>) -> Result<T> {
        let next = self.next()?;
        let _folder = super::Change::lock_change().map_err(store_error)?;
        let update = |store: &Store| {
            let provider = self.provider;
            let local = LOCAL.get().ok_or(Stale)?;
            let mut row = local.entries.lock().unwrap()[&provider].program.clone().map_err(|_| Invalid)?;
            let (mut doc, accounts) = Account::open(store, provider, row.generation, true)?;
            let accounts = accounts.ok_or(Stale)?;
            let same = row.selection.as_ref().is_some_and(|s| s.change == *self);
            if !same && (row.switching() || row.generation != self.generation || row.selection.as_ref().is_some_and(|s| s.change.operation == self.operation)) {
                return Err(Stale);
            }
            let outgoing = accounts.records.get(&self.from.id).ok_or(Stale)?;
            let incoming = accounts.records.get(&self.to.id).ok_or(Stale)?;
            if accounts.disabled.contains(&self.to.id) || !self.from.matches(outgoing) || !self.to.matches(incoming) {
                return Err(Stale);
            }
            let previous = row.selection.clone();
            if &accounts.active != if row.generation == next { &self.to.id } else { &self.from.id } {
                return Err(Stale);
            }
            let result = apply(&mut row.selection, outgoing, incoming)?;
            if previous != row.selection {
                let selection = row.selection.as_ref().ok_or(Stale)?;
                if selection.change != *self {
                    return Err(Stale);
                }
                let (generation, active) = if selection.published() { (next, &self.to.id) } else { (self.generation, &self.from.id) };
                row.generation = generation;
                let value = doc.programs.get_mut(&provider).ok_or(Stale)?;
                let mut fields = serde_json::to_value(&row).map_err(|_| Invalid)?;
                fields["native"] = value["native"].take();
                fields["native"]["active"] = json!(active);
                *value = fields;
                let bytes = Zeroizing::new(serde_json::to_vec(&doc).map_err(|_| Invalid)?);
                if store.write_ownership_io(&bytes).is_err() {
                    // A directory sync can fail after rename. Only rely on
                    // the exact attempted or original document on retry.
                    let current = store.read_ownership().map_err(|_| Failure::Store)?.ok_or(Stale)?;
                    if current != bytes {
                        return Err(Failure::Store);
                    }
                    std::fs::File::open(olo_xdg::config_dir()).and_then(|dir| dir.sync_all()).map_err(|_| Failure::Store)?;
                }
                local.entries.lock().unwrap().get_mut(&provider).unwrap().program = Ok(row);
            }
            Ok(result)
        };
        pool.ownership_step(false, |_| Ok(()), |store, ()| Ok(update(store))).map_err(store_error)?
    }
}
