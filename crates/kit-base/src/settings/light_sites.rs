//! Browser and Preferences share the hosts to leave out of automatic darkening.
//! A private session reads the list once and keeps its own copy.

use crate::{store, watch};
use serde::{Deserialize, Serialize};
use std::{
    fs::{DirBuilder, File},
    io::{self, Read},
    os::unix::fs::{DirBuilderExt as _, OpenOptionsExt as _},
    path::{Path, PathBuf},
    sync::{Arc, OnceLock, RwLock},
    time::Duration,
};

const VERSION: u32 = 1;

/// How long a change tries for the folder's lock. The try is on the
/// store's thread, which every later save and the app's quit wait for.
const LOCK_PATIENCE: Duration = Duration::from_millis(250);

/// Where a list keeps its changes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Keeps {
    /// A private window's own copy. Nothing is written.
    Private,
    /// The desktop's Browser folder. Earlier releases let it be a link to
    /// a folder on another disk, so a link is followed.
    Desktop,
    /// A named profile's or an Agent Screen's folder, which is never a link.
    Profile,
}

/// Why a change was not saved. The list stays as it was.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Unsaved {
    /// Another program kept the list's folder locked.
    Busy,
    /// The folder or the list could not be written.
    Failed,
}

#[derive(Serialize, Deserialize)]
struct Saved {
    version: u32,
    hosts: Vec<String>,
}

pub struct List {
    path: PathBuf,
    keeps: Keeps,
    hosts: RwLock<Option<Arc<Vec<String>>>>,
    changed: Box<dyn Fn(bool) + Send + Sync>,
    watch: OnceLock<watch::Watch>,
}

impl List {
    /// The first notification means that a new tab can use the saved list.
    pub fn open(directory: &Path, keeps: Keeps, changed: impl Fn(bool) + Send + Sync + 'static) -> Arc<Self> {
        let list = Arc::new(Self { path: directory.join("LightSites.json"), keeps, hosts: RwLock::default(), changed: Box::new(changed), watch: OnceLock::new() });
        let reader = list.clone();
        store::edit(move || {
            if keeps != Keeps::Private {
                let weak = Arc::downgrade(&reader);
                if let Some(watch) = watch::watch([reader.path.clone()], move |_| {
                    if let Some(list) = weak.upgrade() {
                        store::edit(move || list.refresh());
                    }
                }) {
                    let _ = reader.watch.set(watch);
                }
            }
            reader.refresh();
        });
        list
    }

    pub fn hosts(&self) -> Option<Arc<Vec<String>>> {
        self.hosts.read().unwrap().clone()
    }

    /// Adds `host` to the list or takes it out. `unsaved` hears why a
    /// change was not kept, on the store's thread or the thread that quits.
    pub fn toggle(self: &Arc<Self>, host: String, unsaved: impl FnOnce(Unsaved) + Send + 'static) {
        self.edit(host, true, unsaved);
    }

    /// Takes `host` out of the list, as [`List::toggle`] reports.
    pub fn remove(self: &Arc<Self>, host: String, unsaved: impl FnOnce(Unsaved) + Send + 'static) {
        self.edit(host, false, unsaved);
    }

    fn edit(self: &Arc<Self>, host: String, toggle: bool, unsaved: impl FnOnce(Unsaved) + Send + 'static) {
        let list = self.clone();
        store::edit(move || {
            if list.keeps == Keeps::Private {
                let mut hosts = list.hosts().unwrap_or_default();
                change(Arc::make_mut(&mut hosts), host, toggle);
                list.publish(hosts);
                return;
            }
            match write(&list.path, list.keeps == Keeps::Desktop, host, toggle) {
                Ok(Some(hosts)) => list.publish(Arc::new(hosts)),
                Ok(None) => {
                    tracing::warn!("Could not save {}. Another program kept its folder locked.", list.path.display());
                    unsaved(Unsaved::Busy);
                }
                Err(e) => {
                    tracing::warn!("Could not save {}. {e}", list.path.display());
                    unsaved(Unsaved::Failed);
                }
            }
        });
    }

    fn refresh(&self) {
        let hosts = match read(&self.path) {
            Ok(Some(hosts)) => hosts,
            Ok(None) => Vec::new(),
            Err(e) => {
                tracing::warn!("Could not read {}. {e}", self.path.display());
                if self.hosts().is_some() {
                    return;
                }
                Vec::new()
            }
        };
        self.publish(Arc::new(hosts));
    }

