//! Browser and Preferences share the hosts to leave out of automatic darkening.
//! A private session reads the list once and keeps its own copy.

use crate::{store, watch};
use serde::{Deserialize, Serialize};
use std::{
    fs::{DirBuilder, File, Permissions},
    io::{self, Read},
    os::unix::fs::{DirBuilderExt as _, OpenOptionsExt as _, PermissionsExt as _},
    path::{Path, PathBuf},
    sync::{Arc, OnceLock, RwLock},
};

const VERSION: u32 = 1;

#[derive(Serialize, Deserialize)]
struct Saved {
    version: u32,
    hosts: Vec<String>,
}

pub struct List {
    path: PathBuf,
    private: bool,
    hosts: RwLock<Option<Arc<Vec<String>>>>,
    changed: Box<dyn Fn(bool) + Send + Sync>,
    watch: OnceLock<watch::Watch>,
}

impl List {
    /// The first notification means that a new tab can use the saved list.
    pub fn open(directory: &Path, private: bool, changed: impl Fn(bool) + Send + Sync + 'static) -> Arc<Self> {
        let list = Arc::new(Self { path: directory.join("LightSites.json"), private, hosts: RwLock::default(), changed: Box::new(changed), watch: OnceLock::new() });
        let reader = list.clone();
        store::edit(move || {
            if !private {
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

    pub fn toggle(self: &Arc<Self>, host: String) {
        self.edit(host, true);
    }

    pub fn remove(self: &Arc<Self>, host: String) {
        self.edit(host, false);
    }

    fn edit(self: &Arc<Self>, host: String, toggle: bool) {
        let list = self.clone();
        store::edit(move || {
            if list.private {
                let mut hosts = list.hosts().unwrap_or_default();
                change(Arc::make_mut(&mut hosts), host, toggle);
                list.publish(hosts);
            } else {
                match write(&list.path, host, toggle) {
                    Ok(hosts) => list.publish(Arc::new(hosts)),
                    Err(e) => tracing::warn!("Could not save {}. {e}", list.path.display()),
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

fn write(path: &Path, host: String, toggle: bool) -> io::Result<Vec<String>> {
    let directory = path.parent().unwrap();
    DirBuilder::new().recursive(true).mode(0o700).create(directory)?;
    // A rename replaces the file, so both writers lock the directory
    // while they re-read the latest list and apply one site's change.
    let lock = File::options().read(true).custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW).open(directory)?;
    lock.lock()?;
    let mut hosts = read(path)?.unwrap_or_else(|| {
        tracing::warn!("Replacing {} after a site change. Browser could not parse the old list.", path.display());
        Vec::new()
    });
    change(&mut hosts, host, toggle);
    let saved = Saved { version: VERSION, hosts };
    store::write(path, &serde_json::to_vec_pretty(&saved)?)?;
    // The store preserves the old mode, even for a list copied from elsewhere.
    std::fs::set_permissions(path, Permissions::from_mode(0o600))?;
    Ok(saved.hosts)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{fs, sync::Barrier};

    #[test]
    fn browser_and_preferences_keep_each_others_edits() {
        let dir = crate::test_dir::new("light-sites-");
        let path = dir.path().join("LightSites.json");
        fs::write(&path, b"{").unwrap();
        fs::set_permissions(&path, Permissions::from_mode(0o644)).unwrap();
        assert_eq!(read(&path).unwrap(), None);
        assert_eq!(fs::read(&path).unwrap(), b"{");
        for i in 0..16 {
            write(&path, format!("old{i}.example"), true).unwrap();
        }
        let start = Barrier::new(2);
        std::thread::scope(|s| {
            for (name, toggle) in [("old", false), ("new", true)] {
                let (path, start) = (&path, &start);
                s.spawn(move || {
                    start.wait();
                    for i in 0..16 {
                        write(path, format!("{name}{i}.example"), toggle).unwrap();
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
