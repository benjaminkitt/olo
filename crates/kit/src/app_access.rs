//! Permissions a person chose to keep for one installed app. Windows share
//! the current choices. Only startup and explicit changes touch the disk.

use std::{
    collections::BTreeMap,
    fs::{self, File, Metadata},
    io::{self, Write as _},
    os::{
        fd::AsRawFd as _,
        unix::fs::{MetadataExt as _, OpenOptionsExt as _},
    },
    path::{Path, PathBuf},
    sync::{Arc, Mutex, RwLock, Weak},
    time::SystemTime,
};

use serde::{Deserialize, Serialize};

const NAME: &str = ".remembered-access.json";
const MAX_FILE: u64 = 256 * 1024;
const MAX_KEYS: usize = 256;

fn save_error() -> String {
    crate::tr!("Couldn’t save this permission.").to_owned()
}

fn changed() -> String {
    crate::tr!("This permission changed. Review it again.").to_owned()
}

fn text(s: &str) -> bool {
    !s.is_empty() && s.len() <= 256 && s.trim() == s && !s.chars().any(|c| c.is_control() || matches!(c, '\u{2028}' | '\u{2029}' | '\u{202a}'..='\u{202e}'))
}

// Match the package manifest's publisher limits. The permission book
// compares the exact publisher name and never displays it as a grant label.
fn valid_publisher(s: &str) -> bool {
    s.len() <= 256 && !s.trim().is_empty() && !s.contains(char::is_control)
}

fn key(s: &str) -> bool {
    !s.is_empty() && s.len() <= 128 && s.split(':').all(|part| !part.is_empty() && part.bytes().all(|b| b.is_ascii_alphanumeric() || b"-_.".contains(&b)))
}

