//! Profile names and the default live in one file. The original profile
//! predates that file and keeps its directory even when the default changes.

use olo_browser_engine::Backend;
use olo_kit_base::store;
use rustix::fs::{Mode, OFlags, open};
use serde::{Deserialize, Serialize};
use std::{
    collections::HashSet,
    fs::{self, DirBuilder, File, Permissions},
    io::{self, Read, Write},
    os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt},
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};

const VERSION: u32 = 1;
const ORIGINAL: &str = "original";

/// How long an edit tries for the Profiles folder's lock. Another copy of
/// Browser holds it across several syncs to disk while it makes a
/// profile, which took longer than 250 ms on a busy computer. Only the
/// edit's own thread waits here, so it waits as long as a person would.
#[cfg(not(test))]
const LOCK_PATIENCE: Duration = Duration::from_secs(5);
/// A test of a held lock doesn't sit through the wait a person gets.
#[cfg(test)]
const LOCK_PATIENCE: Duration = Duration::from_millis(20);

#[derive(Clone, Debug, Eq, PartialEq, Hash, Ord, PartialOrd, Serialize, Deserialize)]
#[serde(try_from = "String")]
pub struct Id(String);

impl Id {
    pub fn original() -> Self {
        Self(ORIGINAL.into())
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }

    fn random() -> io::Result<Self> {
        let mut bytes = [0; 16];
        getrandom::fill(&mut bytes).map_err(|_| io::Error::other("Cannot generate a Browser profile ID"))?;
        Ok(Self(format!("{:032x}", u128::from_le_bytes(bytes))))
    }
}

impl TryFrom<String> for Id {
    type Error = &'static str;

