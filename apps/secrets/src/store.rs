//! The store: every collection and item olo-secrets keeps, in
//! `$XDG_CONFIG_HOME/olo/secrets.store`: "OLOS", a format byte, a
//! 24-byte nonce, then the JSON sealed with XChaCha20-Poly1305 (the header
//! as associated data), as Passwords' vault is. Its key is 32 random bytes
//! sealed by the login password beside it (`login_key.rs`), and kept in
//! GNOME Keyring's login keyring too where it was made there
//! (`olo_system::secrets::SECRETS_KEY`); `OLO_SECRETS_KEYFILE` keeps it
//! in a file instead (tests). The session collection is kept in memory
//! only, as GNOME Keyring's is.

use std::{
    collections::{BTreeMap, BTreeSet},
    io::Write as _,
    ops::Bound,
    path::{Path, PathBuf},
};

use chacha20poly1305::{
    XChaCha20Poly1305, XNonce,
    aead::{Aead, KeyInit, Payload},
};
use serde::{Deserialize, Serialize};
use zeroize::Zeroizing;

const MAGIC: &[u8; 4] = b"OLOS";
const FORMAT: u8 = 1;

/// The collection kept in memory only (libsecret's
/// `SECRET_COLLECTION_SESSION`).
pub const SESSION: &str = "session";
/// The collection made first, the `default` alias's.
pub const LOGIN: &str = "login";

/// The `xdg:schema` GNOME Keyring gives an item made without one; Olo's
/// do too, so an item looks the same here as there (and is replaced
/// alike: `put`).
pub const GENERIC: &str = "org.freedesktop.Secret.Generic";

/// What `Store::heal` mended.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Healed {
    /// Collections merged into the login one (a second "Login").
    pub merged: Vec<String>,
    /// Items that were another's copy (the newest of each kept).
    pub duplicates: usize,
    /// Items given GNOME's `xdg:schema`.
    pub schemas: usize,
}

impl Healed {
    pub fn is_empty(&self) -> bool {
        self.merged.is_empty() && self.duplicates == 0 && self.schemas == 0
    }

    pub fn merge(&mut self, later: Healed) {
        self.merged.extend(later.merged);
        self.duplicates += later.duplicates;
        self.schemas += later.schemas;
    }
}

pub fn path() -> PathBuf {
    olo_xdg::config_dir().join("secrets.store")
}

/// Seconds since 1970, as the Secret Service's `Created` and `Modified`.
pub fn now() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs())
}

mod b64 {
    use base64::Engine as _;
    use serde::{Deserialize, Deserializer, Serializer};
    use zeroize::Zeroizing;

    pub fn serialize<S: Serializer>(v: &Zeroizing<Vec<u8>>, s: S) -> Result<S::Ok, S::Error> {
        s.serialize_str(&base64::engine::general_purpose::STANDARD.encode(v.as_slice()))
    }

    pub fn deserialize<'d, D: Deserializer<'d>>(d: D) -> Result<Zeroizing<Vec<u8>>, D::Error> {
        let s = Zeroizing::new(String::deserialize(d)?);
        base64::engine::general_purpose::STANDARD.decode(s.as_bytes()).map(Zeroizing::new).map_err(serde::de::Error::custom)
    }
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "snake_case")]
pub enum LoginProvenance {
    Local,
    Imported,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct Item {
    /// Its number in its collection (its object path's last part).
    pub id: u64,
    pub label: String,
    pub attributes: BTreeMap<String, String>,
    #[serde(with = "b64")]
    pub secret: Zeroizing<Vec<u8>>,
    pub content_type: String,
    pub created: u64,
    pub modified: u64,
    /// Login rows with different schemas can share an import history key.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub login_provenance: Option<LoginProvenance>,
}

impl Item {
    /// Whether it has every one of `wanted` (an empty search: every item).
    pub fn matches(&self, wanted: &BTreeMap<String, String>) -> bool {
        wanted.iter().all(|(k, v)| self.attributes.get(k) == Some(v))
    }

    pub fn same_attributes(&self, other: &Item) -> bool {
        effective_schema(&self.attributes) == effective_schema(&other.attributes) && same_core(&self.attributes, &other.attributes)
    }

    pub fn same_copy(&self, other: &Item) -> bool {
        self.label == other.label && self.same_attributes(other)
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct Collection {
    /// Its object path's last part (`login`).
    pub id: String,
    pub label: String,
    pub created: u64,
    pub modified: u64,
    /// The next item's number.
    pub next: u64,
    pub items: Vec<Item>,
}

impl Collection {
    pub fn new(id: &str, label: &str) -> Collection {
        let t = now();
        Collection { id: id.to_owned(), label: label.to_owned(), created: t, modified: t, next: 1, items: Vec::new() }
    }

    pub fn item(&self, id: u64) -> Option<&Item> {
        self.items.iter().find(|i| i.id == id)
    }

    pub fn item_mut(&mut self, id: u64) -> Option<&mut Item> {
        self.items.iter_mut().find(|i| i.id == id)
    }
}

/// The attributes that say which item it is: all but libsecret's
/// `xdg:schema`, which GNOME Keyring adds to an item that had none once
/// it has read it back from its file.
pub fn core(attributes: &BTreeMap<String, String>) -> BTreeMap<String, String> {
    core_entries(attributes).map(|(k, v)| (k.clone(), v.clone())).collect()
}

fn core_entries(attributes: &BTreeMap<String, String>) -> impl Iterator<Item = (&String, &String)> {
    attributes.iter().filter(|(key, _)| *key != "xdg:schema")
}

pub fn same_core(left: &BTreeMap<String, String>, right: &BTreeMap<String, String>) -> bool {
    core_entries(left).eq(core_entries(right))
}

pub fn effective_schema(attributes: &BTreeMap<String, String>) -> &str {
    attributes.get("xdg:schema").map_or(GENERIC, String::as_str)
}

/// An item's identity across stores (here and GNOME Keyring), for copying
/// one way and back: its collection, label and attributes.
pub fn identity(collection: &str, label: &str, attributes: &BTreeMap<String, String>) -> String {
    format!("{collection}\n{label}\n{}", serde_json::to_string(&core(attributes)).unwrap_or_default())
}

/// A file can hold two items with the same label and different schemas.
/// Older import records, local changes and deletions use [`identity`].
pub fn import_key(collection: &str, item: &Item) -> String {
    let mut attributes = item.attributes.clone();
    attributes.entry("xdg:schema".into()).or_insert_with(|| GENERIC.into());
    format!("{collection}\n{}\n{}", item.label, serde_json::to_string(&attributes).unwrap_or_default())
}

fn recorded(history: &BTreeMap<String, u64>, id: &str, item: &Item, live: Option<&Collection>) -> bool {
    if let Some(time) = history.get(&import_key(id, item)) {
        return *time == item.modified;
    }
    if history.get(&identity(id, &item.label, &item.attributes)) != Some(&item.modified) {
        return false;
    }
    // An older record with no live copy still protects a deletion. If
    // its copy survives, only that schema can claim the old timestamp.
    let mut other_schema = false;
    for row in live.into_iter().flat_map(|c| &c.items) {
        if row.label == item.label && same_core(&row.attributes, &item.attributes) {
            if effective_schema(&row.attributes) == effective_schema(&item.attributes) {
                return true;
            }
            other_schema = true;
        }
    }
    !other_schema
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct Data {
    pub collections: Vec<Collection>,
    /// Alias → collection id (`default` → `login`).
    pub aliases: BTreeMap<String, String>,
    /// GNOME Keyring's items as last copied here: identity → its
    /// `Modified` then (one changed there since is copied again).
    /// Keys without newlines are markers, `source:`, `lossy:` and `split:`
    /// (see `Data::import_ids`, `Data::split` and `Data::repair_ids`); an
    /// identity has at least two.
    pub imported: BTreeMap<String, u64>,
    /// Since when Olo answers for the keyring (None: it doesn't).
    pub serving_since: Option<u64>,
    /// Items made or changed here while serving, and ones deleted (their
    /// identities). An import reads both to tell an item made here from one
    /// it copied (`Data::as_brought`).
    pub changed: BTreeSet<String>,
    pub deleted: BTreeSet<String>,
    /// When GNOME Keyring's items were last copied here.
    pub imported_at: Option<u64>,
}

pub struct Store {
    path: PathBuf,
    key: Zeroizing<[u8; 32]>,
    pub data: Data,
}

/// Whether `alias` can form one component of a D-Bus object path.
pub fn valid_alias(alias: &str) -> bool {
    !alias.is_empty() && alias.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
}

/// Encode the old id byte by byte so distinct file names keep distinct collections.
pub fn stem_hex(bytes: &[u8]) -> String {
    let mut hex = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        use std::fmt::Write;
        write!(hex, "{byte:02x}").unwrap();
    }
    hex
}

/// The bytes `stem_hex` encoded.
fn unhex(hex: &str) -> Option<Vec<u8>> {
    if hex.len() % 2 != 0 {
        return None;
    }
    (0..hex.len()).step_by(2).map(|i| u8::from_str_radix(hex.get(i..i + 2)?, 16).ok()).collect()
}

/// The marker key `source:HEX:ID`: the keyring file whose stem bytes are
/// HEX owns collection ID. Its value is 0 while the file has no collection
/// here, and otherwise the `created` time of the collection it owns (see
/// `claim`).
const SOURCE: &str = "source:";
/// The marker key `lossy:HEX:ID`: an older build stored a collection under
/// the lossy name whose UTF-8 bytes are HEX, and it is kept as ID. Its
/// value is 1 while the files with that lossy name wait to be read again.
const LOSSY: &str = "lossy:";
/// The marker key `split:HEX:ID`: the keyring file whose stem bytes are
/// HEX owned collection ID until it was split off (`Data::split`), so no
/// other file takes that id or its records.
const SPLIT: &str = "split:";

/// The markers of one kind in `imported`, as (hex, id, value).
fn markers<'a>(imported: &'a BTreeMap<String, u64>, kind: &'static str) -> impl Iterator<Item = (&'a str, &'a str, u64)> {
    imported.range::<str, _>((Bound::Included(kind), Bound::Unbounded)).take_while(move |(key, _)| key.starts_with(kind)).filter_map(move |(key, &value)| {
        let (hex, id) = key.strip_prefix(kind)?.split_once(':')?;
        (!key.contains('\n') && valid_alias(id) && id != SESSION).then_some((hex, id, value))
    })
}

/// The collection a record names: the text before its first newline, when
/// a label separator follows.
fn record_collection(key: &str) -> Option<&str> {
    let (collection, rest) = key.split_once('\n')?;
    rest.contains('\n').then_some(collection)
}

/// The keys from `keys` that could be records of collection `id`: the id,
/// a newline, then a label separator.
fn records_of<'a>(keys: impl Iterator<Item = &'a String>, id: &str) -> Vec<String> {
    keys.take_while(|key| key.starts_with(id)).filter(|key| key[id.len()..].strip_prefix('\n').is_some_and(|rest| rest.contains('\n'))).cloned().collect()
}

/// The `source:` marker value that claims `c`: its `created` time, or 1
/// when that time is 0 (0 marks no collection).
fn claim(c: &Collection) -> u64 {
    c.created.max(1)
}

/// `keyring_HEX`, with underscores added until no collection, marker or
/// record holds it.
fn allocate(taken: &BTreeSet<String>, hex: &str) -> String {
    let mut id = format!("keyring_{hex}");
    while taken.contains(&id) {
        id.push('_');
    }
    id
}

impl Data {
    pub fn already_copied(&self, id: &str, item: &Item) -> bool {
        let here = if id.eq_ignore_ascii_case(LOGIN) { LOGIN } else { id };
        recorded(&self.imported, id, item, self.collections.iter().find(|c| c.id == here))
    }

    /// Every id that a collection, a marker or a record holds, and `session`.
    fn taken(&self) -> BTreeSet<String> {
        let mut taken: BTreeSet<String> = self.collections.iter().map(|c| c.id.clone()).collect();
        taken.insert(SESSION.to_owned());
        taken.extend(self.held());
        taken.extend(self.imported.keys().chain(&self.changed).chain(&self.deleted).filter_map(|key| record_collection(key)).map(str::to_owned));
        taken
    }

    /// Every id a marker names.
    fn held(&self) -> impl Iterator<Item = String> + '_ {
        [SOURCE, LOSSY, SPLIT].into_iter().flat_map(|kind| markers(&self.imported, kind)).map(|(_, id, _)| id.to_owned())
    }

    /// The id the keyring file with stem bytes `hex` owns.
    fn owner(&self, hex: &str) -> Option<String> {
        markers(&self.imported, SOURCE).find(|(h, ..)| *h == hex).map(|(_, id, _)| id.to_owned())
    }