fn require(ok: bool) -> io::Result<()> {
    if ok { Ok(()) } else { Err(io::ErrorKind::InvalidData.into()) }
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Identity {
    device: u64,
    inode: u64,
    created: Option<SystemTime>,
}

impl Identity {
    fn of(meta: &Metadata) -> Self {
        Self { device: meta.dev(), inode: meta.ino(), created: meta.created().ok() }
    }
}

fn owned(meta: &Metadata, mode: u32) -> bool {
    // SAFETY: geteuid reads the effective user ID without taking arguments.
    meta.uid() == unsafe { libc::geteuid() } && meta.mode() & 0o7777 == mode
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Scope {
    directory: Identity,
    profile: String,
    app: String,
    publisher: String,
    installation: [u8; 16],
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Permission {
    // Keep the epoch after revocation. A reply to an earlier prompt must
    // never authorize a later operation, even across a restart.
    epoch: u64,
    label: Option<String>,
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Choices {
    scope: Scope,
    sequence: u64,
    #[serde(default, skip_serializing_if = "zero")]
    unlisted_epoch: u64,
    keys: BTreeMap<String, Permission>,
}

fn zero(n: &u64) -> bool {
    *n == 0
}

impl Choices {
    fn epoch(&self, key: &str) -> u64 {
        self.keys.get(key).map_or(self.unlisted_epoch, |p| p.epoch)
    }
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Saved {
    format: u8,
    file: Identity,
    choices: Choices,
}

// Keep the opened directory pinned for the whole transaction, including
// the final rename. Never follow a link at the store's name.
struct Folder {
    file: File,
    id: Identity,
    pinned: PathBuf,
}

impl Folder {
    fn lock(directory: &Path) -> io::Result<Self> {
        require(directory.is_absolute() && directory.canonicalize()? == directory)?;
        let file = File::options().read(true).custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW).open(directory)?;
        file.lock()?;
        let meta = file.metadata()?;
        // A private profile can pass its group ID on to new directories.
        // Neither mode lets the group enter or list the app directory.
        require(owned(&meta, 0o700) || owned(&meta, 0o2700))?;
        let id = Identity::of(&meta);
        require(id == Identity::of(&directory.symlink_metadata()?))?;
        let pinned = PathBuf::from(format!("/proc/self/fd/{}", file.as_raw_fd()));
        Ok(Self { file, id, pinned })
    }

    fn read(&self) -> io::Result<Option<Choices>> {
        let source = match File::options().read(true).custom_flags(libc::O_PATH | libc::O_NOFOLLOW).open(self.pinned.join(NAME)) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
            result => result?,
        };
        let meta = source.metadata()?;
        require(meta.is_file() && owned(&meta, 0o600) && meta.nlink() == 1)?;
        let bytes = olo_files::file::read_bounded(File::open(format!("/proc/self/fd/{}", source.as_raw_fd()))?, MAX_FILE)?;
        let saved: Saved = serde_json::from_slice(&bytes)?;
        let choices = &saved.choices;
        require(saved.format == 1 && text(&choices.scope.profile) && text(&choices.scope.app) && valid_publisher(&choices.scope.publisher))?;
        // A restored installation has both a new directory and a new
        // file. A replacement file inside the original directory is
        // suspect, as is the original file moved to another directory.
        require((saved.file == Identity::of(&meta)) == (choices.scope.directory == self.id))?;
        require(choices.unlisted_epoch <= choices.sequence && choices.sequence < u64::MAX)?;
        require(choices.keys.len() <= MAX_KEYS && choices.keys.iter().all(|(name, p)| key(name) && p.epoch <= choices.sequence && p.label.as_deref().map_or(p.epoch != 0, text)))?;
        // The writer emits one canonical encoding. Duplicate keys, missing
        // fields and trailing data cannot change the meaning on a reload.
        require(serde_json::to_vec(&saved)? == bytes)?;
        Ok(Some(saved.choices))
    }

    fn write(&self, choices: Choices) -> io::Result<Choices> {
        let random = getrandom::u64().map_err(|_| io::ErrorKind::Other)?;
        let temp = self.pinned.join(format!(".app-access-{random:016x}.tmp"));
        let mut file = File::options().write(true).create_new(true).mode(0o600).open(&temp)?;
        let target = self.pinned.join(NAME);
        let result = (|| {
            let meta = file.metadata()?;
            require(owned(&meta, 0o600))?;
            let saved = Saved { format: 1, file: Identity::of(&meta), choices };
            let bytes = serde_json::to_vec(&saved)?;
            require(bytes.len() as u64 <= MAX_FILE)?;
            file.write_all(&bytes)?;
            file.sync_all()?;
            fs::rename(&temp, &target)?;
            if let Err(error) = self.file.sync_all() {
                let _ = fs::remove_file(&target);
                return Err(error);
            }
            Ok(saved.choices)
        })();
        if result.is_err() {
            let _ = fs::remove_file(temp);
        }
        result
    }
}

type Notify = Arc<dyn Fn() + Send + Sync>;

struct Store {
    path: PathBuf,
    current: RwLock<Option<Arc<Choices>>>,
    observer: Mutex<Option<Notify>>,
}

// A later open in the same process sees and revokes the very same grants.
// Weak references keep neither the app nor its observer alive.
static STORES: Mutex<BTreeMap<PathBuf, Weak<Store>>> = Mutex::new(BTreeMap::new());

impl Store {
    fn snapshot(&self) -> Option<Arc<Choices>> {
        self.current.read().unwrap_or_else(|e| e.into_inner()).clone()
    }

    fn replace(&self, next: Option<Choices>) -> bool {
        let mut current = self.current.write().unwrap_or_else(|e| e.into_inner());
        if current.is_none() || current.as_deref() == next.as_ref() {
            return false;
        }
        *current = next.map(Arc::new);
        true
    }

    fn notify(&self) {
        let notify = self.observer.lock().unwrap_or_else(|e| e.into_inner()).clone();
        if let Some(notify) = notify {
            notify();
        }
    }
}

/// The default is inert. Private windows and previews use it even when the
/// ordinary host remembers choices for the same app.
#[derive(Clone, Default)]
pub struct RememberedAccess(Option<Arc<Store>>);

impl RememberedAccess {
    /// Open an existing private installation from a trusted host.
    pub fn open(directory: &Path, profile: &str, app: &str, publisher: &str) -> Self {
        if !text(profile) || !text(app) || !valid_publisher(publisher) {
            return Self::default();
        }
        let mut notify = None;
        let result = (|| -> io::Result<Self> {
            let folder = Folder::lock(directory)?;
            let stored = folder.read()?;
            if stored.as_ref().is_some_and(|saved| saved.scope.app != app || saved.scope.publisher != publisher) {
                return Ok(Self::default());
            }
            let choices = if let Some(saved) = stored.filter(|s| s.scope.directory == folder.id) {
                if saved.scope.profile != profile {
                    return Ok(Self::default());
                }
                saved
            } else {
                // A copy starts with its own token and no access. Never
                // write over a valid original for another profile.
                let mut installation = [0; 16];
                getrandom::fill(&mut installation).map_err(|_| io::ErrorKind::Other)?;
                let scope = Scope { directory: folder.id.clone(), profile: profile.into(), app: app.into(), publisher: publisher.into(), installation };
                folder.write(Choices { scope, sequence: 0, unlisted_epoch: 0, keys: BTreeMap::new() })?
            };
            let mut stores = STORES.lock().unwrap_or_else(|e| e.into_inner());
            stores.retain(|_, weak| weak.strong_count() != 0);
            if let Some(store) = stores.get(directory).and_then(Weak::upgrade) {
                if let Some(old) = store.snapshot()
                    && old.scope == choices.scope
                {
                    require(choices.sequence > old.sequence || *old == choices)?;
                    if store.replace(Some(choices)) {
                        notify = Some(store.clone());
                    }
                    return Ok(Self(Some(store)));
                }
                if store.replace(None) {
                    notify = Some(store);
                }
            }
            let store = Arc::new(Store { path: directory.into(), current: RwLock::new(Some(Arc::new(choices))), observer: Mutex::new(None) });
            stores.insert(directory.into(), Arc::downgrade(&store));
            Ok(Self(Some(store)))
        })();
        if result.is_err() {
            notify = Self::forget(directory);
        }
        if let Some(store) = notify {
            store.notify();
        }
        result.unwrap_or_default()
    }

    fn forget(directory: &Path) -> Option<Arc<Store>> {
        let store = STORES.lock().unwrap_or_else(|e| e.into_inner()).remove(directory)?.upgrade()?;
        store.replace(None).then_some(store)
    }

    pub fn enabled(&self) -> bool {
        self.0.as_ref().is_some_and(|s| s.snapshot().is_some())
    }

    /// Bind a native service receipt to this installation. A copy or a
    /// reinstall must ask again, even if the app and publisher match.
    pub fn installation(&self) -> Option<[u8; 16]> {
        self.0.as_ref()?.snapshot().map(|choices| choices.scope.installation)
    }

    pub fn allows(&self, key: &str) -> bool {
        self.0.as_ref().and_then(|s| s.snapshot()).is_some_and(|choices| choices.keys.get(key).is_some_and(|p| p.label.is_some()))
    }

    pub fn epoch(&self, key: &str) -> u64 {
        let Some(store) = &self.0 else { return 0 };
        store.snapshot().map_or(u64::MAX, |choices| choices.epoch(key))
    }

    pub fn list(&self) -> Vec<(String, String)> {
        let Some(choices) = self.0.as_ref().and_then(|s| s.snapshot()) else { return Vec::new() };
        choices.keys.iter().filter_map(|(key, p)| p.label.as_ref().map(|label| (key.clone(), label.clone()))).collect()
    }

    pub fn on_change(&self, notify: impl Fn() + Send + Sync + 'static) {
        if let Some(store) = &self.0 {
            *store.observer.lock().unwrap_or_else(|e| e.into_inner()) = Some(Arc::new(notify));
        }
    }

    pub fn remember(&self, key: &str, label: &str) -> Result<(), String> {
        self.remember_at(key, label, self.epoch(key))
    }

    pub fn remember_at(&self, key: &str, label: &str, epoch: u64) -> Result<(), String> {
        self.change(key, Some(label), Some(epoch))
    }

    pub fn revoke(&self, key: &str) -> Result<(), String> {
        self.change(key, None, None)
    }

    pub fn revoke_at(&self, key: &str, epoch: u64) -> Result<(), String> {
        self.change(key, None, Some(epoch))
    }

    fn change(&self, name: &str, label: Option<&str>, expected: Option<u64>) -> Result<(), String> {
        let store = self.0.as_ref().ok_or_else(save_error)?;
        if !key(name) || label.is_some_and(|label| !text(label)) {
            return Err(save_error());
        }
        let mut notify = false;
        let mut full = false;
        let result = (|| -> io::Result<bool> {
            let folder = Folder::lock(&store.path)?;
            let cached = store.snapshot().ok_or(io::ErrorKind::InvalidData)?;
            let mut choices = folder.read()?.ok_or(io::ErrorKind::InvalidData)?;
            require(choices.scope.directory == folder.id && choices.scope == cached.scope && (choices.sequence > cached.sequence || choices == *cached))?;
            let epoch = choices.epoch(name);
            if expected.is_some_and(|e| e != epoch) {
                notify = store.replace(Some(choices));
                return Ok(false);
            }
            if choices.keys.len() == MAX_KEYS && !choices.keys.contains_key(name) {
                // Old certificate keys can fill the store. Keep every
                // active choice, and move unlisted keys beyond any epoch
                // a waiting question could have captured.
                choices.keys.retain(|_, p| p.label.is_some());
                if choices.keys.len() == MAX_KEYS {
                    full = true;
                    notify = store.replace(Some(choices));
                    return Err(io::ErrorKind::StorageFull.into());
                }
                choices.unlisted_epoch = choices.sequence + 1;
            }
            let permission = choices.keys.entry(name.to_owned()).or_insert(Permission { epoch, label: None });
            if label.is_some() && permission.label.as_deref() == label {
                notify = store.replace(Some(choices));
                return Ok(true);
            }
            // A confirmation naming an earlier choice cannot revoke a
            // replacement with a different label.
            if label.is_none() || permission.label.is_some() {
                permission.epoch = epoch.checked_add(1).filter(|n| *n != u64::MAX).ok_or(io::ErrorKind::InvalidData)?;
            }
            permission.label = label.map(str::to_owned);
            choices.sequence += 1;
            require(choices.sequence < u64::MAX)?;
            notify = store.replace(Some(folder.write(choices)?));
            Ok(true)
        })();
        if result.is_err() && !full {
            notify = store.replace(None);
        }
        if notify {
            store.notify();
        }
        match result {
            Ok(true) => Ok(()),
            Ok(false) => Err(changed()),
            Err(_) => Err(save_error()),
        }
    }

    /// Uninstalling retires every open handle, even if another copy of the
    /// app will shortly occupy the same folder.
    pub fn clear(directory: &Path) -> Result<(), String> {
        let mut notify = None;
        let result = (|| -> io::Result<()> {
            let folder = Folder::lock(directory)?;
            notify = Self::forget(directory);
            match fs::remove_file(folder.pinned.join(NAME)) {
                Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
                Err(e) => Err(e),
                Ok(()) => folder.file.sync_all(),
            }
        })();
        if result.is_err() && notify.is_none() {
            notify = Self::forget(directory);
        }
        if let Some(store) = notify {
            store.notify();
        }
        match result {
            Err(e) if e.kind() != io::ErrorKind::NotFound => Err(save_error()),
            _ => Ok(()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{NAME, RememberedAccess};
    use std::{
        fs,
        os::unix::fs::{MetadataExt as _, PermissionsExt as _, symlink},
        path::Path,
        sync::mpsc,
    };

    fn open(dir: &Path) -> RememberedAccess {
        RememberedAccess::open(dir, "art", "reports", "olo")
    }

    #[test]
    fn existing_windows_and_restarts_see_revocation_before_any_late_answers() {
        let folder = crate::test_dir::new("app-access");
        let dir = folder.path();
        let access = open(dir);
        let other = open(dir);
        let key = "agent:edit:set-range";
        let before = access.epoch(key);
        let (send, notices) = mpsc::channel();
        let window = access.clone();
        access.on_change(move || send.send(window.list()).unwrap());
        other.remember_at(key, "Edit cells", before).unwrap();
        assert_eq!(notices.try_recv().unwrap(), [(key.to_owned(), "Edit cells".to_owned())]);
        assert!(access.allows(key));
        other.remember(key, "Edit cells").unwrap();
        assert!(notices.try_recv().is_err());
        access.revoke_at(key, before).unwrap();
        assert!(notices.try_recv().unwrap().is_empty());
        assert!(!other.allows(key));
        let revoked = other.epoch(key);
        assert_ne!(revoked, before);
        assert!(other.remember_at(key, "Edit cells", before).is_err());
        assert_eq!(other.epoch("agent:inspect"), 0);
        access.on_change(|| {});
        drop((access, other));

        let fresh = open(dir);
        assert_eq!(fresh.epoch(key), revoked);
        assert!(!fresh.allows(key));
        fresh.remember_at(key, "Edit cells", revoked).unwrap();
        fresh.remember(key, "Edit a selected range").unwrap();
        assert!(fresh.revoke_at(key, revoked).is_err());
        assert_eq!(fresh.list(), [(key.to_owned(), "Edit a selected range".to_owned())]);
        let private = RememberedAccess::default();
        assert!(!private.enabled() && !private.allows(key) && private.list().is_empty());
        assert!(private.remember(key, "Edit cells").is_err());
    }

    #[test]
    fn remembered_choices_require_the_exact_publisher_after_reopening() {
        for (publisher, other) in [("Studio ", "Studio"), ("Studio", "Studio "), ("East\u{2028}Studio", "East Studio")] {
            let folder = crate::test_dir::new("access-publisher");
            let open = |app: &str, name: &str| RememberedAccess::open(folder.path(), "art", app, name);
            for invalid in ["", "   ", "Studio\n"] {
                assert!(!open("reports", invalid).enabled());
            }
            let key = "model:tables";
            open("reports", publisher).remember(key, "Tables").unwrap();
            assert!(!open("reports", other).enabled());
            assert!(!open("invoices", publisher).enabled());
            assert!(open("reports", publisher).allows(key));
        }
    }

    #[test]
    fn concurrent_grants_merge_and_revocation_wins_a_race_with_a_waiting_prompt() {
        let folder = crate::test_dir::new("access-overlap");
        let dir = folder.path();
        let window = open(dir);
        let delayed = open(dir);
        let permit = delayed.epoch("activity:live");
        std::thread::scope(|scope| {
            scope.spawn(|| window.remember("model:tables", "Edit tables").unwrap());
            scope.spawn(|| delayed.remember("agent:inspect", "Inspect records").unwrap());
            scope.spawn(|| window.revoke("activity:live").unwrap());
            scope.spawn(|| {
                let _ = delayed.remember_at("activity:live", "Live readings", permit);
            });
        });
        assert!(!delayed.allows("activity:live"));
        drop((window, delayed));
        let reopened = open(dir);
        assert!(reopened.allows("agent:inspect") && reopened.allows("model:tables"));
        assert!(!reopened.allows("activity:live"));
        assert_ne!(reopened.epoch("activity:live"), permit);
    }

    #[test]
    fn permissions_stay_with_the_private_installation_and_clear_retires_old_handles() {
        let original = crate::test_dir::new("access-original");
        let copy = crate::test_dir::new("access-copy");
        let dir = original.path();
        let access = open(dir);
        let key = "capture:preview";
        let installation = access.installation().unwrap();
        access.remember(key, "Capture a preview").unwrap();
        let file = dir.join(NAME);
        assert_eq!(file.metadata().unwrap().mode() & 0o777, 0o600);
        fs::copy(&file, copy.path().join(NAME)).unwrap();
        let copied = RememberedAccess::open(copy.path(), "office", "reports", "olo");
        assert!(copied.enabled() && !copied.allows(key));
        assert_ne!(copied.installation().unwrap(), installation);
        copied.remember("agent:inspect", "Read cells").unwrap();
        drop(copied);
        let reopened = RememberedAccess::open(copy.path(), "office", "reports", "olo");
        assert!(reopened.allows("agent:inspect") && !reopened.allows(key));
        assert!(!access.allows("agent:inspect"));
        for (profile, app, publisher) in [("home", "reports", "olo"), ("art", "other", "olo"), ("art", "reports", "local")] {
            assert!(!RememberedAccess::open(dir, profile, app, publisher).allows(key));
        }
        assert!(open(dir).allows(key) && access.allows(key));
        assert_eq!(open(dir).installation(), Some(installation));
        RememberedAccess::clear(dir).unwrap();
        assert_eq!(access.installation(), None);
        let replacement = open(dir);
        assert_ne!(replacement.installation().unwrap(), installation);
        assert!(replacement.enabled() && !replacement.allows(key));
        assert!(!access.allows(key));
        assert!(access.remember_at(key, "Capture a preview", 0).is_err());
        assert!(!replacement.allows(key));
    }

    #[test]
    fn retired_certificate_keys_make_room_without_reviving_old_prompts() {
        let folder = crate::test_dir::new("access-rotation");
        let dir = folder.path();
        let access = open(dir);
        let host = |n: usize| format!("rdp:v1:view:{n:064x}");
        for n in 0..super::MAX_KEYS {
            access.remember(&host(n), "View a remote desktop").unwrap();
        }
        let fresh = host(super::MAX_KEYS);
        assert!(access.remember(&fresh, "View the new desktop").is_err());
        let original = access.epoch(&host(0));
        let retained = access.epoch(&host(1));
        access.revoke(&host(0)).unwrap();
        let revoked = access.epoch(&host(0));
        access.remember(&fresh, "View the new desktop").unwrap();
        drop(access);

        let reopened = open(dir);
        assert!(reopened.allows(&fresh) && reopened.allows(&host(1)));
        assert_eq!(reopened.epoch(&host(1)), retained);
        assert!(reopened.epoch(&host(0)) > revoked);
        reopened.revoke(&host(1)).unwrap();
        for stale in [original, revoked] {
            assert!(reopened.remember_at(&host(0), "View the old desktop", stale).is_err());
        }
        assert!(!reopened.allows(&host(0)));
        reopened.remember(&host(0), "View the old desktop").unwrap();
        assert!(reopened.allows(&host(0)));
    }

    #[test]
    fn a_private_app_directory_can_inherit_its_group_but_must_deny_group_access() {
        let root = crate::test_dir::new("inherited-group");
        let dir = root.path();
        fs::set_permissions(dir, fs::Permissions::from_mode(0o2700)).unwrap();
        let key = "model:tables";
        open(dir).remember(key, "Tables").unwrap();
        assert!(open(dir).allows(key));
        fs::set_permissions(dir, fs::Permissions::from_mode(0o2710)).unwrap();
        assert!(!open(dir).enabled());
        fs::set_permissions(dir, fs::Permissions::from_mode(0o700)).unwrap();
        fs::set_permissions(dir.join(NAME), fs::Permissions::from_mode(0o640)).unwrap();
        assert!(!open(dir).enabled());
    }

    #[test]
    fn corrupt_replaced_and_linked_stores_fail_closed_without_changing_the_target() {
        let folder = crate::test_dir::new("invalid-access");
        let dir = folder.path();
        let file = dir.join(NAME);
        let access = open(dir);
        access.remember("agent:inspect", "Read cells").unwrap();
        assert!(access.remember("agent:inspect", "Read\ncells").is_err());
        assert!(access.remember("model:/tmp", "Read cells").is_err());
        assert!(access.remember("agent:edit", &"x".repeat(257)).is_err());
        fs::write(&file, b"{").unwrap();
        assert!(!open(dir).enabled());
        assert!(!access.allows("agent:inspect"));
        assert!(access.remember("agent:edit", "Edit cells").is_err());
        assert_eq!(fs::read(&file).unwrap(), b"{");
        RememberedAccess::clear(dir).unwrap();
        let replacement = open(dir);
        replacement.remember("model:tables", "Edit tables").unwrap();
        fs::remove_file(&file).unwrap();
        assert!(replacement.revoke("model:tables").is_err());
        assert!(!replacement.allows("model:tables"));
        let owner = open(dir);
        owner.remember("agent:edit", "Allow edits").unwrap();
        let swapped = dir.join("copy");
        fs::copy(&file, &swapped).unwrap();
        fs::rename(&swapped, &file).unwrap();
        assert!(!open(dir).enabled() && !owner.allows("agent:edit"));
        RememberedAccess::clear(dir).unwrap();
        let next = open(dir);
        let other = dir.join("private-note");
        fs::write(&other, b"Keep this note").unwrap();
        fs::remove_file(&file).unwrap();
        symlink(&other, &file).unwrap();
        assert!(next.remember("model:tables", "Edit tables").is_err());
        assert!(!open(dir).enabled());
        assert_eq!(fs::read(&other).unwrap(), b"Keep this note");
        fs::remove_file(&file).unwrap();
        assert!(open(dir).enabled());
        fs::set_permissions(&file, fs::Permissions::from_mode(0o644)).unwrap();
        assert!(!open(dir).enabled());
    }
}