    fn publish(&self, hosts: Arc<Vec<String>>) {
        let mut previous = self.hosts.write().unwrap();
        if previous.as_ref() == Some(&hosts) {
            return;
        }
        let first = previous.replace(hosts).is_none();
        drop(previous);
        (self.changed)(first);
    }
}

fn change(hosts: &mut Vec<String>, host: String, toggle: bool) {
    match hosts.binary_search(&host) {
        Ok(i) => {
            hosts.remove(i);
        }
        Err(i) if toggle => hosts.insert(i, host),
        Err(_) => {}
    }
}

// None means that the file could not be parsed. Leave it in place until
// someone changes the list. A missing file is an ordinary empty list.
fn read(path: &Path) -> io::Result<Option<Vec<String>>> {
    let mut file = match File::options().read(true).custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_NOCTTY).open(path) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Some(Vec::new())),
        result => result?,
    };
    if !file.metadata()?.is_file() {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes)?;
    let Ok(Saved { version, mut hosts }) = serde_json::from_slice(&bytes) else { return Ok(None) };
    if version != VERSION {
        return Err(io::Error::other("Unknown Browser site list version"));
    }
    if hosts.iter().any(|s| s.is_empty() || s.len() > 270 || !s.bytes().all(|b| b.is_ascii_graphic() && !b.is_ascii_uppercase())) {
        return Ok(None);
    }
    hosts.sort_unstable();
    hosts.dedup();
    Ok(Some(hosts))
}