    /// An unchanged import has its recorded time and no local change or deletion.
    fn as_brought<'a>(&self, ids: impl Iterator<Item = &'a str>, item: &Item) -> bool {
        let mut found = false;
        for id in ids {
            let key = identity(id, &item.label, &item.attributes);
            if self.changed.contains(&key) || self.deleted.contains(&key) {
                return false;
            }
            found |= recorded(&self.imported, id, item, None);
        }
        found
    }

    /// Whether `item` shows that collection `id` is a file's: unchanged
    /// since import, with no newline in its label, since such a record can
    /// read as another collection's.
    fn proves(&self, id: &str, item: &Item) -> bool {
        !item.label.contains('\n') && self.as_brought(std::iter::once(id), item)
    }

    /// Login imports used the original file name for the record and
    /// the login collection's id for local changes.
    pub fn login_spellings<'a>(&self, names: impl Iterator<Item = &'a str>) -> BTreeSet<String> {
        let mut login: BTreeSet<String> = names.filter(|name| name.eq_ignore_ascii_case(LOGIN)).map(str::to_owned).collect();
        if !login.is_empty() {
            login.insert(LOGIN.to_owned());
            let records = self.imported.keys().chain(&self.changed).chain(&self.deleted);
            login.extend(records.filter_map(|key| record_collection(key)).filter(|id| id.eq_ignore_ascii_case(LOGIN)).map(str::to_owned));
        }
        login
    }

    fn unchanged_login_import(&self, id: &str, spellings: &BTreeSet<String>, item: &Item) -> bool {
        if let Some(provenance) = item.login_provenance {
            return provenance == LoginProvenance::Imported;
        }
        if item.label.contains('\n') {
            return false;
        }
        let here = identity(id, &item.label, &item.attributes);
        if self.deleted.contains(&here) {
            return false;
        }
        if self.changed.contains(&here) {
            // CreateItem without replacement left the import beside a
            // new local row. They share one change record. Only the row
            // explicitly marked local owns it, even if its clock is behind.
            let mut rows = self.collections.iter().filter(|c| c.id == id).flat_map(|c| &c.items);
            if !rows.any(|other| other.login_provenance == Some(LoginProvenance::Local) && other.same_copy(item)) {
                return false;
            }
        }
        if recorded(&self.imported, id, item, None) {
            return true;
        }
        // Some imports recorded the file's spelling even when written to login.
        // A live row with that identity in the legacy collection owns the record.
        id == LOGIN
            && spellings
                .iter()
                .filter(|name| name.as_str() != LOGIN)
                .any(|source| self.as_brought(std::iter::once(source.as_str()), item) && !self.collections.iter().filter(|c| &c.id == source).flat_map(|c| &c.items).any(|other| other.same_copy(item)))
    }

    /// Local login items and deletions reserve their attributes for the
    /// whole scan. A different label can still match the same app lookup.
    pub fn protected_login_attributes(&self, spellings: &BTreeSet<String>) -> BTreeSet<BTreeMap<String, String>> {
        if spellings.is_empty() {
            return BTreeSet::new();
        }
        let local = self
            .collections
            .iter()
            .filter(|c| c.id.eq_ignore_ascii_case(LOGIN))
            .flat_map(|c| c.items.iter().filter(|item| !self.unchanged_login_import(&c.id, spellings, item)).map(|item| core(&item.attributes)));
        let deleted = self.deleted.iter().filter_map(|record| {
            let (id, rest) = record.split_once('\n')?;
            if !spellings.contains(id) {
                return None;
            }
            // The label can contain newlines. The final field is JSON.
            let (_, attributes) = rest.rsplit_once('\n')?;
            serde_json::from_str(attributes).ok()
        });
        local.chain(deleted).collect()
    }

    /// An item copied into collection `id` by an import: a deletion here of
    /// an item with its identity is no longer pending.
    pub fn copied(&mut self, id: &str, item: &Item) {
        self.deleted.remove(&identity(id, &item.label, &item.attributes));
    }

    /// Whether the live collection `c` at the id owned by file `hex` is still
    /// the file's, so writing `incoming` there overwrites nothing made or
    /// changed here. An older build may have deleted the file's collection
    /// and made a local one at its id. Any item added or changed here is at
    /// risk from an incoming item with matching attributes, whatever the
    /// labels, since `heal` keeps one item per attribute set.
    fn still_owns<'a>(&self, hex: &str, c: &Collection, mut incoming: impl Iterator<Item = &'a Item>) -> bool {
        if self.imported.get(&format!("{SOURCE}{hex}:{}", c.id)) != Some(&claim(c)) {
            return false;
        }
        let local: Vec<_> = c.items.iter().filter(|i| !self.as_brought(std::iter::once(c.id.as_str()), i)).map(|i| core(&i.attributes)).collect();
        local.is_empty() || !incoming.any(|item| local.contains(&core(&item.attributes)))
    }

    /// Copy the records of collection `from` to `to`, keeping any `to`
    /// already has, so an unchanged item deleted here stays deleted.
    fn copy_records(&mut self, from: &str, to: &str) {
        for key in records_of(self.imported.range::<str, _>((Bound::Included(from), Bound::Unbounded)).map(|(key, _)| key), from) {
            let time = self.imported[&key];
            self.imported.entry(format!("{to}{}", &key[from.len()..])).or_insert(time);
        }
    }

    /// A new id for the file `hex`, whose collection at `old` is no longer
    /// its own. The file's records there are copied to the new id.
    fn split(&mut self, hex: &str, old: &str, taken: &BTreeSet<String>) -> String {
        let id = allocate(taken, hex);
        self.copy_records(old, &id);
        self.imported.remove(&format!("{SOURCE}{hex}:{old}"));
        self.imported.insert(format!("{SPLIT}{hex}:{old}"), 0);
        self.imported.insert(format!("{SOURCE}{hex}:{id}"), 0);
        id
    }

    /// Set every unclaimed marker for an id in `ids` to the collection now
    /// at that id. An import calls this for the ids it used.
    pub fn claim<'a>(&mut self, ids: impl IntoIterator<Item = &'a String>) {
        for id in ids {
            let Some(time) = self.collections.iter().find(|c| c.id == *id).map(claim) else { continue };
            self.set_markers(id, |value| value == 0, time);
        }
    }

    /// Set the `source:` markers for collection `id` whose value passes
    /// `which` to `value`.
    fn set_markers(&mut self, id: &str, which: impl Fn(u64) -> bool, value: u64) {
        let keys: Vec<String> = markers(&self.imported, SOURCE).filter(|&(_, m, v)| m == id && which(v)).map(|(hex, m, _)| format!("{SOURCE}{hex}:{m}")).collect();
        for key in keys {
            self.imported.insert(key, value);
        }
    }

    /// One id for each keyring file in `found` (its stem, or a null byte
    /// and the stem in hex when the stem isn't UTF-8), with the items it
    /// brings, each recorded in its marker. Login and its case variants keep
    /// their names and merge into the login collection.
    pub fn import_ids(&mut self, found: &[(&str, &Item)]) -> BTreeMap<String, String> {
        let names: BTreeSet<&str> = found.iter().map(|&(name, _)| name).collect();
        let before = self.taken();
        // Only a record with no newline in its collection or its label
        // names its collection for certain.
        let had: BTreeSet<String> = self.imported.keys().filter(|key| key.matches('\n').count() == 2).filter_map(|key| record_collection(key)).map(str::to_owned).collect();
        let held: BTreeSet<String> = self.held().collect();
        let mut taken = before.clone();
        taken.extend(names.iter().map(|&name| name.to_owned()));
        let mut ids = BTreeMap::new();
        for &name in &names {
            if name.eq_ignore_ascii_case(LOGIN) {
                continue;
            }
            let hex = name.strip_prefix('\0').map_or_else(|| stem_hex(name.as_bytes()), str::to_owned);
            let incoming = || found.iter().filter(move |&&(n, _)| n == name).map(|&(_, item)| item);
            let id = match self.owner(&hex) {
                Some(id) => match self.collections.iter().find(|c| c.id == id) {
                    Some(c) if !self.still_owns(&hex, c, incoming()) => {
                        let new = self.split(&hex, &id, &taken);
                        taken.insert(new.clone());
                        new
                    }
                    Some(_) => id,
                    // The collection the import makes there is claimed anew.
                    None => {
                        self.set_markers(&id, |_| true, 0);
                        id
                    }
                },
                None => {
                    let free = name != SESSION && valid_alias(name) && !held.contains(name);
                    let own = free
                        && match self.collections.iter().find(|c| c.id == name) {
                            // A live collection belongs to the file only while
                            // every item in it is unchanged since import.
                            Some(c) => !c.items.is_empty() && c.items.iter().all(|i| self.proves(name, i)),
                            None => !before.contains(name) || had.contains(name),
                        };
                    let id = if own { name.to_owned() } else { allocate(&taken, &hex) };
                    if free && !own {
                        self.copy_records(name, &id);
                    }
                    taken.insert(id.clone());
                    self.imported.insert(format!("{SOURCE}{hex}:{id}"), 0);
                    id
                }
            };
            ids.insert(name.to_owned(), id);
        }
        ids
    }

    /// The collections kept from a lossy name that the keyring file `name`
    /// (as `import_ids` takes it) could have shared.
    pub fn kept_for(&self, name: &str) -> Vec<String> {
        let lossy = match name.strip_prefix('\0') {
            Some(hex) => unhex(hex).map(|bytes| String::from_utf8_lossy(&bytes).into_owned()),
            None => Some(name.to_owned()),
        };
        markers(&self.imported, LOSSY).filter(|(hex, ..)| unhex(hex).map(|bytes| String::from_utf8_lossy(&bytes).into_owned()) == lossy).map(|(_, id, _)| id.to_owned()).collect()
    }

    /// Whether the files of a collection kept from a lossy name still wait
    /// to be read again.
    pub fn lossy_pending(&self) -> bool {
        markers(&self.imported, LOSSY).any(|(.., value)| value != 0)
    }

    /// After a complete scan of the folder, stop reading again for each kept
    /// collection whose files all opened (`unopened`: the lossy names of the
    /// files that didn't).
    pub fn retire_lossy(&mut self, unopened: &[String]) {
        let done: Vec<String> = markers(&self.imported, LOSSY)
            .filter(|&(hex, _, value)| value != 0 && unhex(hex).is_some_and(|bytes| !unopened.iter().any(|name| *name == String::from_utf8_lossy(&bytes))))
            .map(|(hex, id, _)| format!("{LOSSY}{hex}:{id}"))
            .collect();
        for key in done {
            self.imported.insert(key, 0);
        }
    }

    /// Give each collection that an older build stored under an id no D-Bus
    /// path can hold the id its keyring file owns. A raw copy beside its
    /// owner is merged by the import rule, unless the owner's collection may
    /// no longer be the file's (`still_owns`): the copy then gets an id of
    /// its own. A lossy name could be several files', so its collection is
    /// kept under an id of its own too.
    fn repair_ids(&mut self) {
        let invalid: Vec<String> = self.collections.iter().filter(|c| !valid_alias(&c.id)).map(|c| c.id.clone()).collect();
        for old in invalid {
            let hex = stem_hex(old.as_bytes());
            let lossy = old.contains(char::REPLACEMENT_CHARACTER);
            let Some(at) = self.collections.iter().position(|c| c.id == old) else { continue };
            let new = match self.owner(&hex).filter(|_| !lossy) {
                Some(id) => {
                    let raw = &self.collections[at];
                    if self.collections.iter().find(|c| c.id == id).is_some_and(|c| !self.still_owns(&hex, c, raw.items.iter())) { self.split(&hex, &id, &self.taken()) } else { id }
                }
                None => {
                    let id = allocate(&self.taken(), &hex);
                    if lossy {
                        tracing::warn!("secrets: the collection stored as {old:?} may hold items from more than one GNOME Keyring file, so it is kept as {id} and those files will be read again");
                        self.imported.insert(format!("{LOSSY}{hex}:{id}"), 1);
                    } else {
                        self.imported.insert(format!("{SOURCE}{hex}:{id}"), 0);
                    }
                    id
                }
            };
            let mut raw = self.collections.remove(at);
            if let Some(owner) = self.collections.iter_mut().find(|c| c.id == new) {
                for mut item in raw.items {
                    let key = identity(&new, &item.label, &item.attributes);
                    let modified = item.modified;
                    if recorded(&self.imported, &new, &item, Some(owner)) {
                        continue;
                    }
                    let copy = import_key(&new, &item);
                    match owner.items.iter_mut().find(|i| i.same_copy(&item)) {
                        Some(ours) if ours.modified > modified => {}
                        Some(ours) => {
                            item.id = ours.id;
                            *ours = item;
                            self.deleted.remove(&key);
                        }
                        None => {
                            item.id = owner.next;
                            owner.next += 1;
                            owner.items.push(item);
                            self.deleted.remove(&key);
                        }
                    }
                    self.imported.insert(copy, modified);
                }
            } else {
                // The owner's collection was deleted here, and what it held
                // then stays deleted.
                raw.items.retain(|i| !recorded(&self.imported, &new, i, None));
                // An item brought back is recorded at its own time, so it
                // stays deleted if it is deleted here again.
                for i in &raw.items {
                    self.imported.insert(import_key(&new, i), i.modified);
                    self.copied(&new, i);
                }
                raw.id.clone_from(&new);
                if !lossy {
                    self.set_markers(&new, |_| true, claim(&raw));
                }
                self.collections.insert(at, raw);
            }
            for target in self.aliases.values_mut() {
                if *target == old {
                    target.clone_from(&new);
                }
            }
            self.move_records(&old, &new);
        }
    }

    /// The records of `old`'s items, under `new`. A record that reads two
    /// ways (a newline in its collection or its label) stays beside its
    /// copy, and an owner's record isn't replaced.
    fn move_records(&mut self, old: &str, new: &str) {
        let two_ways = |key: &str| key.matches('\n').count() > 2;
        let from = || (Bound::Included(old), Bound::Unbounded);
        for key in records_of(self.imported.range::<str, _>(from()).map(|(key, _)| key), old) {
            let time = if two_ways(&key) { self.imported[&key] } else { self.imported.remove(&key).unwrap_or_default() };
            self.imported.entry(format!("{new}{}", &key[old.len()..])).or_insert(time);
        }
        for set in [&mut self.changed, &mut self.deleted] {
            for key in records_of(set.range::<str, _>(from()), old) {
                if !two_ways(&key) {
                    set.remove(&key);
                }
                set.insert(format!("{new}{}", &key[old.len()..]));
            }
        }
    }
}