    fn try_from(id: String) -> Result<Self, Self::Error> {
        if id == ORIGINAL || (id.len() == 32 && id.bytes().all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())) { Ok(Self(id)) } else { Err("Invalid Browser profile ID") }
    }
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Entry {
    pub id: Id,
    pub name: Option<String>,
    pub archived: bool,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Index {
    version: u32,
    pub default: Id,
    pub profiles: Vec<Entry>,
}

impl Default for Index {
    fn default() -> Self {
        Self { version: VERSION, default: Id::original(), profiles: vec![Entry { id: Id::original(), name: None, archived: false }] }
    }
}

fn valid_name(name: &str) -> bool {
    !name.trim().is_empty() && !name.chars().any(char::is_control)
}

impl Index {
    fn active(&self, id: &Id) -> bool {
        self.profiles.iter().any(|p| &p.id == id && !p.archived)
    }

    fn validate(&self) -> io::Result<()> {
        let mut ids = HashSet::new();
        if self.version != VERSION
            || !self.active(&Id::original())
            || !self.active(&self.default)
            || self.profiles.iter().any(|p| !ids.insert(&p.id) || !p.name.as_deref().map_or(p.id.as_str() == ORIGINAL, valid_name))
        {
            return Err(io::Error::other("Invalid or unsupported Browser profile list"));
        }
        Ok(())
    }

    fn entry(&mut self, id: &Id) -> io::Result<&mut Entry> {
        self.profiles.iter_mut().find(|p| &p.id == id).ok_or_else(|| io::ErrorKind::NotFound.into())
    }
}

pub enum Edit {
    Create(String),
    Rename(Id, String),
    SetDefault(Id),
    SetArchived(Id, bool),
    Erase(Id),
}

/// A private window holds its parent's lease too. The last window, Hub
/// and library writer must all let go before the folder can be removed.
#[derive(Clone)]
pub struct Folder {
    pub id: Id,
    pub root: PathBuf,
    pub screen: Option<String>,
    _lease: Option<Arc<File>>,
}

impl Folder {
    /// Both engines share Browser's library. Each keeps its own site data.
    pub fn engine_profile(&self, backend: Backend) -> PathBuf {
        self.root.join(match backend {
            Backend::Ladybird => "Profile",
            Backend::Chromium => "Chromium",
        })
    }

    /// Earlier releases followed links to a disk holding the desktop's
    /// Browser folder or cache. Only the original profile keeps that layout.
    pub fn may_be_linked(&self) -> bool {
        self.screen.is_none() && self.id.as_str() == ORIGINAL
    }
}

#[derive(Clone)]
pub struct Home {
    root: PathBuf,
    screen: Option<String>,
}

fn regular(path: &Path) -> io::Result<File> {
    let file = File::from(open(path, OFlags::RDONLY | OFlags::CLOEXEC | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::NOCTTY, Mode::empty())?);
    if !file.metadata()?.is_file() {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    Ok(file)
}

fn directory(path: &Path) -> io::Result<File> {
    Ok(File::from(open(path, OFlags::RDONLY | OFlags::CLOEXEC | OFlags::NOFOLLOW | OFlags::DIRECTORY, Mode::empty())?))
}

fn present(path: &Path, dir: bool) -> io::Result<bool> {
    match path.symlink_metadata() {
        Ok(m) if (dir && m.is_dir()) || (!dir && m.is_file()) => Ok(true),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e),
        _ => Err(io::Error::other("Unexpected entry in Browser profile")),
    }
}

impl Home {
    pub fn current() -> io::Result<Self> {
        let Some(name) = std::env::var_os("OLO_SCREEN").filter(|n| !n.is_empty()) else {
            return Ok(Self { root: olo_xdg::data_dir().join("Browser"), screen: None });
        };
        let name = name.into_string().map_err(|_| io::ErrorKind::InvalidInput)?;
        if name.len() > 40 || !name.as_bytes()[0].is_ascii_alphanumeric() || !name.bytes().all(|c| c.is_ascii_alphanumeric() || matches!(c, b'-' | b'_')) {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "Invalid Agent Screen name"));
        }
        let screen = olo_xdg::screens_state_dir().join(&name);
        present(&screen, true)?;
        Ok(Self { root: screen.join("browser"), screen: Some(name) })
    }

    pub fn screen(&self) -> Option<&str> {
        self.screen.as_deref()
    }

    /// The command line and launch listener read on their own threads.
    /// A screen has exactly one profile and never reads the desktop list.
    pub fn list(&self) -> io::Result<Index> {
        if self.screen.is_some() {
            present(&self.root, true)?;
            return Ok(Index::default());
        }
        let file = match regular(&self.root.join("Profiles.json")) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Index::default()),
            result => result?,
        };
        let index: Index = serde_json::from_reader(io::BufReader::new(file))?;
        index.validate()?;
        Ok(index)
    }

    fn path(&self, id: &Id) -> PathBuf {
        self.root.join("Profiles").join(id.as_str())
    }

    fn lease(&self, id: &Id, exclusive: bool) -> io::Result<File> {
        let root = self.path(id);
        directory(&self.root.join("Profiles"))?;
        directory(&root)?;
        let file = regular(&root.join("Identity"))?;
        if exclusive {
            file.try_lock()?;
        } else {
            file.try_lock_shared()?;
        }
        let mut identity = String::new();
        (&file).take(33).read_to_string(&mut identity)?;
        if identity != id.as_str() {
            return Err(io::Error::other("Browser profile changed on disk"));
        }
        Ok(file)
    }

    fn exclusive(&self, id: &Id) -> io::Result<(File, File)> {
        let identity = self.lease(id, true)?;
        // The writer for LightSites.json locks the directory through
        // the rename. Leave the profile in place until that write ends.
        let folder = directory(&self.path(id))?;
        folder.try_lock()?;
        Ok((identity, folder))
    }

    pub fn select(&self, requested: Option<&Id>) -> io::Result<Folder> {
        let index = self.list()?;
        let id = requested.unwrap_or(&index.default);
        if !index.active(id) {
            return Err(io::Error::new(io::ErrorKind::NotFound, "Browser profile is unavailable"));
        }
        let (root, lease) = if id.as_str() == ORIGINAL {
            (self.root.clone(), None)
        } else {
            let lease = self.lease(id, false)?;
            // The profile could have been archived between reading the
            // default and taking the shared lock.
            if !self.list()?.active(id) {
                return Err(io::ErrorKind::NotFound.into());
            }
            (self.path(id), Some(Arc::new(lease)))
        };
        let folder = Folder { id: id.clone(), root, screen: self.screen.clone(), _lease: lease };
        if !folder.may_be_linked() {
            for file in ["Library.sqlite", "Library.sqlite-shm", "Library.sqlite-wal", "Library.sqlite-journal", "LightSites.json"] {
                present(&folder.root.join(file), false)?;
            }
            let ladybird = folder.engine_profile(Backend::Ladybird);
            if present(&ladybird, true)? {
                for child in ["config", "data", "cache", "runtime"] {
                    present(&ladybird.join(child), true)?;
                }
                present(&ladybird.join("OloProfile"), false)?;
                present(&ladybird.join("data/Ladybird.db"), false)?;
            }
            let chromium = folder.engine_profile(Backend::Chromium);
            if present(&chromium, true)? {
                present(&chromium.join("OloProfile"), false)?;
                present(&chromium.join("Local State"), false)?;
                if present(&chromium.join("Default"), true)? {
                    for child in ["Cache", "Network", "Local Storage", "Session Storage", "IndexedDB", "Service Worker"] {
                        present(&chromium.join("Default").join(child), true)?;
                    }
                    for file in ["Preferences", "Cookies", "Network/Cookies"] {
                        present(&chromium.join("Default").join(file), false)?;
                    }
                }
            }
        }
        Ok(folder)
    }

    /// Complete the file operation on a worker even when several callers
    /// change the list together. The caller can post the result to its looper.
    pub fn edit(&self, edit: Edit, done: impl FnOnce(io::Result<Index>) + Send + 'static) -> io::Result<()> {
        let home = self.clone();
        std::thread::Builder::new().name("Browser profiles".into()).spawn(move || done(home.apply(edit)))?;
        Ok(())
    }

    fn apply(&self, edit: Edit) -> io::Result<Index> {
        if self.screen.is_some() {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        let profiles = self.root.join("Profiles");
        DirBuilder::new().recursive(true).mode(0o700).create(&profiles)?;
        let lock = directory(&profiles)?;
        // A stopped copy of Browser can hold this lock for good. Every
        // edit ends, with the list as it was, so its caller can say so.
        if matches!(edit, Edit::Erase(_)) {
            lock.try_lock()?;
        } else if !store::lock_folder(&lock, LOCK_PATIENCE)? {
            return Err(io::ErrorKind::WouldBlock.into());
        }
        let mut index = self.list()?;
        let mut creating = None;
        let mut exclusive = None;
        match edit {
            Edit::Create(name) => {
                let id = Id::random()?;
                index.profiles.push(Entry { id: id.clone(), name: Some(name), archived: false });
                creating = Some(id);
            }
            Edit::Rename(id, name) => index.entry(&id)?.name = Some(name),
            Edit::SetDefault(id) => {
                self.select(Some(&id))?;
                index.default = id;
            }
            Edit::SetArchived(id, archived) => {
                if id.as_str() == ORIGINAL || id == index.default {
                    return Err(io::ErrorKind::InvalidInput.into());
                }
                let entry = index.entry(&id)?;
                exclusive = Some(self.exclusive(&id)?);
                entry.archived = archived;
            }
            Edit::Erase(id) => {
                if id.as_str() == ORIGINAL || !index.entry(&id)?.archived {
                    return Err(io::ErrorKind::PermissionDenied.into());
                }
                // An interrupted erase must never leave a half-empty
                // folder that Restore could reopen. Retry under the same ID.
                let root = self.path(&id);
                let removing = profiles.join(format!(".erasing-{}", id.as_str()));
                if present(&root, true)? {
                    exclusive = Some(self.exclusive(&id)?);
                    if present(&removing, true)? {
                        return Err(io::ErrorKind::AlreadyExists.into());
                    }
                    fs::rename(&root, &removing)?;
                }
                if present(&removing, true)? {
                    fs::remove_dir_all(&removing)?;
                }
                lock.sync_all()?;
                index.profiles.retain(|p| p.id != id);
            }
        }
        index.validate()?;
        let path = self.root.join("Profiles.json");
        let bytes = serde_json::to_vec_pretty(&index)?;
        if let Some(id) = creating {
            let folder = self.path(&id);
            DirBuilder::new().mode(0o700).create(&folder)?;
            let marker = folder.join("Identity");
            let mut identity = File::options().create_new(true).write(true).mode(0o600).open(&marker).inspect_err(|_| {
                let _ = fs::remove_dir(&folder);
            })?;
            let publish = || {
                identity.write_all(id.as_str().as_bytes())?;
                identity.sync_all()?;
                drop(identity);
                directory(&folder)?.sync_all()?;
                lock.sync_all()?;
                store::write(&path, &bytes)
            };
            if let Err(error) = publish() {
                // Profiles/ can be writable even when replacing Profiles.json
                // fails. Remove only our marker and an empty folder.
                let _ = fs::remove_file(marker);
                let _ = fs::remove_dir(folder);
                return Err(error);
            }
        } else {
            store::write(&path, &bytes)?;
        }
        fs::set_permissions(&path, Permissions::from_mode(0o600))?;
        regular(&path)?.sync_all()?;
        File::from(open(&self.root, OFlags::RDONLY | OFlags::CLOEXEC | OFlags::DIRECTORY, Mode::empty())?).sync_all()?;
        drop(exclusive);
        Ok(index)
    }
}

#[cfg(test)]
mod tests;