/// The list after one site's change, or None if another program kept the
/// folder locked. `linked` allows the folder itself to be a link.
fn write(path: &Path, linked: bool, host: String, toggle: bool) -> io::Result<Option<Vec<String>>> {
    let directory = path.parent().unwrap();
    DirBuilder::new().recursive(true).mode(0o700).create(directory)?;
    // A rename replaces the file, so both writers lock the directory
    // while they re-read the latest list and apply one site's change.
    // Through a link the lock is on the folder it names, which is the one
    // every writer of this list reaches.
    let follow = if linked { 0 } else { libc::O_NOFOLLOW };
    let folder = File::options().read(true).custom_flags(libc::O_DIRECTORY | follow).open(directory)?;
    if !store::lock_folder(&folder, LOCK_PATIENCE)? {
        return Ok(None);
    }
    let mut hosts = read(path)?.unwrap_or_else(|| {
        tracing::warn!("Replacing {} after a site change. Browser could not parse the old list.", path.display());
        Vec::new()
    });
    change(&mut hosts, host, toggle);
    let saved = Saved { version: VERSION, hosts };
    // The rename is the last step that can fail, so a failure reported to
    // the person always leaves the list as it was.
    store::write_private(path, &serde_json::to_vec_pretty(&saved)?)?;
    Ok(Some(saved.hosts))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        fs::{self, Permissions},
        os::unix::fs::PermissionsExt as _,
        sync::{Barrier, mpsc},
        time::Instant,
    };

    /// Ends a broken run. A passing one waits for the event itself.
    const HANG_GUARD: Duration = Duration::from_secs(75);

    /// A list that has read what is saved.
    fn opened(folder: &Path, keeps: Keeps) -> Arc<List> {
        let (changed, changes) = mpsc::channel();
        let list = List::open(folder, keeps, move |_| {
            let _ = changed.send(());
        });
        changes.recv_timeout(HANG_GUARD).expect("the list was never read");
        list
    }

    /// Quit and upgrade finish every queued change this way before the app goes.
    fn flush() {
        let (flushed, wait) = mpsc::channel();
        std::thread::spawn(move || {
            store::flush();
            let _ = flushed.send(());
        });
        wait.recv_timeout(HANG_GUARD).expect("the flush at quit waited without end");
    }

    /// A stopped copy of Browser held the folder's lock, and Darken This
    /// Site waited for it on the store's thread without end: later saves
    /// queued behind it, a new profile's tabs never started, and Quit hung
    /// in the flush.
    #[test]
    fn a_change_gives_up_on_a_folder_another_program_keeps_locked() {
        let dir = crate::test_dir::new("light-sites-held-");
        let path = dir.path().join("LightSites.json");
        let kept = vec!["kept.example".to_owned()];
        assert_eq!(write(&path, true, kept[0].clone(), true).unwrap(), Some(kept.clone()));
        let browser = opened(dir.path(), Keeps::Desktop);
        let preferences = opened(dir.path(), Keeps::Desktop);
        let other = File::open(dir.path()).unwrap();
        other.lock().unwrap();

        let (unsaved, reasons) = mpsc::channel();
        let tell = unsaved.clone();
        browser.toggle("new.example".into(), move |why| {
            let _ = tell.send(("Browser", why));
        });
        let tell = unsaved.clone();
        preferences.remove(kept[0].clone(), move |why| {
            let _ = tell.send(("Preferences", why));
        });
        flush();
        assert_eq!(reasons.try_recv(), Ok(("Browser", Unsaved::Busy)));
        assert_eq!(reasons.try_recv(), Ok(("Preferences", Unsaved::Busy)));
        assert_eq!(browser.hosts().as_deref(), Some(&kept));
        assert_eq!(preferences.hosts().as_deref(), Some(&kept));
        assert_eq!(read(&path).unwrap(), Some(kept.clone()));

        drop(other);
        browser.toggle("new.example".into(), move |why| {
            let _ = unsaved.send(("Browser", why));
        });
        flush();
        assert!(reasons.try_recv().is_err());
        assert_eq!(read(&path).unwrap(), Some(vec![kept[0].clone(), "new.example".to_owned()]));
    }

    /// The desktop's Browser folder can be a link to another disk, where
    /// every change failed without a word. A named profile's folder and an
    /// Agent Screen's are still refused through a link.
    #[test]
    fn only_the_desktops_folder_is_written_through_a_link() {
        let dir = crate::test_dir::new("light-sites-link-");
        let disk = dir.path().join("disk");
        fs::create_dir(&disk).unwrap();
        let link = dir.path().join("Browser");
        std::os::unix::fs::symlink(&disk, &link).unwrap();
        let saved = disk.join("LightSites.json");
        let (unsaved, reasons) = mpsc::channel();

        let profile = opened(&link, Keeps::Profile);
        let tell = unsaved.clone();
        profile.toggle("a.example".into(), move |why| {
            let _ = tell.send(why);
        });
        assert_eq!(reasons.recv_timeout(HANG_GUARD), Ok(Unsaved::Failed));
        assert!(!saved.exists());

        let desktop = opened(&link, Keeps::Desktop);
        desktop.toggle("a.example".into(), move |why| {
            let _ = unsaved.send(why);
        });
        flush();
        assert!(reasons.try_recv().is_err());
        assert_eq!(read(&saved).unwrap(), Some(vec!["a.example".to_owned()]));
    }

    #[test]
    fn browser_and_preferences_keep_each_others_edits() {
        let dir = crate::test_dir::new("light-sites-");
        let path = dir.path().join("LightSites.json");
        fs::write(&path, b"{").unwrap();
        fs::set_permissions(&path, Permissions::from_mode(0o644)).unwrap();
        assert_eq!(read(&path).unwrap(), None);
        assert_eq!(fs::read(&path).unwrap(), b"{");
        for i in 0..16 {
            write(&path, true, format!("old{i}.example"), true).unwrap().unwrap();
        }
        let start = Barrier::new(2);
        std::thread::scope(|s| {
            for (name, toggle) in [("old", false), ("new", true)] {
                let (path, start) = (&path, &start);
                s.spawn(move || {
                    start.wait();
                    // A writer that gives up on a busy folder tries again, as a person would.
                    let guard = Instant::now() + HANG_GUARD;
                    for i in 0..16 {
                        while write(path, true, format!("{name}{i}.example"), toggle).unwrap().is_none() {
                            assert!(Instant::now() < guard, "the other writer never let go of the folder");
                        }
                    }
                });
            }
        });
        let mut expected = (0..16).map(|i| format!("new{i}.example")).collect::<Vec<_>>();
        expected.sort();
        let saved: Saved = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        assert_eq!(saved.hosts, expected);
        assert_eq!(fs::metadata(path).unwrap().permissions().mode() & 0o777, 0o600);
    }
}