impl Store {
    /// The store at `path` opened with `key`, or a new one (with the login
    /// collection, the default) if there is none.
    pub fn open(path: &Path, key: Zeroizing<[u8; 32]>) -> Result<Store, String> {
        let mut data = match std::fs::read(path) {
            Ok(bytes) => {
                let plain = open(&key, &bytes)?;
                serde_json::from_slice::<Data>(&plain).map_err(|e| format!("{}: {e}", path.display()))?
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Data::default(),
            Err(e) => return Err(format!("{}: {e}", path.display())),
        };
        data.repair_ids();
        data.aliases.retain(|name, id| {
            let valid = valid_alias(name) && (name != SESSION || id == SESSION);
            if !valid {
                tracing::warn!("secrets: ignoring invalid alias {name:?}");
            }
            valid
        });
        if !data.collections.iter().any(|c| c.id == LOGIN) {
            data.collections.insert(0, Collection::new(LOGIN, "Login"));
        }
        data.aliases.entry("default".into()).or_insert_with(|| LOGIN.into());
        data.collections.retain(|c| c.id != SESSION);
        data.collections.push(Collection::new(SESSION, "Session"));
        Ok(Store { path: path.to_owned(), key, data })
    }

    /// Written out (the session collection left out), atomically.
    pub fn save(&self) -> Result<(), String> {
        let mut kept = self.data.clone();
        kept.collections.retain(|c| c.id != SESSION);
        let plain = Zeroizing::new(serde_json::to_vec(&kept).map_err(|e| e.to_string())?);
        let sealed = seal(&self.key, &plain);
        let dir = self.path.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or(Path::new("."));
        std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
        let mut prefix = self.path.file_name().unwrap_or_default().to_os_string();
        prefix.push(".");
        let mut draft = tempfile::Builder::new().prefix(&prefix).suffix(".tmp").tempfile_in(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
        draft.write_all(&sealed).and_then(|()| draft.as_file().sync_all()).map_err(|e| format!("{}: {e}", draft.path().display()))?;
        draft.persist(&self.path).map_err(|e| format!("{}: {e}", self.path.display()))?;
        if let Err(e) = std::fs::File::open(dir).and_then(|d| d.sync_all()) {
            tracing::warn!("secrets: the store was replaced, but the directory couldn't be synced: {e}");
        }
        Ok(())
    }

    pub fn collection(&self, id: &str) -> Option<&Collection> {
        self.data.collections.iter().find(|c| c.id == id)
    }

    pub fn collection_mut(&mut self, id: &str) -> Option<&mut Collection> {
        self.data.collections.iter_mut().find(|c| c.id == id)
    }

    /// The collection an alias names (None: no such alias, or it names
    /// one that's gone).
    pub fn alias(&self, name: &str) -> Option<&str> {
        self.data.aliases.get(name).map(String::as_str).filter(|id| self.collection(id).is_some())
    }

    /// A new collection's id, from its label (`[A-Za-z0-9_]`, unused).
    pub fn new_id(&self, label: &str) -> String {
        let base: String = label.chars().map(|c| if c.is_ascii_alphanumeric() { c.to_ascii_lowercase() } else { '_' }).collect();
        let base = if base.is_empty() { "collection".to_owned() } else { base };
        let mut id = base.clone();
        let mut n = 1;
        let taken = self.data.taken();
        while taken.contains(&id) {
            n += 1;
            id = format!("{base}{n}");
        }
        id
    }

    /// Mark a changed login item local. Record changes in the history while serving.
    pub fn note_changed(&mut self, collection: &str, id: u64) {
        self.record_change(collection, id, self.data.serving_since.is_some() && collection != SESSION);
    }

    fn record_change(&mut self, collection: &str, id: u64, record_history: bool) {
        let login = collection.eq_ignore_ascii_case(LOGIN);
        if (login || record_history)
            && let Some(item) = self.collection_mut(collection).and_then(|c| c.item_mut(id))
        {
            if login {
                item.login_provenance = Some(LoginProvenance::Local);
            }
            if record_history {
                let key = identity(collection, &item.label, &item.attributes);
                self.data.deleted.remove(&key);
                self.data.changed.insert(key);
            }
        }
    }

    /// While serving: an item of `collection` gone (or no longer what it
    /// was: its label or attributes changed).
    pub fn note_gone(&mut self, collection: &str, label: &str, attributes: &BTreeMap<String, String>) {
        if self.data.serving_since.is_none() || collection == SESSION {
            return;
        }
        let k = identity(collection, label, attributes);
        self.data.changed.remove(&k);
        self.data.deleted.insert(k);
    }

    /// Collection `id` deleted here: its aliases go, its items are noted
    /// gone, and a file whose marker names it owns no collection until an
    /// import makes one.
    pub fn remove_collection(&mut self, id: &str) -> Option<Collection> {
        let at = self.data.collections.iter().position(|c| c.id == id)?;
        let c = self.data.collections.remove(at);
        self.data.aliases.retain(|_, v| v != id);
        for it in &c.items {
            self.note_gone(&c.id, &it.label, &it.attributes);
        }
        self.data.set_markers(id, |_| true, 0);
        Some(c)
    }

    /// Replace the copy with this label and attributes, including its schema.
    pub fn put_copy(&mut self, collection: &str, mut item: Item) {
        let Some(c) = self.collection_mut(collection) else { return };
        if let Some(old) = c.items.iter_mut().find(|i| i.same_copy(&item)) {
            item.id = old.id;
            if old.login_provenance == Some(LoginProvenance::Imported) {
                item.login_provenance = old.login_provenance;
            }
            *old = item;
            return;
        }
        item.id = c.next;
        c.next += 1;
        c.items.push(item);
    }

    /// Put `item` in `collection` (made if missing, `label` its label):
    /// replacing one with the same attributes if `replace` (CreateItem's
    /// `replace`), else as a new item. The item's id.
    ///
    /// As GNOME Keyring does: an item made without `xdg:schema` gets the
    /// generic one, and `replace` replaces an item that has every one of
    /// the new item's attributes (`gkm_secret_fields_match`), not only
    /// one with exactly them. (Matching exactly, gh's token written again
    /// over one copied from GNOME Keyring, which had GNOME's `xdg:schema`,
    /// was added beside it; go-keyring then read the old one: Ben,
    /// 2026-11-06.)
    pub fn put(&mut self, collection: &str, mut item: Item, replace: bool) -> Option<u64> {
        item.attributes.entry("xdg:schema".into()).or_insert_with(|| GENERIC.into());
        if collection.eq_ignore_ascii_case(LOGIN) {
            item.login_provenance = Some(LoginProvenance::Local);
        }
        let c = self.collection_mut(collection)?;
        let t = now();
        c.modified = t;
        if replace && let Some(old) = c.items.iter_mut().find(|i| i.matches(&item.attributes)) {
            old.label = item.label;
            old.secret = item.secret;
            old.content_type = item.content_type;
            old.login_provenance = item.login_provenance;
            // (A client's change is stamped now by the caller; a copy from
            // GNOME Keyring keeps its own time.)
            old.modified = item.modified;
            return Some(old.id);
        }
        item.id = c.next;
        c.next += 1;
        let id = item.id;
        c.items.push(item);
        Some(id)
    }
}

impl Store {
    /// Mend what earlier versions left, each time the store is opened to
    /// serve (so an upgrade mends it): every item with GNOME's
    /// `xdg:schema`; a second login collection (GNOME Keyring's "Login",
    /// which Olo's own client made beside its `login` on a computer with no
    /// default alias, 2026-11-04) merged into `login`, aliases following;
    /// and each set of matching attributes kept once. Login items brought
    /// in by an import follow local items. Each group is newest first for
    /// programs that take the first match.
    pub fn heal(&mut self) -> Healed {
        self.heal_collections(false)
    }

    /// Settle legacy login collections before an import updates their records.
    pub fn heal_legacy_login(&mut self) -> Healed {
        if self.data.collections.iter().any(|c| c.id != LOGIN && c.id.eq_ignore_ascii_case(LOGIN)) { self.heal_collections(true) } else { Healed::default() }
    }

    fn heal_collections(&mut self, login_only: bool) -> Healed {
        let mut h = Healed::default();
        for i in self.data.collections.iter_mut().filter(|c| !login_only || c.id.eq_ignore_ascii_case(LOGIN)).flat_map(|c| &mut c.items) {
            if !i.attributes.contains_key("xdg:schema") {
                i.attributes.insert("xdg:schema".into(), GENERIC.into());
                h.schemas += 1;
            }
        }
        let spellings = self.data.login_spellings(std::iter::once(LOGIN));
        let mut imports_by_collection = BTreeMap::<String, BTreeSet<u64>>::new();
        for c in self.data.collections.iter().filter(|c| c.id.eq_ignore_ascii_case(LOGIN)) {
            let ids = c.items.iter().filter(|item| self.data.unchanged_login_import(&c.id, &spellings, item)).map(|item| item.id).collect();
            imports_by_collection.insert(c.id.clone(), ids);
        }
        let mut login_imports = imports_by_collection.remove(LOGIN).unwrap_or_default();
        let others: Vec<String> = self.data.collections.iter().filter(|c| c.id != LOGIN && c.id.eq_ignore_ascii_case(LOGIN)).map(|c| c.id.clone()).collect();
        for id in others {
            let Some(at) = self.data.collections.iter().position(|c| c.id == id) else { continue };
            let gone = self.data.collections.remove(at);
            let imports = imports_by_collection.remove(&id).unwrap_or_default();
            if let Some(login) = self.collection_mut(LOGIN) {
                for mut item in gone.items {
                    let imported = imports.contains(&item.id);
                    item.id = login.next;
                    login.next += 1;
                    if imported {
                        login_imports.insert(item.id);
                    }
                    login.items.push(item);
                }
                login.modified = now();
            }
            for target in self.data.aliases.values_mut() {
                if *target == id {
                    *target = LOGIN.into();
                }
            }
            h.merged.push(id);
        }
        let merged_login = !h.merged.is_empty();
        struct Kept {
            id: u64,
            imports_only: bool,
            changed: bool,
        }

        let mut kept = Vec::new();
        let mut collections = std::mem::take(&mut self.data.collections);
        for c in collections.iter_mut().filter(|c| !login_only || c.id == LOGIN) {
            let login = c.id == LOGIN;
            c.items.sort_by_key(|item| (login && login_imports.contains(&item.id), std::cmp::Reverse((item.modified, item.created, item.id))));
            let mut seen = BTreeMap::<_, Kept>::new();
            let before = c.items.len();
            c.items.retain_mut(|item| {
                let imported = if login { login_imports.contains(&item.id) } else { self.data.as_brought(std::iter::once(c.id.as_str()), item) };
                match seen.entry(item.attributes.clone()) {
                    std::collections::btree_map::Entry::Occupied(mut duplicate) => {
                        let first = duplicate.get_mut();
                        first.imports_only &= imported;
                        first.changed |= !first.imports_only;
                        false
                    }
                    std::collections::btree_map::Entry::Vacant(first) => {
                        if login && (merged_login || imported) {
                            // Keep an import identifiable after another row
                            // with the same history key is edited locally.
                            item.login_provenance = Some(if imported { LoginProvenance::Imported } else { LoginProvenance::Local });
                        }
                        first.insert(Kept { id: item.id, imports_only: imported, changed: login && merged_login && !imported });
                        true
                    }
                }
            });
            h.duplicates += before - c.items.len();
            kept.extend(seen.into_values().filter(|first| first.changed).map(|first| (c.id.clone(), first.id)));
        }
        self.data.collections = collections;
        // After a legacy merge, its file's old records can also match local
        // survivors. Retain their local status even if their ids stayed put.
        for (c, id) in kept {
            if c == LOGIN && merged_login && !login_imports.contains(&id) {
                self.record_change(&c, id, true);
            } else {
                self.note_changed(&c, id);
            }
        }
        h
    }
}

fn seal(key: &[u8; 32], plain: &[u8]) -> Vec<u8> {
    let mut nonce = [0u8; 24];
    getrandom::fill(&mut nonce).expect("random");
    let mut header = MAGIC.to_vec();
    header.push(FORMAT);
    let sealed = XChaCha20Poly1305::new(key.into()).encrypt(&XNonce::from(nonce), Payload { msg: plain, aad: &header }).expect("sealing");
    let mut out = header;
    out.extend_from_slice(&nonce);
    out.extend_from_slice(&sealed);
    out
}

/// Whether `key` opens the store at `path` (true when there's none yet).
pub fn opens(path: &Path, key: &[u8; 32]) -> bool {
    match std::fs::read(path) {
        Ok(bytes) => open(key, &bytes).is_ok(),
        Err(e) => e.kind() == std::io::ErrorKind::NotFound,
    }
}

fn open(key: &[u8; 32], bytes: &[u8]) -> Result<Zeroizing<Vec<u8>>, String> {
    if bytes.len() < 5 + 24 || &bytes[..4] != MAGIC {
        return Err("the secrets store isn't one".into());
    }
    if bytes[4] != FORMAT {
        return Err(format!("the secrets store is of a newer format ({})", bytes[4]));
    }
    let (header, rest) = bytes.split_at(5);
    let (nonce, sealed) = rest.split_at(24);
    let nonce = XNonce::try_from(nonce).map_err(|_| "the secrets store is damaged")?;
    XChaCha20Poly1305::new(key.into())
        .decrypt(&nonce, Payload { msg: sealed, aad: header })
        .map(Zeroizing::new)
        .map_err(|_| "the secrets store couldn't be opened with its key (damaged, or another key)".into())
}

/// A new random key.
pub fn new_key() -> Zeroizing<[u8; 32]> {
    let mut k = Zeroizing::new([0u8; 32]);
    getrandom::fill(k.as_mut()).expect("random");
    k
}

#[cfg(test)]
mod tests {
    use super::*;

    fn item(attrs: &[(&str, &str)], secret: &[u8]) -> Item {
        Item {
            id: 0,
            label: "a".into(),
            attributes: attrs.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect(),
            secret: Zeroizing::new(secret.to_vec()),
            content_type: "text/plain".into(),
            created: 1,
            modified: 1,
            login_provenance: None,
        }
    }

    /// An item of GNOME Keyring's file `stem`, with attributes of its own:
    /// items with the same label are the same item.
    fn found(stem: &str, label: &str, secret: &[u8], modified: u64) -> crate::gnome::Found {
        let mut item = item(&[("kind", "fixture"), ("item", label)], secret);
        item.label = label.into();
        item.modified = modified;
        crate::gnome::Found { collection: stem.into(), collection_label: stem.into(), item }
    }

    /// What v2026.12.17's import left for `f`: the item in a collection
    /// named by the raw stem, and its record there.
    fn old_import(store: &mut Store, f: crate::gnome::Found) {
        if store.collection(&f.collection).is_none() {
            store.data.collections.push(Collection::new(&f.collection, &f.collection_label));
        }
        store.data.imported.insert(identity(&f.collection, &f.item.label, &f.item.attributes), f.item.modified);
        store.put_copy(&f.collection, f.item);
    }

    /// An item a program creates in collection `id` while the service is
    /// running, matching v2026.12.17 and this build, so it is recorded as
    /// changed here.
    fn local(store: &mut Store, id: &str, item: Item) {
        store.data.serving_since.get_or_insert(1);
        let n = store.put(id, item, false).unwrap();
        store.note_changed(id, n);
    }

    /// What v2026.12.17's Collection.Delete did: removes the collection
    /// and its aliases and notes its items gone, without changing any
    /// marker.
    fn old_delete(store: &mut Store, id: &str) {
        let at = store.data.collections.iter().position(|c| c.id == id).unwrap();
        let c = store.data.collections.remove(at);
        store.data.aliases.retain(|_, v| v != id);
        for i in &c.items {
            store.note_gone(id, &i.label, &i.attributes);
        }
    }

    /// What a start does last, here and in v2026.12.17: mend, then save.
    fn heal_and_save(store: &mut Store) {
        store.heal();
        store.save().unwrap();
    }

    /// The bytes of the item labelled `label` in collection `id`.
    fn secret<'a>(store: &'a Store, id: &str, label: &str) -> Option<&'a [u8]> {
        store.collection(id)?.items.iter().find(|i| i.label == label).map(|i| i.secret.as_slice())
    }

