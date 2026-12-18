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
}

impl Item {
    /// Whether it has every one of `wanted` (an empty search: every item).
    pub fn matches(&self, wanted: &BTreeMap<String, String>) -> bool {
        wanted.iter().all(|(k, v)| self.attributes.get(k) == Some(v))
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
    attributes.iter().filter(|(k, _)| *k != "xdg:schema").map(|(k, v)| (k.clone(), v.clone())).collect()
}

/// An item's identity across stores (here and GNOME Keyring), for copying
/// one way and back: its collection, label and attributes.
pub fn identity(collection: &str, label: &str, attributes: &BTreeMap<String, String>) -> String {
    format!("{collection}\n{label}\n{}", serde_json::to_string(&core(attributes)).unwrap_or_default())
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

    /// Whether `item` of collection `id` is unchanged since import: its
    /// record has its time, and no item with its identity was made, changed
    /// or deleted here since.
    fn as_brought(&self, id: &str, item: &Item) -> bool {
        let key = identity(id, &item.label, &item.attributes);
        self.imported.get(&key) == Some(&item.modified) && !self.changed.contains(&key) && !self.deleted.contains(&key)
    }

    /// Whether `item` shows that collection `id` is a file's: unchanged
    /// since import, with no newline in its label, since such a record can
    /// read as another collection's.
    fn proves(&self, id: &str, item: &Item) -> bool {
        !item.label.contains('\n') && self.as_brought(id, item)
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
        let local: Vec<_> = c.items.iter().filter(|i| !self.as_brought(&c.id, i)).map(|i| core(&i.attributes)).collect();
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
                    if self.imported.get(&key) == Some(&modified) {
                        continue;
                    }
                    let wanted = core(&item.attributes);
                    match owner.items.iter_mut().find(|i| i.label == item.label && core(&i.attributes) == wanted) {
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
                    self.imported.insert(key, modified);
                }
            } else {
                // The owner's collection was deleted here, and what it held
                // then stays deleted.
                raw.items.retain(|i| self.imported.get(&identity(&new, &i.label, &i.attributes)) != Some(&i.modified));
                // An item brought back is recorded at its own time, so it
                // stays deleted if it is deleted here again.
                for i in &raw.items {
                    self.imported.insert(identity(&new, &i.label, &i.attributes), i.modified);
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

    /// While serving: item `id` of `collection` made or changed here.
    pub fn note_changed(&mut self, collection: &str, id: u64) {
        if self.data.serving_since.is_none() || collection == SESSION {
            return;
        }
        if let Some(i) = self.collection(collection).and_then(|c| c.item(id)) {
            let k = identity(collection, &i.label, &i.attributes);
            self.data.deleted.remove(&k);
            self.data.changed.insert(k);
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

    /// A copy of GNOME Keyring's `item` in `collection`: replacing the one
    /// that is it (by label and attributes but `xdg:schema`), else new.
    pub fn put_copy(&mut self, collection: &str, mut item: Item) {
        let Some(c) = self.collection_mut(collection) else { return };
        let wanted = core(&item.attributes);
        if let Some(old) = c.items.iter_mut().find(|i| i.label == item.label && core(&i.attributes) == wanted) {
            item.id = old.id;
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
        let c = self.collection_mut(collection)?;
        let t = now();
        c.modified = t;
        if replace && let Some(old) = c.items.iter_mut().find(|i| i.matches(&item.attributes)) {
            old.label = item.label;
            old.secret = item.secret;
            old.content_type = item.content_type;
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
    /// and in each collection, items that are copies of one another (the
    /// same attributes) kept once, the newest, and first, as a program
    /// taking the first found gets the newest. What it did.
    pub fn heal(&mut self) -> Healed {
        let mut h = Healed::default();
        for i in self.data.collections.iter_mut().flat_map(|c| c.items.iter_mut()) {
            if !i.attributes.contains_key("xdg:schema") {
                i.attributes.insert("xdg:schema".into(), GENERIC.into());
                h.schemas += 1;
            }
        }
        let others: Vec<String> = self.data.collections.iter().filter(|c| c.id != LOGIN && c.id.eq_ignore_ascii_case(LOGIN)).map(|c| c.id.clone()).collect();
        for id in others {
            let Some(at) = self.data.collections.iter().position(|c| c.id == id) else { continue };
            let gone = self.data.collections.remove(at);
            let mut moved = Vec::new();
            if let Some(login) = self.collection_mut(LOGIN) {
                for mut item in gone.items {
                    item.id = login.next;
                    login.next += 1;
                    moved.push(item.id);
                    login.items.push(item);
                }
                login.modified = now();
            }
            for n in moved {
                self.note_changed(LOGIN, n);
            }
            for target in self.data.aliases.values_mut() {
                if *target == id {
                    *target = LOGIN.into();
                }
            }
            h.merged.push(id);
        }
        let mut kept: Vec<(String, u64)> = Vec::new();
        for c in &mut self.data.collections {
            // Newest first, then the first of each kept.
            c.items.sort_by_key(|i| std::cmp::Reverse((i.modified, i.created, i.id)));
            let mut seen: std::collections::BTreeMap<BTreeMap<String, String>, (u64, bool)> = Default::default();
            let before = c.items.len();
            c.items.retain(|i| match seen.get_mut(&i.attributes) {
                Some((_, copies)) => {
                    *copies = true;
                    false
                }
                None => {
                    seen.insert(i.attributes.clone(), (i.id, false));
                    true
                }
            });
            h.duplicates += before - c.items.len();
            kept.extend(seen.into_values().filter(|(_, copies)| *copies).map(|(id, _)| (c.id.clone(), id)));
        }
        // (What was kept goes back to GNOME Keyring as the one to keep.)
        for (c, id) in kept {
            self.note_changed(&c, id);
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
        use std::{collections::HashMap, fs, os::unix::fs::PermissionsExt, process::Command, time::Duration};
        use zbus::zvariant::{OwnedObjectPath, OwnedValue, Value};

        const HANG_GUARD: Duration = Duration::from_secs(75);
        let Some(dir) = std::env::var_os("SECRETS_DELETE_CHILD") else {
            let folder = crate::test_dir::with_limit("delete-", 102);
            let dir = folder.path();
            let status = Command::new(std::env::current_exe().unwrap())
                .args(["--exact", "store::tests::failed_changes_do_not_reach_the_next_save", "--nocapture"])
                .env_clear()
                .env("SECRETS_DELETE_CHILD", dir)
                .env("HOME", dir)
                .env("TMPDIR", dir)
                .env("XDG_CONFIG_HOME", dir)
                .env("XDG_RUNTIME_DIR", dir)
                .env("WAYLAND_DISPLAY", "test-display")
                .env("DBUS_SYSTEM_BUS_ADDRESS", "unix:path=/nonexistent")
                .env("DBUS_SESSION_BUS_ADDRESS", format!("unix:path={}/bus", dir.display()))
                .status()
                .unwrap();
            assert!(status.success());
            return;
        };
        let (_done, guard) = std::sync::mpsc::channel::<()>();
        std::thread::spawn(move || {
            if matches!(guard.recv_timeout(HANG_GUARD), Err(std::sync::mpsc::RecvTimeoutError::Timeout)) {
                eprintln!("private Delete test stalled");
                std::process::exit(1);
            }
        });
        let dir = PathBuf::from(dir);
        let address = format!("unix:path={}/bus", dir.display());
        let mut bus = smol::block_on(olo_bus::bus::Bus::for_address(Some(&address))).unwrap();
        let _bus = smol::spawn(async move { bus.run().await.unwrap() });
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