    fn login_matches<'a>(store: &'a Store, wanted: &BTreeMap<String, String>) -> Vec<(u64, &'a [u8])> {
        let login = store.alias("default").unwrap();
        store.collection(login).unwrap().items.iter().filter(|item| item.matches(wanted)).map(|item| (item.id, item.secret.as_slice())).collect()
    }

    #[test]
    fn login_import_keeps_local_items_for_apps_after_reopening() {
        let mut replaced = Vec::new();
        for name in ["login", "Login", "lOgIn"] {
            for time in [10, 11] {
                for label in ["Note", "Other label"] {
                    let temp = crate::test_dir::new("login-local-");
                    let path = temp.path().join("secrets.store");
                    let key = new_key();
                    let mut store = Store::open(&path, key.clone()).unwrap();
                    let local = found(LOGIN, "Note", b"local fixture", 10).item;
                    let wanted = local.attributes.clone();
                    let id = store.put(LOGIN, local, false).unwrap();
                    let mut incoming = found(name, label, b"import fixture", time);
                    incoming.item.attributes.clone_from(&wanted);
                    if label == "Note" {
                        incoming.item.attributes.insert("xdg:schema".into(), "fixture.Legacy".into());
                    }
                    let expected = [(id, b"local fixture".as_slice())];
                    let copied = crate::import(&mut store, vec![incoming]);
                    let kept_in_memory = login_matches(&store, &wanted) == expected;
                    heal_and_save(&mut store);
                    let reopened = Store::open(&path, key).unwrap();
                    if copied != 0 || !kept_in_memory || login_matches(&reopened, &wanted) != expected {
                        replaced.push((name, time, label));
                    }
                }
            }
        }
        assert!(replaced.is_empty(), "login imports replaced or shadowed a local item: {replaced:?}");
    }

    #[test]
    fn login_import_checks_a_local_case_variant_before_startup_heals_it() {
        let temp = crate::test_dir::new("login-legacy-local-");
        let path = temp.path().join("secrets.store");
        let key = new_key();
        let mut store = Store::open(&path, key.clone()).unwrap();
        store.data.collections.push(Collection::new("Login", "Login"));
        let local = found("Login", "Note", b"legacy local fixture", 10).item;
        let wanted = local.attributes.clone();
        store.put("Login", local, false).unwrap();
        let copied = crate::import(&mut store, vec![found("lOgIn", "Note", b"import fixture", 11)]);
        heal_and_save(&mut store);
        let reopened = Store::open(&path, key).unwrap();
        let found = login_matches(&reopened, &wanted);
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].1, b"legacy local fixture");
        assert_eq!(copied, 0);
    }

    #[test]
    fn login_import_refreshes_legacy_copies_and_keeps_a_same_second_local_edit() {
        for (recorded, incoming) in [("login", "Login"), ("Login", "lOgIn"), ("lOgIn", "login")] {
            let temp = crate::test_dir::new("login-refresh-");
            let path = temp.path().join("secrets.store");
            let key = new_key();
            let mut store = Store::open(&path, key.clone()).unwrap();
            // Earlier imports put the item in login and recorded the original spelling.
            let old = found(recorded, "Note", b"first fixture", 10).item;
            let wanted = old.attributes.clone();
            store.data.imported.insert(identity(recorded, &old.label, &old.attributes), old.modified);
            store.put_copy(LOGIN, old);
            let id = login_matches(&store, &wanted)[0].0;
            assert_eq!(crate::import(&mut store, vec![found(recorded, "Note", b"older fixture", 9)]), 0);
            heal_and_save(&mut store);

            let mut store = Store::open(&path, key.clone()).unwrap();
            assert_eq!(crate::import(&mut store, vec![found(incoming, "Note", b"new fixture", 11)]), 1, "{recorded} -> {incoming}");
            assert_eq!(login_matches(&store, &wanted), [(id, b"new fixture".as_slice())]);
            store.heal();
            let local = found(LOGIN, "Note", b"edited fixture", 11).item;
            store.data.serving_since = Some(1);
            assert_eq!(store.put(LOGIN, local, true), Some(id));
            store.note_changed(LOGIN, id);
            heal_and_save(&mut store);

            let mut store = Store::open(&path, key.clone()).unwrap();
            assert_eq!(crate::import(&mut store, vec![found(recorded, "Note", b"another fixture", 12)]), 0, "{incoming} -> {recorded}");
            heal_and_save(&mut store);
            let reopened = Store::open(&path, key).unwrap();
            assert_eq!(login_matches(&reopened, &wanted), [(id, b"edited fixture".as_slice())]);
        }
    }

    #[test]
    fn login_import_does_not_restore_deleted_items_under_another_spelling() {
        let mut restored = Vec::new();
        for (original, next) in [("login", "Login"), ("Login", "lOgIn"), ("lOgIn", "login")] {
            let temp = crate::test_dir::new("login-deleted-");
            let path = temp.path().join("secrets.store");
            let key = new_key();
            let mut store = Store::open(&path, key.clone()).unwrap();
            let from_file = |name| found(name, "Note", b"deleted fixture", 10);
            assert_eq!(crate::import(&mut store, vec![from_file(original)]), 1);
            store.data.serving_since = Some(1);
            let deleted = store.collection_mut(LOGIN).unwrap().items.pop().unwrap();
            store.note_gone(LOGIN, &deleted.label, &deleted.attributes);
            heal_and_save(&mut store);
            let mut store = Store::open(&path, key.clone()).unwrap();

            assert_eq!(crate::import(&mut store, vec![from_file(original)]), 0);
            assert!(login_matches(&store, &deleted.attributes).is_empty());
            let copied = crate::import(&mut store, vec![from_file(next)]);
            heal_and_save(&mut store);
            let reopened = Store::open(&path, key).unwrap();
            if copied != 0 || !login_matches(&reopened, &deleted.attributes).is_empty() {
                restored.push((original, next));
            }
        }
        assert!(restored.is_empty(), "rescanning under a case variant restored a deleted item: {restored:?}");
    }

    #[test]
    fn login_import_keeps_a_collision_skipped_after_the_local_item_is_deleted() {
        let temp = crate::test_dir::new("login-deleted-core-");
        let path = temp.path().join("secrets.store");
        let key = new_key();
        let mut store = Store::open(&path, key.clone()).unwrap();
        let local_item = found(LOGIN, "Local\nnote", b"local fixture", 10).item;
        let wanted = local_item.attributes.clone();
        local(&mut store, LOGIN, local_item);
        let imported = |spelling| {
            let mut incoming = found(spelling, "Other label", b"import fixture", 11);
            incoming.item.attributes.clone_from(&wanted);
            incoming
        };
        assert_eq!(crate::import(&mut store, vec![imported("Login")]), 0);
        assert_eq!(login_matches(&store, &wanted)[0].1, b"local fixture");
        let deleted = store.collection_mut(LOGIN).unwrap().items.pop().unwrap();
        store.note_gone(LOGIN, &deleted.label, &deleted.attributes);
        heal_and_save(&mut store);

        let mut store = Store::open(&path, key.clone()).unwrap();
        let copied = crate::import(&mut store, vec![imported("lOgIn")]);
        heal_and_save(&mut store);
        let reopened = Store::open(&path, key).unwrap();
        assert_eq!((copied, login_matches(&reopened, &wanted).len()), (0, 0), "the deleted item's attributes still block the file's other label");
    }

    #[test]
    fn login_import_refreshes_after_healing_matching_imported_labels() {
        let mut outcomes = Vec::new();
        for alternate_time in [9, 11] {
            let temp = crate::test_dir::new("login-heal-imports-");
            let path = temp.path().join("secrets.store");
            let key = new_key();
            let mut store = Store::open(&path, key.clone()).unwrap();
            let first = found("login", "Note", b"first fixture", 10);
            let wanted = first.item.attributes.clone();
            assert_eq!(crate::import(&mut store, vec![first]), 1);
            store.heal();
            store.data.serving_since = Some(1);
            store.save().unwrap();

            let mut store = Store::open(&path, key.clone()).unwrap();
            let mut alternate = found("Login", "Other label", b"alternate fixture", alternate_time);
            alternate.item.attributes.clone_from(&wanted);
            let copied = crate::import(&mut store, vec![alternate]);
            heal_and_save(&mut store);
            let mut store = Store::open(&path, key.clone()).unwrap();
            let winner = store.collection(LOGIN).unwrap().items.iter().find(|item| item.matches(&wanted)).unwrap();
            let winner_label = winner.label.clone();
            let winner_id = winner.id;
            let mut next = found("lOgIn", &winner_label, b"refresh fixture", 12);
            next.item.attributes.clone_from(&wanted);
            let refreshed = crate::import(&mut store, vec![next]);
            heal_and_save(&mut store);
            let reopened = Store::open(&path, key).unwrap();
            let refreshed_in_place = login_matches(&reopened, &wanted) == [(winner_id, b"refresh fixture".as_slice())];
            outcomes.push((copied, winner_label, refreshed, refreshed_in_place));
        }
        assert_eq!(outcomes, [(0, "Note".into(), 1, true), (1, "Other label".into(), 1, true)]);
    }

    #[test]
    fn login_healing_keeps_a_legacy_local_item_over_a_newer_import() {
        let mut outcomes = Vec::new();
        let mut edited_first = false;
        for schema in [GENERIC, "fixture.Legacy"] {
            let temp = crate::test_dir::new("login-heal-local-");
            let path = temp.path().join("secrets.store");
            let key = new_key();
            let mut store = Store::open(&path, key.clone()).unwrap();
            let mut imported = found("login", "Note", b"import fixture", 11);
            let wanted = imported.item.attributes.clone();
            imported.item.attributes.insert("xdg:schema".into(), schema.into());
            assert_eq!(crate::import(&mut store, vec![imported]), 1);
            store.data.collections.push(Collection::new("Login", "Login"));
            let mut local_item = found("Login", "Note", b"local fixture", 10).item;
            local_item.attributes.clone_from(&wanted);
            local(&mut store, "Login", local_item);
            store.data.aliases.insert("old_login".into(), "Login".into());
            store.save().unwrap();

            let mut store = Store::open(&path, key.clone()).unwrap();
            store.heal_legacy_login();
            heal_and_save(&mut store);
            let mut store = Store::open(&path, key.clone()).unwrap();
            let local_attrs = BTreeMap::from([("xdg:schema".into(), GENERIC.into())]);
            let schema_attrs = BTreeMap::from([("xdg:schema".into(), schema.into())]);
            let check = |store: &Store| {
                let kept = login_matches(store, &wanted);
                let local = login_matches(store, &local_attrs);
                let import_kept = login_matches(store, &schema_attrs).iter().any(|&(_, bytes)| bytes == b"import fixture");
                assert_eq!(local.len(), 1);
                assert_eq!(local[0].1, b"local fixture");
                assert_eq!(store.alias("old_login"), Some(LOGIN));
                (kept.len(), kept.first().is_some_and(|&(_, bytes)| bytes == b"local fixture"), import_kept)
            };
            let initial = check(&store);
            heal_and_save(&mut store);
            let mut store = Store::open(&path, key.clone()).unwrap();
            outcomes.push([initial, check(&store)]);

            if schema != GENERIC {
                let id = login_matches(&store, &schema_attrs)[0].0;
                // A change in the same second still makes this item local.
                store.data.serving_since = None;
                store.collection_mut(LOGIN).unwrap().item_mut(id).unwrap().secret = Zeroizing::new(b"edited fixture".to_vec());
                store.note_changed(LOGIN, id);
                heal_and_save(&mut store);
                let reopened = Store::open(&path, key).unwrap();
                let kept = login_matches(&reopened, &wanted);
                edited_first = kept.len() == 2 && kept[0] == (id, b"edited fixture");
            }
        }
        assert_eq!(outcomes, [[(1, true, false); 2], [(2, true, true); 2]], "startup and later healing keep the local match first and preserve the distinct schema");
        assert!(edited_first, "editing the newer import gives it local lookup priority");
    }

    #[test]
    fn login_healing_keeps_the_newer_legacy_import_refreshable() {
        let mut outcomes = Vec::new();
        for (canonical_time, legacy_time) in [(11, 10), (10, 11)] {
            let temp = crate::test_dir::new("login-heal-known-");
            let path = temp.path().join("secrets.store");
            let key = new_key();
            let mut store = Store::open(&path, key.clone()).unwrap();
            let canonical = found("login", "Note", b"canonical fixture", canonical_time);
            let wanted = canonical.item.attributes.clone();
            old_import(&mut store, canonical);
            old_import(&mut store, found("Login", "Note", b"legacy fixture", legacy_time));
            store.data.serving_since = Some(1);
            store.save().unwrap();

            let mut store = Store::open(&path, key.clone()).unwrap();
            heal_and_save(&mut store);
            let mut store = Store::open(&path, key.clone()).unwrap();
            let before = login_matches(&store, &wanted);
            let (id, bytes) = before[0];
            let expected = if canonical_time > legacy_time { b"canonical fixture".as_slice() } else { b"legacy fixture".as_slice() };
            let newer_kept = before.len() == 1 && bytes == expected;
            let refreshed = crate::import(&mut store, vec![found("Login", "Note", b"refresh fixture", 12)]);
            heal_and_save(&mut store);
            let reopened = Store::open(&path, key).unwrap();
            outcomes.push((newer_kept, refreshed, login_matches(&reopened, &wanted) == [(id, b"refresh fixture".as_slice())]));
        }
        assert_eq!(outcomes, [(true, 1, true), (true, 1, true)], "the newer import remains refreshable whichever collection held it");
    }

    #[test]
    fn login_healing_keeps_canonical_local_provenance_through_the_next_import() {
        let temp = crate::test_dir::new("login-heal-provenance-");
        let path = temp.path().join("secrets.store");
        let key = new_key();
        let mut store = Store::open(&path, key.clone()).unwrap();
        let local = found(LOGIN, "Note", b"local fixture", 10).item;
        let wanted = local.attributes.clone();
        let id = store.put(LOGIN, local, false).unwrap();
        // This store predates the per-item record of where a row came from.
        store.collection_mut(LOGIN).unwrap().item_mut(id).unwrap().login_provenance = None;
        old_import(&mut store, found("Login", "Note", b"legacy fixture", 10));
        store.save().unwrap();

        let mut store = Store::open(&path, key.clone()).unwrap();
        assert!(store.data.changed.is_empty());
        assert_eq!(store.heal_legacy_login().merged, ["Login"]);
        assert_eq!(login_matches(&store, &wanted), [(id, b"local fixture".as_slice())]);
        let copied = crate::import(&mut store, vec![found("Login", "Note", b"new import fixture", 11)]);
        heal_and_save(&mut store);
        let reopened = Store::open(&path, key).unwrap();
        assert_eq!(login_matches(&reopened, &wanted), [(id, b"local fixture".as_slice())]);
        assert_eq!(copied, 0);
    }

    #[test]
    fn a_new_local_login_item_beats_its_imported_twin_even_when_the_import_clock_is_ahead() {
        let temp = crate::test_dir::new("login-twin-");
        let path = temp.path().join("secrets.store");
        let key = new_key();
        let mut store = Store::open(&path, key.clone()).unwrap();
        old_import(&mut store, found(LOGIN, "Note", b"earlier import", 200));
        let item = found(LOGIN, "Note", b"saved here", 100).item;
        let wanted = item.attributes.clone();
        local(&mut store, LOGIN, item);
        store.save().unwrap();

        let mut reopened = Store::open(&path, key.clone()).unwrap();
        reopened.heal_legacy_login();
        assert_eq!(crate::import(&mut reopened, vec![found(LOGIN, "Note", b"later import", 300)]), 0);
        heal_and_save(&mut reopened);
        let reopened = Store::open(&path, key).unwrap();
        let rows = login_matches(&reopened, &wanted);
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].1, b"saved here");
    }

    #[test]
    fn login_import_keeps_distinct_schema_items_in_either_scan_order() {
        const NOTE_SCHEMA: &str = "org.gnome.keyring.Note";
        let mut outcomes = Vec::new();
        for explicit_generic in [false, true] {
            for reverse in [false, true] {
                let temp = crate::test_dir::new("login-import-schemas-");
                let path = temp.path().join("secrets.store");
                let key = new_key();
                let mut store = Store::open(&path, key.clone()).unwrap();
                let mut generic = found("login", "Generic", b"generic fixture", 10);
                generic.item.attributes.clear();
                if explicit_generic {
                    generic.item.attributes.insert("xdg:schema".into(), GENERIC.into());
                }
                let mut note = found("login", "Note", b"note fixture", 11);
                note.item.attributes = BTreeMap::from([("xdg:schema".into(), NOTE_SCHEMA.into())]);
                let incoming = if reverse { vec![note, generic] } else { vec![generic, note] };
                let copied = crate::import(&mut store, incoming);
                heal_and_save(&mut store);

                let reopened = Store::open(&path, key).unwrap();
                let finds = |schema, bytes: &[u8]| {
                    let attrs = BTreeMap::from([("xdg:schema".into(), String::from(schema))]);
                    let items = login_matches(&reopened, &attrs);
                    items.len() == 1 && items[0].1 == bytes
                };
                outcomes.push((copied, finds(GENERIC, b"generic fixture"), finds(NOTE_SCHEMA, b"note fixture")));
            }
        }
        assert_eq!(outcomes, [(2, true, true); 4], "schema-specific lookups find both imported items");
    }

    const NOTE_SCHEMA: &str = "org.gnome.keyring.Note";

    fn login_schema_pair(generic_label: &str) -> Vec<crate::gnome::Found> {
        let mut generic = found(LOGIN, generic_label, b"generic fixture", 10);
        generic.item.attributes.clear();
        let mut note = found("Login", "Note", b"note fixture", 11);
        note.item.attributes = BTreeMap::from([("xdg:schema".into(), NOTE_SCHEMA.into())]);
        vec![generic, note]
    }

    #[test]
    fn two_imports_with_the_same_label_keep_their_own_schema_and_updates() {
        for (collection, reverse, legacy) in [("work", false, false), ("work", true, false), (LOGIN, false, false), (LOGIN, true, false), ("work", true, true), (LOGIN, false, true)] {
            let temp = crate::test_dir::new("same-label-");
            let path = temp.path().join("secrets.store");
            let key = new_key();
            let pair = |time, value: &[u8]| {
                let mut pair = login_schema_pair("Note");
                pair[0].item.modified = time;
                pair[0].item.secret = Zeroizing::new(value.to_owned());
                for row in &mut pair {
                    collection.clone_into(&mut row.collection);
                }
                if reverse {
                    pair.reverse();
                }
                pair
            };
            let mut store = Store::open(&path, key.clone()).unwrap();
            if legacy {
                // The previous import kept only one of these records.
                old_import(&mut store, pair(11, b"generic").pop().unwrap());
                heal_and_save(&mut store);
                store = Store::open(&path, key.clone()).unwrap();
            }
            assert_eq!(crate::import(&mut store, pair(11, b"generic")), if legacy { 1 } else { 2 });
            heal_and_save(&mut store);
            let mut store = Store::open(&path, key.clone()).unwrap();
            assert_eq!(crate::import(&mut store, pair(11, b"generic")), 0);
            assert_eq!(crate::import(&mut store, pair(12, b"updated")), 1);
            heal_and_save(&mut store);
            let mut store = Store::open(&path, key).unwrap();
            assert_eq!(crate::import(&mut store, pair(12, b"updated")), 0);
            for (schema, value) in [(GENERIC, b"updated".as_slice()), (NOTE_SCHEMA, b"note fixture")] {
                let rows = store.collection(collection).unwrap().items.iter().filter(|i| effective_schema(&i.attributes) == schema).map(|i| i.secret.as_slice()).collect::<Vec<_>>();
                assert_eq!(rows, [value], "{collection} {schema}");
            }
        }
    }

    fn assert_login_schemas_with_local_first(store: &Store, generic_secret: &[u8]) {
        let generic = BTreeMap::from([("xdg:schema".into(), GENERIC.into())]);
        let note = BTreeMap::from([("xdg:schema".into(), NOTE_SCHEMA.into())]);
        let generic_matches = login_matches(store, &generic);
        let note_matches = login_matches(store, &note);
        let all = login_matches(store, &BTreeMap::new());
        assert_eq!(generic_matches.len(), 1);
        assert_eq!(generic_matches[0].1, generic_secret);
        assert_eq!(note_matches.len(), 1, "the separately searchable Note survives healing");
        assert_eq!(note_matches[0].1, b"note fixture");
        assert_eq!(all, [generic_matches[0], note_matches[0]], "the local match comes first even though the import is newer");
    }

    #[test]
    fn login_healing_keeps_other_schemas_beside_a_multiline_import() {
        let temp = crate::test_dir::new("login-heal-multiline-schema-");
        let path = temp.path().join("secrets.store");
        let key = new_key();
        let mut store = Store::open(&path, key.clone()).unwrap();
        assert_eq!(crate::import(&mut store, login_schema_pair("Generic\nentry")), 2);
        heal_and_save(&mut store);

        let reopened = Store::open(&path, key).unwrap();
        assert_login_schemas_with_local_first(&reopened, b"generic fixture");
    }

    #[test]
    fn login_healing_keeps_other_schemas_after_a_local_edit() {
        let temp = crate::test_dir::new("login-heal-edited-schema-");
        let path = temp.path().join("secrets.store");
        let key = new_key();
        let mut store = Store::open(&path, key.clone()).unwrap();
        assert_eq!(crate::import(&mut store, login_schema_pair("Generic")), 2);
        heal_and_save(&mut store);

        let mut store = Store::open(&path, key.clone()).unwrap();
        let generic = BTreeMap::from([("xdg:schema".into(), GENERIC.into())]);
        let id = login_matches(&store, &generic)[0].0;
        store.data.serving_since = Some(1);
        // A same-second edit leaves Generic older than the imported Note.
        store.collection_mut(LOGIN).unwrap().item_mut(id).unwrap().secret = Zeroizing::new(b"edited fixture".to_vec());
        store.note_changed(LOGIN, id);
        store.save().unwrap();

        let mut store = Store::open(&path, key.clone()).unwrap();
        heal_and_save(&mut store);
        let reopened = Store::open(&path, key).unwrap();
        assert_login_schemas_with_local_first(&reopened, b"edited fixture");
    }

    #[test]
    fn login_import_selects_the_newest_copy_before_copying_ambiguous_labels() {
        let mut outcomes = Vec::new();
        for multiline_time in [10, 11] {
            for reverse in [false, true] {
                let temp = crate::test_dir::new("login-newest-label-");
                let path = temp.path().join("secrets.store");
                let key = new_key();
                let mut store = Store::open(&path, key.clone()).unwrap();
                let mut plain = found("Login", "Note", b"plain fixture", 11);
                let wanted = plain.item.attributes.clone();
                plain.item.attributes.insert("xdg:schema".into(), GENERIC.into());
                let mut multiline = found("login", "Note\nother label", b"multiline fixture", multiline_time);
                multiline.item.attributes.clone_from(&wanted);
                let copies = if reverse { vec![plain, multiline] } else { vec![multiline, plain] };
                let copied = crate::import(&mut store, copies);
                store.data.serving_since = Some(1);
                heal_and_save(&mut store);
                let mut store = Store::open(&path, key.clone()).unwrap();
                let before = login_matches(&store, &wanted);
                let (id, bytes) = before[0];
                let plain_kept = before.len() == 1 && bytes == b"plain fixture";
                let refreshed = crate::import(&mut store, vec![found("Login", "Note", b"refresh fixture", 12)]);
                heal_and_save(&mut store);
                let reopened = Store::open(&path, key).unwrap();
                outcomes.push((copied, plain_kept, refreshed, login_matches(&reopened, &wanted) == [(id, b"refresh fixture".as_slice())]));
            }
        }
        assert_eq!(outcomes, [(1, true, 1, true); 4], "login collisions select the plain newer or tied item in either scan order");
    }

    /// All clients, including Olo's GitHub token lookup, use the child's
    /// own bus. Only the parent owns the folder and the hang guard.
    fn private_keyring(test: &str) -> Option<(PathBuf, String, smol::Task<()>)> {
        use std::{
            process::Command,
            time::{Duration, Instant},
        };
        let invocation = crate::test_invocation::Invocation { marker: "OLO_TEST_SECRETS_BUS", test, args: &["--exact", test, "--nocapture"] };
        if !invocation.is_child() {
            let folder = crate::test_dir::with_limit("keyring-", 102);
            let dir = folder.path();
            let mut child = invocation
                .prepare(Command::new(std::env::current_exe().unwrap()).env_clear())
                .env("HOME", dir)
                .env("TMPDIR", dir)
                .env("XDG_CONFIG_HOME", dir)
                .env("XDG_RUNTIME_DIR", dir)
                .env("WAYLAND_DISPLAY", "test-display")
                .env("DBUS_SYSTEM_BUS_ADDRESS", "unix:path=/nonexistent")
                .env("DBUS_SESSION_BUS_ADDRESS", format!("unix:path={}/bus", dir.display()))
                .spawn()
                .unwrap();
            assert!(crate::test_child::wait(&mut child, Instant::now() + Duration::from_secs(75)).success());
            return None;
        }
        let dir = PathBuf::from(std::env::var_os("HOME").unwrap());
        let address = format!("unix:path={}/bus", dir.display());
        assert_eq!(std::env::var("DBUS_SESSION_BUS_ADDRESS").unwrap(), address);
        let mut bus = smol::block_on(olo_bus::bus::Bus::for_address(Some(&address))).unwrap();
        let task = smol::spawn(async move { bus.run().await.unwrap() });
        Some((dir, address, task))
    }

    #[test]
    fn the_saved_github_token_wins_over_a_session_copy_and_survives_reopening() {
        use olo_system::{github, secrets};
        const NAME: &str = "org.freedesktop.secrets";
        let Some((dir, address, _bus)) = private_keyring("store::tests::the_saved_github_token_wins_over_a_session_copy_and_survives_reopening") else { return };
        let serve = |store| {
            let service = crate::service::State::new(store);
            let server = zbus::blocking::connection::Builder::address(address.as_str()).unwrap().build().unwrap();
            smol::block_on(service.export(server.inner().object_server())).unwrap();
            server.request_name(NAME).unwrap();
            server
        };
        let path = dir.join("secrets.store");
        let key = new_key();
        let mut store = Store::open(&path, key.clone()).unwrap();
        store.data.serving_since = Some(1);
        // A keyring is free to list the temporary collection first.
        store.data.collections.sort_by_key(|c| c.id != SESSION);
        store.put(SESSION, item(secrets::GITHUB.attributes, b"old-fixture"), true).unwrap();
        let first = serve(store);
        assert_eq!(github::token(), Some(("old-fixture".into(), github::Source::Olo)));
        github::save("saved-fixture").unwrap();
        assert_eq!(github::token(), Some(("saved-fixture".into(), github::Source::Olo)));
        assert!(first.release_name(NAME).unwrap());
        drop(first);
        let _next = serve(Store::open(&path, key).unwrap());
        assert_eq!(github::token(), Some(("saved-fixture".into(), github::Source::Olo)));
    }

    #[test]
    fn login_import_subset_rename_records_the_full_old_identity() {
        use std::collections::HashMap;
        use zbus::zvariant::{OwnedObjectPath, OwnedValue, Value};

        let Some((dir, address, _bus)) = private_keyring("store::tests::login_import_subset_rename_records_the_full_old_identity") else { return };
        let path = dir.join("secrets.store");
        let key = new_key();
        let mut store = Store::open(&path, key.clone()).unwrap();
        let mut original = item(&[("application", "fixture"), ("scope", "full")], b"original fixture");
        original.label = "Before".into();
        let old_identity = identity(LOGIN, &original.label, &original.attributes);
        store.data.serving_since = Some(1);
        let id = store.put(LOGIN, original, false).unwrap();
        let state = crate::service::State::new(store);
        let connect = || zbus::blocking::connection::Builder::address(address.as_str()).unwrap().build().unwrap();
        let server = connect();
        smol::block_on(state.export(server.inner().object_server())).unwrap();
        let owner = server.unique_name().unwrap().to_string();
        let client = connect();
        let service = zbus::blocking::Proxy::new(&client, owner.clone(), crate::service::ROOT, "org.freedesktop.Secret.Service").unwrap();
        let (_, session): (OwnedValue, OwnedObjectPath) = service.call("OpenSession", &("plain", Value::from(""))).unwrap();
        let collection = zbus::blocking::Proxy::new(&client, owner, crate::service::collection_path(LOGIN), "org.freedesktop.Secret.Collection").unwrap();
        let props = HashMap::from([("org.freedesktop.Secret.Item.Label", Value::from("After")), ("org.freedesktop.Secret.Item.Attributes", Value::from(HashMap::from([("application", "fixture")])))]);
        let secret = (session, Vec::<u8>::new(), b"replacement fixture".to_vec(), "text/plain");
        let (item_path, _): (OwnedObjectPath, OwnedObjectPath) = collection.call("CreateItem", &(props, secret, true)).unwrap();
        assert_eq!(item_path, crate::service::item_path(LOGIN, id));

        let mut reopened = Store::open(&path, key).unwrap();
        let mut incoming = found("Login", "Before", b"unrelated fixture", 10);
        incoming.item.attributes = BTreeMap::from([("application".into(), "fixture".into())]);
        let subset_identity = identity(LOGIN, &incoming.item.label, &incoming.item.attributes);
        let recorded_old = reopened.data.deleted.contains(&old_identity);
        let recorded_subset = reopened.data.deleted.contains(&subset_identity);
        let imported = crate::import(&mut reopened, vec![incoming]);
        assert_eq!((recorded_old, recorded_subset, imported), (true, false, 1));
        reopened.heal();
        let login = reopened.collection(LOGIN).unwrap();
        assert_eq!(login.item(id).unwrap().attributes["scope"], "full");
        assert!(login.items.iter().any(|item| item.label == "Before" && item.secret.as_slice() == b"unrelated fixture"));
    }

    #[test]
    fn old_aliases_and_collection_ids_do_not_lock_out_the_keyring() {
        let temp = crate::test_dir::new("old-keyring-");
        let path = temp.path().join("secrets.store");
        let key = new_key();
        let mut store = Store::open(&path, key.clone()).unwrap();
        store.data.collections.push(Collection::new("Work files", "Work"));
        store.data.collections.push(Collection::new("Work-files", "Personal"));
        for (name, id) in [("office", "Work files"), ("other", "Work-files"), ("old alias", "Work files"), ("session", LOGIN)] {
            store.data.aliases.insert(name.into(), id.into());
        }
        for id in ["Work files", "Work-files"] {
            store.put(id, item(&[("kind", "fixture")], id.as_bytes()), false).unwrap();
        }
        store.save().unwrap();
        let first = Store::open(&path, key.clone()).unwrap();
        let second = Store::open(&path, key.clone()).unwrap();
        assert_eq!(first.data.aliases, second.data.aliases);
        second.save().unwrap();
        let reopened = Store::open(&path, key).unwrap();
        assert_eq!(first.data.aliases, reopened.data.aliases);
        assert_eq!(reopened.alias("old alias"), None);
        assert_eq!(reopened.alias("session"), None);
        for (alias, label, bytes) in [("office", "Work", b"Work files"), ("other", "Personal", b"Work-files")] {
            let id = reopened.alias(alias).unwrap();
            let collection = reopened.collection(id).unwrap();
            assert_eq!(collection.label, label);
            assert_eq!(collection.items[0].secret.as_slice(), bytes);
            assert_eq!(crate::service::collection_path(id).as_str().rsplit('/').next(), Some(id));
        }
    }

    #[test]
    fn imported_keyring_files_get_distinct_persistent_collections() {
        use std::os::unix::ffi::OsStrExt;
        let temp = crate::test_dir::new("import-keyrings-");
        let path = temp.path().join("secrets.store");
        let key = new_key();
        let mut store = Store::open(&path, key.clone()).unwrap();
        for name in [b"Work files.keyring".as_slice(), b"Work-files.keyring", b"session.keyring", b"\xfe.keyring", b"\xff.keyring"] {
            std::fs::write(temp.path().join(std::ffi::OsStr::from_bytes(name)), include_bytes!("../tests/data/gnome-login.keyring")).unwrap();
        }
        let scan = crate::legacy::open_all_in(temp.path(), "fixture password");
        assert!(scan.unopened.is_empty());
        let found = scan.keyrings.into_iter().flat_map(|k| k.items.into_iter().map(move |item| crate::gnome::Found { collection: k.id.clone(), collection_label: k.label.clone(), item }));
        assert_eq!(crate::import(&mut store, found.collect()), 15);
        store.save().unwrap();
        let reopened = Store::open(&path, key).unwrap();
        let saved: Vec<_> = reopened.data.collections.iter().filter(|c| !c.items.is_empty()).collect();
        assert_eq!(saved.len(), 5);
        for c in saved {
            assert_eq!(c.items.len(), 3);
            assert_eq!(crate::service::collection_path(&c.id).as_str().rsplit('/').next(), Some(c.id.as_str()));
        }
    }

    #[test]
    fn imported_keyrings_keep_their_own_items_when_another_file_appears() {
        let found = |name: &str, modified| found(name, "a", name.as_bytes(), modified);
        for (first, second) in [("-", "keyring_2d"), ("keyring_2d", "-")] {
            let temp = crate::test_dir::new("keyring-owner-");
            let path = temp.path().join("secrets.store");
            let key = new_key();
            let mut store = Store::open(&path, key.clone()).unwrap();
            assert_eq!(crate::import(&mut store, vec![found(first, 1)]), 1);
            let c = store.data.collections.iter_mut().find(|c| c.label == first).unwrap();
            c.items[0].secret = Zeroizing::new(b"local".to_vec());
            c.items[0].modified = 2;
            store.data.aliases.insert("office".into(), c.id.clone());
            store.save().unwrap();
            let mut store = Store::open(&path, key.clone()).unwrap();
            let mut next = vec![found(second, 3)];
            if first == "-" {
                next.push(found(first, 1));
            }
            assert_eq!(crate::import(&mut store, next), 1);
            store.save().unwrap();
            let mut store = Store::open(&path, key).unwrap();
            assert_eq!(crate::import(&mut store, vec![found(first, 1), found(second, 3)]), 0);
            let office = store.collection(store.alias("office").unwrap()).unwrap();
            assert_eq!(office.items[0].secret.as_slice(), b"local");
            let other = store.data.collections.iter().find(|c| c.label == second).unwrap();
            assert_eq!(other.items[0].secret.as_slice(), second.as_bytes());
        }
    }

    #[test]
    fn an_old_session_keyring_is_recovered_once_even_if_the_file_has_not_changed() {
        let temp = crate::test_dir::new("session-keyring-");
        let path = temp.path().join("secrets.store");
        let key = new_key();
        let mut store = Store::open(&path, key.clone()).unwrap();
        let file = temp.path().join("session.keyring");
        std::fs::write(&file, include_bytes!("../tests/data/gnome-login.keyring")).unwrap();
        std::fs::File::open(&file).unwrap().set_modified(std::time::UNIX_EPOCH).unwrap();
        let old = crate::legacy::open_all_in(temp.path(), "fixture password").keyrings;
        for item in &old[0].items {
            store.data.imported.insert(identity(SESSION, &item.label, &item.attributes), item.modified);
        }
        store.data.imported_at = Some(now());
        store.save().unwrap();
        let mut store = Store::open(&path, key.clone()).unwrap();
        let mut status = crate::Status::default();
        crate::import_keyrings(&mut store, &mut status, temp.path(), "fixture password");
        assert_eq!(status.imported, 3);
        store.save().unwrap();
        let mut store = Store::open(&path, key).unwrap();
        let recovered = store.data.collections.iter_mut().find(|c| c.items.len() == 3).unwrap();
        recovered.items.clear();
        let mut status = crate::Status::default();
        crate::import_keyrings(&mut store, &mut status, temp.path(), "fixture password");
        assert!(store.data.collections.iter().all(|c| c.items.is_empty()));
    }

    #[test]
    fn a_deleted_collection_keeps_its_id_from_a_new_file() {
        let temp = crate::test_dir::new("deleted-id-");
        let key = new_key();
        let saved = |store: &Store| store.data.collections.iter().filter(|c| !c.items.is_empty()).map(|c| (c.label.clone(), c.items[0].secret.to_vec())).collect::<Vec<_>>();
        // v2026.12.17 imported keyring_2d.keyring, and its collection was
        // deleted here. Then -.keyring arrives, and keyring_2d.keyring
        // comes back unchanged.
        let path = temp.path().join("first.store");
        let mut store = Store::open(&path, key.clone()).unwrap();
        old_import(&mut store, found("keyring_2d", "a", b"first", 1));
        store.data.collections.retain(|c| c.id != "keyring_2d");
        heal_and_save(&mut store);
        let mut store = Store::open(&path, key.clone()).unwrap();
        assert_ne!(store.new_id("keyring 2d"), "keyring_2d");
        assert_eq!(crate::import(&mut store, vec![found("-", "a", b"second", 1)]), 1);
        assert_eq!(crate::import(&mut store, vec![found("keyring_2d", "a", b"first", 1), found("-", "a", b"second", 1)]), 0);
        assert_eq!(saved(&store), [("-".to_owned(), b"second".to_vec())]);
        // The other order: v2026.12.17's raw - is repaired here and its
        // collection deleted. Then both files arrive.
        let path = temp.path().join("second.store");
        let mut store = Store::open(&path, key.clone()).unwrap();
        old_import(&mut store, found("-", "a", b"second", 1));
        heal_and_save(&mut store);
        let mut store = Store::open(&path, key.clone()).unwrap();
        store.data.collections.retain(|c| c.label != "-");
        heal_and_save(&mut store);
        let mut store = Store::open(&path, key).unwrap();
        assert_eq!(crate::import(&mut store, vec![found("keyring_2d", "a", b"first", 1), found("-", "a", b"second", 1)]), 1);
        assert_eq!(saved(&store), [("keyring_2d".to_owned(), b"first".to_vec())]);
    }

    #[test]
    fn a_local_collection_keeps_its_items_when_a_file_has_its_name() {
        let temp = crate::test_dir::new("local-id-");
        let path = temp.path().join("secrets.store");
        let key = new_key();
        let mut store = Store::open(&path, key.clone()).unwrap();
        // In v2026.12.17: work.keyring's old item was imported and its
        // collection deleted, then a local Work took the id work; a local
        // Session took session2; a local Notes got notes.keyring's old item
        // beside its own; plain.keyring's import is still as it came.
        old_import(&mut store, found("work", "old", b"file", 1));
        store.data.collections.retain(|c| c.id != "work");
        for (id, label) in [("work", "Work"), ("session2", "Session"), ("notes", "Notes")] {
            store.data.collections.push(Collection::new(id, label));
            local(&mut store, id, found(id, "note", b"local", 2).item);
        }
        old_import(&mut store, found("notes", "old", b"file", 1));
        old_import(&mut store, found("plain", "note", b"file", 1));
        heal_and_save(&mut store);
        let stems = ["work", "session2", "notes", "plain"];
        let mut store = Store::open(&path, key.clone()).unwrap();
        assert_eq!(crate::import(&mut store, stems.map(|stem| found(stem, "old", b"file", 1)).into()), 2);
        heal_and_save(&mut store);
        // The next scan brings a newer note from each file.
        let mut store = Store::open(&path, key).unwrap();
        let mut next: Vec<_> = stems.map(|stem| found(stem, "note", b"newer", 3)).into();
        next.extend(stems.map(|stem| found(stem, "old", b"file", 1)));
        assert_eq!(crate::import(&mut store, next), 4);
        for id in ["work", "session2", "notes"] {
            assert_eq!(secret(&store, id, "note"), Some(&b"local"[..]), "{id}");
            let file = store.data.collections.iter().find(|c| c.id != id && c.label == id).unwrap();
            assert_eq!(secret(&store, &file.id, "note"), Some(&b"newer"[..]), "{id}");
        }
        // The deleted old item stays deleted, and the one Notes holds stays there.
        assert!(store.data.collections.iter().flat_map(|c| &c.items).all(|i| i.label != "old" || i.secret.as_slice() == b"file"));
        assert_eq!(store.data.collections.iter().flat_map(|c| &c.items).filter(|i| i.label == "old").count(), 3);
        assert_eq!(secret(&store, "notes", "old"), Some(&b"file"[..]));
        // An import still as it came is the file's, and takes the newer note.
        assert_eq!(secret(&store, "plain", "note"), Some(&b"newer"[..]));
        assert_eq!(store.data.collections.iter().filter(|c| c.label == "plain").count(), 1);
    }

    #[test]
    fn a_downgrade_copy_merges_into_its_owner() {
        let temp = crate::test_dir::new("downgrade-");
        let key = new_key();
        let file = |kept: &[u8], time| vec![found("-", "edited", b"file", 1), found("-", "deleted", b"file", 1), found("-", "kept", kept, time)];
        // v2026.12.17 found no records under the raw name, so it imported
        // the whole file again beside the owner, after one item changed
        // there and one was added. The owner holds only what the file
        // brought, or also an item edited here.
        let again = || {
            let mut again = file(b"newer", 2);
            again.push(found("-", "added", b"file", 1));
            again
        };
        for edit in [false, true] {
            let path = temp.path().join(format!("edit {edit}.store"));
            let mut store = Store::open(&path, key.clone()).unwrap();
            assert_eq!(crate::import(&mut store, file(b"file", 1)), 3);
            let owner = store.data.collections.iter().find(|c| c.label == "-").unwrap().id.clone();
            store.data.aliases.insert("office".into(), owner.clone());
            store.collection_mut(&owner).unwrap().items.retain(|i| i.label != "deleted");
            if edit {
                let edited = store.collection_mut(&owner).unwrap().items.iter_mut().find(|i| i.label == "edited").unwrap();
                edited.secret = Zeroizing::new(b"here".to_vec());
                edited.modified = 5;
                let n = edited.id;
                store.data.serving_since = Some(1);
                store.note_changed(&owner, n);
            }
            for f in again() {
                old_import(&mut store, f);
            }
            heal_and_save(&mut store);
            let mut store = Store::open(&path, key.clone()).unwrap();
            assert!(store.data.collections.iter().all(|c| valid_alias(&c.id)));
            assert_eq!(store.alias("office"), Some(owner.as_str()));
            let bytes = |store: &Store, id: &str| ["edited", "deleted", "kept", "added"].map(|label| secret(store, id, label).map(<[u8]>::to_vec));
            let file: Vec<_> = store.data.collections.iter().filter(|c| c.label == "-").map(|c| c.id.clone()).collect();
            if edit {
                // The edit here is kept with the alias, and the copy has an
                // id of its own.
                assert_eq!(file.len(), 2);
                assert_eq!(bytes(&store, &owner), [Some(b"here".to_vec()), None, Some(b"file".to_vec()), None]);
                let copy = file.iter().find(|id| **id != owner).unwrap();
                assert_eq!(bytes(&store, copy), [None, None, Some(b"newer".to_vec()), Some(b"file".to_vec())]);
            } else {
                assert_eq!(file, std::slice::from_ref(&owner));
                assert_eq!(bytes(&store, &owner), [Some(b"file".to_vec()), None, Some(b"newer".to_vec()), Some(b"file".to_vec())]);
            }
            let items = &store.collection(&owner).unwrap().items;
            assert_eq!(items.iter().map(|i| i.id).collect::<BTreeSet<_>>().len(), items.len());
            assert_eq!(crate::import(&mut store, again()), 0);
        }
    }

    #[test]
    fn a_copy_brought_back_stays_deleted_when_deleted_again() {
        let temp = crate::test_dir::new("back-");
        let key = new_key();
        // The owner is deleted here, then v2026.12.17 imports a newer copy
        // under the raw name. The copy comes back once, and deleting it
        // here again holds when the unchanged file is read again.
        let path = temp.path().join("secrets.store");
        let mut store = Store::open(&path, key.clone()).unwrap();
        assert_eq!(crate::import(&mut store, vec![found("-", "note", b"first", 1)]), 1);
        let owner = store.data.collections.iter().find(|c| c.label == "-").unwrap().id.clone();
        store.remove_collection(&owner).unwrap();
        heal_and_save(&mut store);
        let mut store = Store::open(&path, key.clone()).unwrap();
        old_import(&mut store, found("-", "note", b"second", 2));
        heal_and_save(&mut store);
        let mut store = Store::open(&path, key.clone()).unwrap();
        assert_eq!(secret(&store, &owner, "note"), Some(&b"second"[..]));
        store.collection_mut(&owner).unwrap().items.clear();
        heal_and_save(&mut store);
        let mut store = Store::open(&path, key).unwrap();
        assert_eq!(crate::import(&mut store, vec![found("-", "note", b"second", 2)]), 0);
        assert_eq!(secret(&store, &owner, "note"), None);
    }

    #[test]
    fn a_collection_an_older_build_makes_at_a_files_id_stays_local() {
        let temp = crate::test_dir::new("made-again-");
        let key = new_key();
        let note = found("work", "note", b"", 0).item.attributes;
        // work.keyring's Old and Note are imported here. Then its collection
        // is deleted, here or by v2026.12.17 a minute later or within the
        // same second, and v2026.12.17 makes a local Work at work with the
        // alias office and one item: Plan, or Plan with Note's attributes
        // (older than the file's Note, or at its time), or a Note of its
        // own at the file's time.
        let cases = [
            ("deleted here", true, 0, "plan", false, 2),
            ("a minute later", false, 60, "plan", false, 2),
            ("the same second, older", false, 0, "plan", true, 2),
            ("the same second, at one time", false, 0, "plan", true, 3),
            ("the same second, a note of its own", false, 0, "note", true, 3),
        ];
        for (case, here, later, label, shared, time) in cases {
            let path = temp.path().join(format!("{case}.store"));
            let mut store = Store::open(&path, key.clone()).unwrap();
            store.data.serving_since = Some(1);
            assert_eq!(crate::import(&mut store, vec![found("work", "old", b"file", 1), found("work", "note", b"file", 3)]), 2, "{case}");
            let created = store.collection("work").unwrap().created;
            if here {
                store.remove_collection("work").unwrap();
            }
            heal_and_save(&mut store);
            let mut store = Store::open(&path, key.clone()).unwrap();
            if store.collection("work").is_some() {
                old_delete(&mut store, "work");
            }
            let mut work = Collection::new("work", "Work");
            work.created = created + later;
            store.data.collections.push(work);
            let mut item = found("work", label, b"local", time).item;
            if shared {
                item.attributes.clone_from(&note);
            }
            local(&mut store, "work", item);
            store.data.aliases.insert("office".into(), "work".into());
            heal_and_save(&mut store);
            // This build again: the file brings a newer Old, and holds Note
            // twice, at 2 and then at the time already copied. Then the same
            // file is read twice more.
            let file = || vec![found("work", "old", b"newer", 5), found("work", "note", b"older", 2), found("work", "note", b"file", 3)];
            let mut store = Store::open(&path, key.clone()).unwrap();
            assert_eq!(crate::import(&mut store, file()), 1, "{case}");
            for _ in 0..3 {
                assert_eq!(store.alias("office"), Some("work"), "{case}");
                let work = &store.collection("work").unwrap().items;
                assert_eq!(work.iter().map(|i| (i.label.as_str(), i.secret.as_slice())).collect::<Vec<_>>(), [(label, &b"local"[..])], "{case}");
                let own: Vec<_> = store.data.collections.iter().filter(|c| c.label == "work").collect();
                assert_eq!(own.len(), 1, "{case}");
                // The Note copied before stays deleted with its collection.
                assert_eq!(own[0].items.iter().map(|i| (i.label.as_str(), i.secret.as_slice())).collect::<Vec<_>>(), [("old", &b"newer"[..])], "{case}");
                heal_and_save(&mut store);
                store = Store::open(&path, key.clone()).unwrap();
                assert_eq!(crate::import(&mut store, file()), 0, "{case}");
            }
        }
    }

    #[test]
    fn a_raw_copy_beside_a_collection_made_again_leaves_it_local() {
        let temp = crate::test_dir::new("raw-beside-");
        let key = new_key();
        let note = found("-", "note", b"", 0).item.attributes;
        // -.keyring is imported here as keyring_2d. Its collection is
        // deleted, here or by v2026.12.17 in the same second, and
        // v2026.12.17 makes a local Keyring 2d at keyring_2d with the alias
        // office and Plan (with the file's Note's attributes after its own
        // delete, older than the file's newer Note or at its time), then
        // imports that newer Note under the raw name.
        for (case, here, time) in [("deleted here", true, 2), ("deleted there, older", false, 2), ("deleted there, at one time", false, 3)] {
            let path = temp.path().join(format!("{case}.store"));
            let mut store = Store::open(&path, key.clone()).unwrap();
            store.data.serving_since = Some(1);
            assert_eq!(crate::import(&mut store, vec![found("-", "note", b"file", 1)]), 1, "{case}");
            let owner = store.data.collections.iter().find(|c| c.label == "-").unwrap().clone();
            if here {
                store.remove_collection(&owner.id).unwrap();
            }
            heal_and_save(&mut store);
            let mut store = Store::open(&path, key.clone()).unwrap();
            if store.collection(&owner.id).is_some() {
                old_delete(&mut store, &owner.id);
            }
            let mut kept = Collection::new(&owner.id, "Keyring 2d");
            kept.created = owner.created;
            store.data.collections.push(kept);
            let mut plan = found("-", "plan", b"local", time).item;
            if !here {
                plan.attributes.clone_from(&note);
            }
            local(&mut store, &owner.id, plan);
            store.data.aliases.insert("office".into(), owner.id.clone());
            old_import(&mut store, found("-", "note", b"newer", 3));
            heal_and_save(&mut store);
            // This build opens it before any password, then saves, reopens
            // and reads the unchanged file.
            let mut store = Store::open(&path, key.clone()).unwrap();
            for scan in [false, true] {
                if scan {
                    heal_and_save(&mut store);
                    store = Store::open(&path, key.clone()).unwrap();
                    assert_eq!(crate::import(&mut store, vec![found("-", "note", b"newer", 3)]), 0, "{case}");
                }
                assert!(store.data.collections.iter().all(|c| valid_alias(&c.id)), "{case}");
                assert_eq!(store.alias("office"), Some(owner.id.as_str()), "{case}");
                assert_eq!(["plan", "note"].map(|label| secret(&store, &owner.id, label)), [Some(&b"local"[..]), None], "{case}");
                let file: Vec<_> = store.data.collections.iter().filter(|c| c.label == "-").collect();
                assert_eq!(file.len(), 1, "{case}");
                assert_eq!(secret(&store, &file[0].id, "note"), Some(&b"newer"[..]), "{case}");
            }
        }
    }

    #[test]
    fn a_file_with_an_item_twice_counts_its_newest() {
        let temp = crate::test_dir::new("twice-");
        let path = temp.path().join("secrets.store");
        let key = new_key();
        // Note at 2 and then at 3, and Pin twice at 4 with other bytes.
        let file = || vec![found("notes", "note", b"older", 2), found("notes", "note", b"newer", 3), found("notes", "pin", b"first", 4), found("notes", "pin", b"second", 4)];
        let mut store = Store::open(&path, key.clone()).unwrap();
        assert_eq!(crate::import(&mut store, file()), 2);
        assert_eq!(["note", "pin"].map(|label| secret(&store, "notes", label)), [Some(&b"newer"[..]), Some(&b"first"[..])]);
        // Both deleted here stay deleted when the file is read again.
        store.collection_mut("notes").unwrap().items.clear();
        heal_and_save(&mut store);
        let mut store = Store::open(&path, key).unwrap();
        assert_eq!(crate::import(&mut store, file()), 0);
        assert!(store.collection("notes").unwrap().items.is_empty());
    }

    #[test]
    fn a_split_keeps_the_old_id_from_other_files() {
        let temp = crate::test_dir::new("split-id-");
        let key = new_key();
        // -.keyring is imported as keyring_2d with Plan and Note, and office
        // points there. Plan is edited here, so reading the file again splits
        // it off. Then keyring_2d.keyring brings a Note with the same label
        // and attributes, newer or at the first Note's time, after the
        // edited Plan is deleted here or with Plan left there.
        for (case, time, deleted) in [("newer", 2, true), ("at one time", 1, true), ("plan left there", 1, false)] {
            let path = temp.path().join(format!("{case}.store"));
            let mut store = Store::open(&path, key.clone()).unwrap();
            let first = || vec![found("-", "plan", b"file", 1), found("-", "note", b"first", 1)];
            assert_eq!(crate::import(&mut store, first()), 2, "{case}");
            let id = store.data.collections.iter().find(|c| c.label == "-").unwrap().id.clone();
            store.data.aliases.insert("office".into(), id.clone());
            store.data.serving_since = Some(1);
            let plan = store.collection_mut(&id).unwrap().items.iter_mut().find(|i| i.label == "plan").unwrap();
            plan.secret = Zeroizing::new(b"here".to_vec());
            plan.modified = 5;
            let n = plan.id;
            store.note_changed(&id, n);
            assert_eq!(crate::import(&mut store, first()), 0, "{case}");
            if deleted {
                let c = store.collection_mut(&id).unwrap();
                let at = c.items.iter().position(|i| i.label == "plan").unwrap();
                let gone = c.items.remove(at);
                store.note_gone(&id, &gone.label, &gone.attributes);
            }
            heal_and_save(&mut store);
            let mut store = Store::open(&path, key.clone()).unwrap();
            let both = || vec![found("-", "plan", b"file", 1), found("-", "note", b"first", 1), found("keyring_2d", "note", b"second", time)];
            for _ in 0..2 {
                crate::import(&mut store, both());
                assert_eq!(store.alias("office"), Some(id.as_str()), "{case}");
                assert_eq!(secret(&store, &id, "note"), Some(&b"first"[..]), "{case}");
                let other: Vec<_> = store.data.collections.iter().filter(|c| c.label == "keyring_2d").collect();
                assert_eq!(other.len(), 1, "{case}");
                assert_eq!(secret(&store, &other[0].id, "note"), Some(&b"second"[..]), "{case}");
                heal_and_save(&mut store);
                store = Store::open(&path, key.clone()).unwrap();
            }
        }
    }

    #[test]
    fn a_collection_made_again_by_an_import_is_claimed() {
        let temp = crate::test_dir::new("claim-");
        let path = temp.path().join("secrets.store");
        let key = new_key();
        let mut store = Store::open(&path, key.clone()).unwrap();
        assert_eq!(crate::import(&mut store, vec![found("work", "note", b"1", 1)]), 1);
        // The collection and its claim from a known earlier time.
        store.collection_mut("work").unwrap().created = 7;
        let marker = store.data.imported.keys().find(|k| k.starts_with(SOURCE) && k.ends_with(":work")).unwrap().clone();
        store.data.imported.insert(marker, 7);
        heal_and_save(&mut store);
        // v2026.12.17 deletes it and leaves it absent, keeping the claim.
        let mut store = Store::open(&path, key.clone()).unwrap();
        store.data.serving_since = Some(1);
        old_delete(&mut store, "work");
        heal_and_save(&mut store);
        // The file brings the Note back, then two updates, each saved and
        // reopened.
        for (time, bytes) in [(2, b"2"), (3, b"3"), (4, b"4")] {
            let mut store = Store::open(&path, key.clone()).unwrap();
            assert_eq!(crate::import(&mut store, vec![found("work", "note", bytes, time)]), 1);
            heal_and_save(&mut store);
            let store = Store::open(&path, key.clone()).unwrap();
            assert_eq!(store.data.collections.iter().filter(|c| c.label == "work").count(), 1);
            assert_eq!(secret(&store, "work", "note"), Some(&bytes[..]));
        }
    }

    #[test]
    fn a_label_with_a_newline_keeps_its_collection() {
        let temp = crate::test_dir::new("newline-label-");
        let path = temp.path().join("secrets.store");
        let key = new_key();
        // Three versions of one item whose label has a newline, nothing
        // changed here.
        for (time, bytes) in [(1, b"1"), (2, b"2"), (3, b"3")] {
            let mut store = Store::open(&path, key.clone()).unwrap();
            assert_eq!(crate::import(&mut store, vec![found("work", "a\nb", bytes, time)]), 1);
            store.data.aliases.entry("office".into()).or_insert_with(|| "work".into());
            heal_and_save(&mut store);
            let store = Store::open(&path, key.clone()).unwrap();
            assert_eq!(store.data.collections.iter().filter(|c| c.label == "work").count(), 1);
            assert_eq!(store.alias("office"), Some("work"));
            assert_eq!(secret(&store, "work", "a\nb"), Some(&bytes[..]));
        }
    }

    #[test]
    fn a_recovered_item_takes_two_later_updates() {
        let temp = crate::test_dir::new("recovered-");
        let key = new_key();
        // -.keyring's Note is deleted here, with its collection or alone, or
        // alone and then v2026.12.17 imports a newer Note under the raw
        // name. The file brings the Note back, then two updates.
        for case in ["collection deleted here", "item deleted here", "raw copy"] {
            let path = temp.path().join(format!("{case}.store"));
            let mut store = Store::open(&path, key.clone()).unwrap();
            store.data.serving_since = Some(1);
            assert_eq!(crate::import(&mut store, vec![found("-", "plan", b"file", 1), found("-", "note", b"file", 1)]), 2, "{case}");
            let id = store.data.collections.iter().find(|c| c.label == "-").unwrap().id.clone();
            if case == "collection deleted here" {
                store.remove_collection(&id).unwrap();
            } else {
                let c = store.collection_mut(&id).unwrap();
                let at = c.items.iter().position(|i| i.label == "note").unwrap();
                let gone = c.items.remove(at);
                store.note_gone(&id, &gone.label, &gone.attributes);
            }
            let mut times = vec![2, 3, 4];
            if case == "raw copy" {
                old_import(&mut store, found("-", "plan", b"file", 1));
                old_import(&mut store, found("-", "note", b"2", 2));
                times.remove(0);
            }
            heal_and_save(&mut store);
            for time in times {
                let mut store = Store::open(&path, key.clone()).unwrap();
                let bytes = time.to_string();
                assert_eq!(crate::import(&mut store, vec![found("-", "plan", b"file", 1), found("-", "note", bytes.as_bytes(), time)]), 1, "{case}");
                heal_and_save(&mut store);
                let store = Store::open(&path, key.clone()).unwrap();
                assert_eq!(store.data.collections.iter().filter(|c| c.label == "-").map(|c| c.id.as_str()).collect::<Vec<_>>(), [id.as_str()], "{case}");
                assert_eq!(secret(&store, &id, "note"), Some(bytes.as_bytes()), "{case}");
            }
        }
    }

    #[test]
    fn a_local_item_beside_a_deleted_twin_stays_local() {
        let temp = crate::test_dir::new("twin-");
        let key = new_key();
        // work.keyring is imported here. In the same second v2026.12.17
        // deletes and makes Work again, with office, a local item with the
        // label and time of the file's item, and a second item like it that
        // it deletes. Then the file brings a newer copy.
        for label in ["note", "a\nb"] {
            let path = temp.path().join(format!("{}.store", label.replace('\n', " ")));
            let mut store = Store::open(&path, key.clone()).unwrap();
            store.data.serving_since = Some(1);
            assert_eq!(crate::import(&mut store, vec![found("work", label, b"file", 3)]), 1, "{label:?}");
            let created = store.collection("work").unwrap().created;
            heal_and_save(&mut store);
            let mut store = Store::open(&path, key.clone()).unwrap();
            old_delete(&mut store, "work");
            let mut work = Collection::new("work", "Work");
            work.created = created;
            store.data.collections.push(work);
            local(&mut store, "work", found("work", label, b"local", 3).item);
            local(&mut store, "work", found("work", label, b"twin", 3).item);
            let c = store.collection_mut("work").unwrap();
            let twin = c.items.remove(1);
            store.note_gone("work", &twin.label, &twin.attributes);
            store.data.aliases.insert("office".into(), "work".into());
            heal_and_save(&mut store);
            let mut store = Store::open(&path, key.clone()).unwrap();
            for n in [1, 0, 0] {
                assert_eq!(crate::import(&mut store, vec![found("work", label, b"newer", 5)]), n, "{label:?}");
                assert_eq!(store.alias("office"), Some("work"), "{label:?}");
                assert_eq!(secret(&store, "work", label), Some(&b"local"[..]), "{label:?}");
                let own: Vec<_> = store.data.collections.iter().filter(|c| c.label == "work").collect();
                assert_eq!(own.len(), 1, "{label:?}");
                assert_eq!(secret(&store, &own[0].id, label), Some(&b"newer"[..]), "{label:?}");
                heal_and_save(&mut store);
                store = Store::open(&path, key.clone()).unwrap();
            }
        }
    }

    /// Like `found`, but every item it makes shares the same attributes.
    fn found_alike(stem: &str, label: &str, secret: &[u8], modified: u64) -> crate::gnome::Found {
        let mut f = found(stem, label, secret, modified);
        f.item.attributes = found("", "alike", b"", 0).item.attributes;
        f
    }

    #[test]
    fn an_ambiguous_old_record_keeps_a_deletion() {
        let temp = crate::test_dir::new("ambiguous-deleted-");
        let path = temp.path().join("secrets.store");
        let key = new_key();
        // v2026.12.17 imported a.keyring's b\nc and a\nb.keyring's d. b\nc
        // was deleted from a, which keeps the alias office. The record of
        // b\nc reads as a\nb's c too.
        let mut store = Store::open(&path, key.clone()).unwrap();
        old_import(&mut store, found_alike("a", "b\nc", b"file", 1));
        old_import(&mut store, found("a\nb", "d", b"file", 1));
        store.data.serving_since = Some(1);
        let gone = store.collection_mut("a").unwrap().items.remove(0);
        store.note_gone("a", &gone.label, &gone.attributes);
        store.data.aliases.insert("office".into(), "a".into());
        heal_and_save(&mut store);
        // This build reads both files, unchanged, twice.
        let mut store = Store::open(&path, key.clone()).unwrap();
        for _ in 0..2 {
            assert_eq!(crate::import(&mut store, vec![found_alike("a", "b\nc", b"file", 1), found("a\nb", "d", b"file", 1)]), 0);
            assert!(store.data.collections.iter().flat_map(|c| &c.items).all(|i| i.label != "b\nc"));
            assert_eq!(store.data.collections.iter().flat_map(|c| &c.items).filter(|i| i.label == "d").count(), 1);
            assert_eq!(store.alias("office"), Some("a"));
            assert!(store.collection("a").unwrap().items.is_empty());
            heal_and_save(&mut store);
            store = Store::open(&path, key.clone()).unwrap();
        }
    }

    #[test]
    fn an_ambiguous_old_record_skips_a_new_files_item_until_it_changes() {
        let temp = crate::test_dir::new("ambiguous-new-");
        let path = temp.path().join("secrets.store");
        let key = new_key();
        // v2026.12.17 imported only a\nb.keyring's c. After the upgrade,
        // a.keyring arrives with b\nc: other bytes, the same attributes and
        // time, so its identity is the old record's other reading.
        let mut store = Store::open(&path, key.clone()).unwrap();
        old_import(&mut store, found_alike("a\nb", "c", b"old", 1));
        heal_and_save(&mut store);
        let old = |store: &Store| store.data.collections.iter().filter(|c| c.label == "a\nb").flat_map(|c| &c.items).map(|i| (i.label.clone(), i.secret.to_vec())).collect::<Vec<_>>();
        let new = |store: &Store| store.data.collections.iter().filter(|c| c.label == "a").flat_map(|c| &c.items).map(|i| i.secret.to_vec()).collect::<Vec<_>>();
        let mut store = Store::open(&path, key.clone()).unwrap();
        // The limit: the item is skipped, and stays only in its file.
        assert_eq!(crate::import(&mut store, vec![found_alike("a\nb", "c", b"old", 1), found_alike("a", "b\nc", b"new", 1)]), 0);
        assert_eq!(old(&store), [("c".to_owned(), b"old".to_vec())]);
        assert!(new(&store).is_empty());
        heal_and_save(&mut store);
        // Once its time changes there, it is copied.
        let mut store = Store::open(&path, key.clone()).unwrap();
        assert_eq!(crate::import(&mut store, vec![found_alike("a\nb", "c", b"old", 1), found_alike("a", "b\nc", b"newer", 2)]), 1);
        heal_and_save(&mut store);
        let store = Store::open(&path, key).unwrap();
        assert_eq!(old(&store), [("c".to_owned(), b"old".to_vec())]);
        assert_eq!(new(&store), [b"newer".to_vec()]);
    }

    #[test]
    fn old_lossy_collections_are_kept_and_each_file_read_again() {
        use std::os::unix::ffi::OsStrExt;
        let temp = crate::test_dir::new("lossy-");
        let path = temp.path().join("secrets.store");
        let files = temp.path().join("keyrings");
        std::fs::create_dir(&files).unwrap();
        let old_file = |name: &[u8], bytes: &[u8]| {
            let file = files.join(std::ffi::OsStr::from_bytes(&[name, b".keyring"].concat()));
            std::fs::write(&file, bytes).unwrap();
            std::fs::File::open(&file).unwrap().set_modified(std::time::UNIX_EPOCH).unwrap();
        };
        for name in [b"\xfe".as_slice(), b"\xff", "\u{FFFD}".as_bytes()] {
            old_file(name, include_bytes!("../tests/data/gnome-login.keyring"));
        }
        let fixture = crate::legacy::open_all_in(&files, "fixture password").keyrings.remove(0).items;
        let lossy = "\u{FFFD}";
        // v2026.12.17 put the items of every file whose lossy name is
        // U+FFFD in one collection with that id.
        let old = |store: &mut Store| {
            for item in &fixture {
                old_import(store, crate::gnome::Found { collection: lossy.into(), collection_label: lossy.into(), item: item.clone() });
            }
        };
        let kept_ids = |store: &Store| store.data.collections.iter().filter(|c| c.label == lossy).map(|c| c.id.clone()).collect::<Vec<_>>();
        let key = new_key();
        let mut store = Store::open(&path, key.clone()).unwrap();
        old(&mut store);
        old_import(&mut store, found(lossy, "local", b"here", 1));
        store.data.imported_at = Some(now());
        heal_and_save(&mut store);
        // A start without the password: a client gives the kept collection
        // an alias and deletes one of the files' items from it.
        let mut store = Store::open(&path, key.clone()).unwrap();
        let [kept] = kept_ids(&store).try_into().unwrap();
        assert!(valid_alias(&kept));
        store.data.aliases.insert("office".into(), kept.clone());
        store.collection_mut(&kept).unwrap().items.retain(|i| i.label != fixture[0].label);
        // A start whose listing fails reads nothing and keeps the retry.
        let blocked = temp.path().join("blocked");
        std::fs::write(&blocked, b"not a folder").unwrap();
        assert!(!crate::legacy::open_all_in(&blocked, "fixture password").complete);
        let before = store.data.imported_at;
        let mut status = crate::Status::default();
        crate::import_keyrings(&mut store, &mut status, &blocked, "fixture password");
        assert_eq!((status.imported, store.data.imported_at), (0, before));
        heal_and_save(&mut store);
        // A start that lists the folder reads each file as its own source,
        // but doesn't bring back what was deleted.
        let mut store = Store::open(&path, key.clone()).unwrap();
        let mut status = crate::Status::default();
        crate::import_keyrings(&mut store, &mut status, &files, "fixture password");
        assert_eq!(status.imported, 3 * (fixture.len() - 1));
        assert_eq!(store.collection(&kept).unwrap().items.len(), fixture.len());
        let own: Vec<_> = store.data.collections.iter().filter(|c| c.label != lossy && !c.items.is_empty()).collect();
        assert_eq!(own.len(), 3);
        assert!(own.iter().all(|c| c.items.len() == fixture.len() - 1));
        heal_and_save(&mut store);
        // The retry is done: an unchanged folder isn't read again.
        old_file(b"other", b"not a keyring");
        let mut store = Store::open(&path, key.clone()).unwrap();
        let mut status = crate::Status::default();
        crate::import_keyrings(&mut store, &mut status, &files, "fixture password");
        assert!(status.skipped.is_empty());
        // v2026.12.17 runs again and writes a new U+FFFD collection beside
        // the kept one, which keeps its alias.
        old(&mut store);
        heal_and_save(&mut store);
        let mut store = Store::open(&path, key.clone()).unwrap();
        let ids = kept_ids(&store);
        assert_eq!(ids.len(), 2);
        let second = ids.into_iter().find(|id| *id != kept).unwrap();
        store.data.aliases.insert("other".into(), second.clone());
        heal_and_save(&mut store);
        let mut store = Store::open(&path, key).unwrap();
        assert_eq!((store.alias("office"), store.alias("other")), (Some(kept.as_str()), Some(second.as_str())));
        assert_eq!(store.collection(&second).unwrap().items.len(), fixture.len());
        let mut status = crate::Status::default();
        crate::import_keyrings(&mut store, &mut status, &files, "fixture password");
        assert_eq!((status.imported, status.skipped), (0, vec!["other".to_owned()]));
    }

    #[test]
    fn a_record_moves_only_with_its_own_label() {
        let temp = crate::test_dir::new("newline-");
        let key = new_key();
        // v2026.12.17 imported a.keyring's b and the file a\nb's c, and b
        // was deleted here.
        let path = temp.path().join("first.store");
        let mut store = Store::open(&path, key.clone()).unwrap();
        old_import(&mut store, found("a", "b", b"file", 1));
        old_import(&mut store, found("a\nb", "c", b"file", 1));
        store.collection_mut("a").unwrap().items.clear();
        heal_and_save(&mut store);
        let mut store = Store::open(&path, key.clone()).unwrap();
        assert!(store.data.collections.iter().all(|c| valid_alias(&c.id)));
        assert_eq!(crate::import(&mut store, vec![found("a", "b", b"file", 1), found("a\nb", "c", b"file", 1)]), 0);
        assert!(store.collection("a").unwrap().items.is_empty());
        // A local collection a, and only the file a\nb imported: its record
        // reads as a's too, but proves nothing about a.
        let path = temp.path().join("second.store");
        let mut store = Store::open(&path, key.clone()).unwrap();
        store.data.collections.push(Collection::new("a", "A"));
        local(&mut store, "a", found("a", "c", b"local", 2).item);
        old_import(&mut store, found("a\nb", "c", b"file", 1));
        heal_and_save(&mut store);
        let mut store = Store::open(&path, key).unwrap();
        assert_eq!(crate::import(&mut store, vec![found("a", "c", b"newer", 3)]), 1);
        assert_eq!(secret(&store, "a", "c"), Some(&b"local"[..]));
    }

    #[test]
    fn failed_changes_do_not_reach_the_next_save() {
        use std::{collections::HashMap, fs, os::unix::fs::PermissionsExt};
        use zbus::zvariant::{OwnedObjectPath, OwnedValue, Value};

        let Some((dir, address, _bus)) = private_keyring("store::tests::failed_changes_do_not_reach_the_next_save") else { return };
        let path = dir.join("secrets.store");
        let other = dir.join("unrelated");
        fs::write(&other, b"untouched").unwrap();
        fs::set_permissions(&other, fs::Permissions::from_mode(0o644)).unwrap();
        fs::hard_link(&other, path.with_extension("store.tmp")).unwrap();
        let key = new_key();
        let mut store = Store::open(&path, key.clone()).unwrap();
        store.data.serving_since = Some(1);
        let id = store.put(LOGIN, item(&[("application", "sam")], b"one"), true).unwrap();
        store.put(LOGIN, item(&[("application", "ana")], b"two"), true).unwrap();
        store.note_changed(LOGIN, id);
        store.collection_mut(LOGIN).unwrap().modified = 1;
        store.save().unwrap();
        assert_eq!(fs::read(&other).unwrap(), b"untouched");
        assert_eq!(other.metadata().unwrap().permissions().mode() & 0o777, 0o644);
        assert_eq!(path.metadata().unwrap().permissions().mode() & 0o777, 0o600);
        let before = store.data.clone();
        let state = crate::service::State::new(store);
        let connect = || zbus::blocking::connection::Builder::address(address.as_str()).unwrap().build().unwrap();
        let server = connect();
        smol::block_on(state.export(server.inner().object_server())).unwrap();
        let client = connect();
        let item = zbus::blocking::Proxy::new(&client, server.unique_name().unwrap().to_string(), crate::service::item_path(LOGIN, id), "org.freedesktop.Secret.Item").unwrap();
        let owner = server.unique_name().unwrap().to_string();
        let service = zbus::blocking::Proxy::new(&client, owner.clone(), crate::service::ROOT, "org.freedesktop.Secret.Service").unwrap();
        let (_, session): (OwnedValue, OwnedObjectPath) = service.call("OpenSession", &("plain", Value::from(""))).unwrap();
        let login = crate::service::collection_path(LOGIN);
        let collection = zbus::blocking::Proxy::new(&client, owner.clone(), login.clone(), "org.freedesktop.Secret.Collection").unwrap();
        let put = |app: &str| {
            let attrs = Value::from(HashMap::from([("application", app)]));
            let props = HashMap::from([("org.freedesktop.Secret.Item.Attributes", attrs)]);
            let secret = (session.clone(), Vec::<u8>::new(), b"replacement".to_vec(), "text/plain");
            collection.call::<_, _, (OwnedObjectPath, OwnedObjectPath)>("CreateItem", &(props, secret, true))
        };
        let delete = || item.call::<_, _, OwnedObjectPath>("Delete", &());

        let invalid = "folder name";
        let props = HashMap::<String, Value>::new();
        let create = service.call::<_, _, (OwnedObjectPath, OwnedObjectPath)>("CreateCollection", &(props, invalid));
        let set = service.call::<_, _, ()>("SetAlias", &(invalid, &login));
        let reserved = service.call::<_, _, ()>("SetAlias", &(SESSION, &login));
        for result in [create.map(|_| ()), set, reserved] {
            assert!(matches!(&result, Err(zbus::Error::MethodError(name, ..)) if name.as_str() == "org.freedesktop.DBus.Error.InvalidArgs"), "{result:?}");
        }
        assert_eq!(state.store.lock().unwrap().data, before);

        // A directory in place of the store makes the rename fail even for root.
        let original = dir.join("original");
        fs::rename(&path, &original).unwrap();
        fs::create_dir(&path).unwrap();
        let portal = zbus::blocking::Proxy::new(&client, owner.clone(), crate::service::PORTAL_PATH, "org.freedesktop.impl.portal.Secret").unwrap();
        let out = tempfile::tempfile_in(&dir).unwrap();
        let request = (&login, "org.olo.test", zbus::zvariant::Fd::from(&out), HashMap::<String, Value>::new());
        let (code, _): (u32, HashMap<String, OwnedValue>) = portal.call("RetrieveSecret", &request).unwrap();
        assert_eq!(code, 2);
        assert_eq!(out.metadata().unwrap().len(), 0);
        assert!(matches!(put("new"), Err(zbus::Error::MethodError(..))));
        assert!(matches!(put("ana"), Err(zbus::Error::MethodError(..))));
        assert!(item.set_property("Label", "changed").is_err());
        assert!(collection.set_property("Label", "changed").is_err());
        assert!(service.call::<_, _, ()>("SetAlias", &("other", &login)).is_err());
        let props = HashMap::<String, Value>::new();
        assert!(service.call::<_, _, (OwnedObjectPath, OwnedObjectPath)>("CreateCollection", &(props, "extra")).is_err());
        assert!(collection.call::<_, _, OwnedObjectPath>("Delete", &()).is_err());
        assert!(matches!(delete(), Err(zbus::Error::MethodError(..))), "Item.Delete reported success after a failed save");
        assert_eq!(item.get_property::<String>("Label").unwrap(), "a");
        assert_eq!(state.store.lock().unwrap().data, before);
        fs::remove_dir(&path).unwrap();
        fs::rename(&original, &path).unwrap();
        assert_eq!(Store::open(&path, key.clone()).unwrap().collection(LOGIN), before.collections.first());
        assert_eq!(delete().unwrap().as_str(), "/");
        let reopened = Store::open(&path, key.clone()).unwrap();
        let items = &reopened.collection(LOGIN).unwrap().items;
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].secret.as_slice(), b"two");
        assert!(reopened.data.changed.is_empty());
        assert_eq!(reopened.data.deleted, before.changed);

        let mode = dir.metadata().unwrap().permissions();
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o300)).unwrap();
        if std::fs::File::open(&dir).is_err() {
            let result = put("published");
            fs::set_permissions(&dir, mode.clone()).unwrap();
            result.unwrap();
            let published = state.store.lock().unwrap();
            let on_disk = Store::open(&path, key).unwrap();
            assert_eq!(published.collection(LOGIN), on_disk.collection(LOGIN));
            let new = on_disk.collection(LOGIN).unwrap().items.last().unwrap();
            assert_eq!(new.attributes["application"], "published");
            drop(published);
            let added = zbus::blocking::Proxy::new(&client, owner, crate::service::item_path(LOGIN, new.id), "org.freedesktop.Secret.Item").unwrap();
            assert_eq!(added.get_property::<HashMap<String, String>>("Attributes").unwrap()["application"], "published");
        }
        fs::set_permissions(&dir, mode).unwrap();
    }

    #[test]
    fn kept_sealed_and_opened_again() {
        let folder = crate::test_dir::new("store-");
        let dir = folder.path();
        let path = dir.join("secrets.store");
        let key = new_key();
        let mut s = Store::open(&path, key.clone()).unwrap();
        assert_eq!(s.alias("default"), Some(LOGIN));
        let id = s.put(LOGIN, item(&[("application", "chrome")], b"one"), true).unwrap();
        s.put(SESSION, item(&[("x", "y")], b"gone"), true).unwrap();
        s.save().unwrap();
        let bytes = std::fs::read(&path).unwrap();
        assert!(!bytes.windows(3).any(|w| w == b"one"), "sealed");
        let again = Store::open(&path, key).unwrap();
        assert_eq!(again.collection(LOGIN).unwrap().item(id).unwrap().secret.as_slice(), b"one");
        // The session collection is kept in memory only.
        assert!(again.collection(SESSION).unwrap().items.is_empty());
        s.data.collections.retain(|c| c.id != SESSION);
        let durable = s.new_id("Session");
        s.data.collections.push(Collection::new(&durable, "Session"));
        s.put(&durable, item(&[("x", "y")], b"kept"), true).unwrap();
        s.save().unwrap();
        let restarted = Store::open(&path, s.key.clone()).unwrap();
        assert_eq!(restarted.collection(&durable).unwrap().items[0].secret.as_slice(), b"kept");
        assert!(Store::open(&path, new_key()).is_err(), "another key");
    }

    #[test]
    fn replacing_by_attributes() {
        let mut s = Store { path: PathBuf::new(), key: new_key(), data: Data::default() };
        s.data.collections.push(Collection::new(LOGIN, "Login"));
        let a = s.put(LOGIN, item(&[("k", "1")], b"a"), true).unwrap();
        let b = s.put(LOGIN, item(&[("k", "1")], b"b"), true).unwrap();
        assert_eq!(a, b);
        let c = s.put(LOGIN, item(&[("k", "1")], b"c"), false).unwrap();
        assert_ne!(a, c);
        assert_eq!(s.collection(LOGIN).unwrap().items.len(), 2);
        assert_eq!(s.collection(LOGIN).unwrap().item(a).unwrap().secret.as_slice(), b"b");
        let wanted: BTreeMap<String, String> = [("k".to_string(), "1".to_string())].into();
        assert!(s.collection(LOGIN).unwrap().items.iter().all(|i| i.matches(&wanted)));
        assert!(s.collection(LOGIN).unwrap().items.iter().all(|i| i.matches(&BTreeMap::new())));
    }

    /// gh (go-keyring) writing its token again over one copied from GNOME
    /// Keyring, which has GNOME's `xdg:schema`: replaced, as GNOME does,
    /// not added beside it; and its item gets the schema too.
    #[test]
    fn replacing_as_gnome_keyring_does() {
        let mut s = Store { path: PathBuf::new(), key: new_key(), data: Data::default() };
        s.data.collections.push(Collection::new(LOGIN, "Login"));
        let copied = s.put(LOGIN, item(&[("service", "gh:github.com"), ("username", "ben"), ("xdg:schema", GENERIC)], b"old"), true).unwrap();
        let again = s.put(LOGIN, item(&[("service", "gh:github.com"), ("username", "ben")], b"new"), true).unwrap();
        assert_eq!(copied, again);
        let c = s.collection(LOGIN).unwrap();
        assert_eq!(c.items.len(), 1);
        assert_eq!(c.item(copied).unwrap().secret.as_slice(), b"new");
        // The active account's (username "") is another item.
        let active = s.put(LOGIN, item(&[("service", "gh:github.com"), ("username", "")], b"new"), true).unwrap();
        assert_ne!(active, copied);
        assert!(s.collection(LOGIN).unwrap().items.iter().all(|i| i.attributes.get("xdg:schema").map(String::as_str) == Some(GENERIC)));
    }

    /// What Ben's store had (2026-11-06): GNOME's second "Login" copied in
    /// beside `login`, the same token item in both and twice in one (one
    /// without the schema): one collection, each item once, the newest
    /// kept and first, the default alias on `login`.
    #[test]
    fn healed() {
        let mut s = Store { path: PathBuf::new(), key: new_key(), data: Data::default() };
        s.data.serving_since = Some(1);
        s.data.collections.push(Collection::new(LOGIN, "Login"));
        s.data.collections.push(Collection::new("Login", "Login"));
        s.data.aliases.insert("default".into(), "Login".into());
        let at = |mut i: Item, t: u64| {
            i.modified = t;
            i.created = t;
            i
        };
        let gh = [("service", "gh:github.com"), ("username", "ben")];
        let gh_schema = [("service", "gh:github.com"), ("username", "ben"), ("xdg:schema", GENERIC)];
        s.put_copy(LOGIN, at(item(&gh_schema, b"older"), 20));
        s.data.collections[0].items.push(Item { id: 9, ..at(item(&gh, b"newest"), 30) });
        s.put_copy("Login", at(item(&gh_schema, b"oldest"), 10));
        s.put_copy("Login", at(item(&[("service", "gh:github.com"), ("username", ""), ("xdg:schema", GENERIC)], b"active"), 15));
        s.put_copy("Login", at(item(&[("application", "chrome"), ("xdg:schema", GENERIC)], b"chrome"), 5));
        let h = s.heal();
        assert_eq!(h.merged, ["Login"]);
        assert_eq!((h.duplicates, h.schemas), (2, 1));
        assert_eq!(s.data.collections.iter().map(|c| c.id.as_str()).collect::<Vec<_>>(), [LOGIN]);
        assert_eq!(s.alias("default"), Some(LOGIN));
        let c = s.collection(LOGIN).unwrap();
        assert_eq!(c.items.len(), 3, "{:?}", c.items.iter().map(|i| &i.attributes).collect::<Vec<_>>());
        let wanted: BTreeMap<String, String> = gh.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect();
        let found: Vec<&Item> = c.items.iter().filter(|i| i.matches(&wanted)).collect();
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].secret.as_slice(), b"newest");
        // Ids stay unique; nothing more to mend the next time.
        let mut ids: Vec<u64> = c.items.iter().map(|i| i.id).collect();
        ids.dedup();
        assert_eq!(ids.len(), 3);
        assert!(s.heal().is_empty());
        assert!(!s.data.changed.is_empty(), "what was kept goes back to GNOME Keyring");
    }

    #[test]
    fn new_ids_from_labels() {
        let mut s = Store { path: PathBuf::new(), key: new_key(), data: Data::default() };
        s.data.collections.push(Collection::new(LOGIN, "Login"));
        assert_eq!(s.new_id("My Keys!"), "my_keys_");
        assert_eq!(s.new_id("Login"), "login2");
        assert_eq!(s.new_id(""), "collection");
    }
}
