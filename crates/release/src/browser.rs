//! Reclaim bundled Browser engines only after Setup or the updater has
//! committed the Olo release. Browser holds a shared lock on the version
//! directory from the Start Page until the last worker exits.

use super::PlacementError;
use rustix::{
    fs::{self, AtFlags, Dir, FileType, Mode, OFlags, ResolveFlags},
    io::Errno,
    process::geteuid,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeMap,
    fs::{File, TryLockError},
    io::{self, ErrorKind, Read, Write},
    os::unix::fs::MetadataExt,
    path::Path,
};

const ENGINE: &str = "share/olo/Browser/Engine";

fn require(ok: bool) -> io::Result<()> {
    if ok { Ok(()) } else { Err(ErrorKind::InvalidData.into()) }
}

fn open(parent: &File, name: &str, flags: OFlags) -> io::Result<File> {
    let flags = flags | OFlags::CLOEXEC | OFlags::NONBLOCK;
    let resolve = ResolveFlags::BENEATH | ResolveFlags::NO_SYMLINKS | ResolveFlags::NO_XDEV;
    let file = File::from(fs::openat2(parent, name, flags, Mode::empty(), resolve)?);
    require(file.metadata()?.uid() == geteuid().as_raw())?;
    Ok(file)
}

fn directory(parent: &File, name: &str) -> io::Result<File> {
    open(parent, name, OFlags::RDONLY | OFlags::DIRECTORY)
}

fn create_dir(parent: &File, name: &str) -> io::Result<File> {
    match fs::mkdirat(parent, name, Mode::from_raw_mode(0o755)) {
        Ok(()) | Err(Errno::EXIST) => {}
        Err(error) => return Err(error.into()),
    }
    // Open one component at a time. A real directory may be mounted here.
    let flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    Ok(File::from(fs::openat(parent, name, flags, Mode::empty())?))
}

fn create_owned_dir(parent: &File, name: &str) -> io::Result<File> {
    let dir = create_dir(parent, name)?;
    require(dir.metadata()?.uid() == geteuid().as_raw())?;
    Ok(dir)
}

/// Open Olo's directory for placement without following links under the prefix.
pub(super) fn install_dir(prefix: &Path) -> io::Result<File> {
    let share = create_dir(&File::open(prefix)?, "share")?;
    create_owned_dir(&share, "olo")
}

fn read(file: &File, limit: u64) -> io::Result<Vec<u8>> {
    let info = file.metadata()?;
    require(info.is_file() && info.nlink() == 1 && info.len() <= limit)?;
    let mut body = Vec::new();
    file.take(limit + 1).read_to_end(&mut body)?;
    require(body.len() as u64 == info.len())?;
    Ok(body)
}

fn contents(dir: &File, name: &str, limit: u64) -> io::Result<Vec<u8>> {
    read(&open(dir, name, OFlags::RDONLY)?, limit)
}

fn names(dir: &File) -> io::Result<Vec<String>> {
    let mut names = Vec::new();
    for entry in Dir::read_from(dir)? {
        let entry = entry?;
        let name = entry.file_name().to_str().map_err(|_| ErrorKind::InvalidData)?;
        if !matches!(name, "." | "..") {
            require(names.len() < 16384)?;
            names.push(name.to_owned());
        }
    }
    names.sort();
    Ok(names)
}

fn digest_name(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

#[derive(Deserialize, Serialize, PartialEq)]
struct Receipt {
    version: String,
    digest: String,
}

impl Receipt {
    fn open(releases: &File, version: &str) -> io::Result<(Self, File)> {
        require(version.starts_with(|c: char| c.is_ascii_alphanumeric()) && version.bytes().all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b)))?;
        let file = open(releases, version, OFlags::RDONLY)?;
        let body = read(&file, 65)?;
        let digest = std::str::from_utf8(&body).ok().and_then(|s| s.strip_suffix('\n')).filter(|s| digest_name(s)).ok_or(ErrorKind::InvalidData)?;
        Ok((Self { version: version.into(), digest: digest.into() }, file))
    }
}

struct Update {
    installed: Receipt,
    previous: Receipt,
}

impl Update {
    // Take the old selection before copying any receipts. A reinstall
    // carries forward the last distinct version, even after a downgrade.
    fn prepare(source: &Path, share: &File, version: &str, releases: &File) -> io::Result<Option<Self>> {
        let name = match contents(share, "version", 256) {
            Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
            result => result?,
        };
        let old = std::str::from_utf8(&name).ok().and_then(|s| s.strip_suffix('\n')).ok_or(ErrorKind::InvalidData)?;
        let incoming = directory(&directory(&File::open(source)?, ENGINE)?, "Releases")?;
        let (installed, _) = Receipt::open(&incoming, version)?;
        // Older updaters wrote only version for a local archive. If both
        // records exist they must agree before we discard any engine.
        let record = match contents(share, "release.json", 65536) {
            Ok(bytes) => {
                let record: Value = serde_json::from_slice(&bytes)?;
                require(record["version"] == old)?;
                record
            }
            Err(error) if error.kind() == ErrorKind::NotFound => Value::Null,
            Err(error) => return Err(error),
        };
        let (receipt, _) = Receipt::open(releases, old)?;
        if let Some(digest) = record.get("browser_digest") {
            require(digest == &receipt.digest)?;
        }
        let previous = if old == version {
            require(receipt == installed)?;
            serde_json::from_value(record["previous_browser"].clone())?
        } else {
            receipt
        };
        require(previous.version != version)?;
        Ok(Some(Self { installed, previous }))
    }
}

/// A child forked during installation can still hold a copy of this
/// directory until exec. Release our flock when the writer finishes.
pub(super) struct InstallLock(File);

impl InstallLock {
    pub(super) fn take(dir: File) -> Result<Self, TryLockError> {
        dir.try_lock()?;
        Ok(Self(dir))
    }
}

impl std::ops::Deref for InstallLock {
    type Target = File;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl Drop for InstallLock {
    fn drop(&mut self) {
        let _ = self.0.unlock();
    }
}

/// Keep the lock older installers use even when cleanup cannot proceed.
pub(super) struct Pending {
    releases: InstallLock,
    update: io::Result<Option<Update>>,
}

impl Pending {
    pub(super) fn record(&self, record: &mut Value) {
        if let Ok(Some(update)) = &self.update {
            record["browser_digest"] = Value::String(update.installed.digest.clone());
            record["previous_browser"] = serde_json::json!(update.previous);
        }
    }
}

pub(super) fn begin(olo: &Path, share: &File, version: &str) -> Result<Option<Pending>, PlacementError> {
    if !olo.join(ENGINE).is_dir() {
        return Ok(None);
    }
    // Older installers use Releases alone to decide whether they can copy.
    let err = |error: io::Error| format!("{ENGINE}/Releases: {error}");
    let browser = create_owned_dir(share, "Browser").map_err(err)?;
    let engine = create_owned_dir(&browser, "Engine").map_err(err)?;
    let releases = create_owned_dir(&engine, "Releases").map_err(err)?;
    match InstallLock::take(releases) {
        Ok(releases) => {
            let update = Update::prepare(olo, share, version, &releases);
            Ok(Some(Pending { releases, update }))
        }
        Err(TryLockError::WouldBlock) => Err(PlacementError::Busy),
        Err(TryLockError::Error(error)) => Err(err(error).into()),
    }
}

#[derive(Default)]
struct Report {
    bytes: u64,
    receipts: usize,
    sets: Vec<String>,
}

pub(super) fn finish(pending: Pending, share: &File, record: &Value) {
    let mut report = Report::default();
    let outcome = match pending.update {
        Ok(None) => return,
        Ok(Some(update)) => update.clean(share, &pending.releases, record, &mut report),
        Err(error) => Err(error),
    };
    if let Err(error) = outcome {
        report.sets.push(format!("cleanup skipped ({:?})", error.kind()));
    }
    let noun = if report.receipts == 1 { "receipt" } else { "receipts" };
    let _ = writeln!(io::stderr(), "olo-release: Browser engines {}. Removed {} bytes and {} {noun}.", report.sets.join(", "), report.bytes, report.receipts);
}

// Each receipt stays open from the decision through its unlink.
#[derive(Default)]
struct Group {
    names: Vec<(String, File)>,
}

impl Group {
    fn check(&self, releases: &File) -> io::Result<()> {
        for (name, file) in &self.names {
            still_here(releases, name, file)?;
        }
        Ok(())
    }
}

impl Update {
    fn clean(&self, share: &File, releases: &File, record: &Value, report: &mut Report) -> io::Result<()> {
        // Standalone activation holds this lock while replacing Current.
        let engine = InstallLock::take(directory(share, "Browser/Engine")?)?;
        let versions = directory(&engine, "Versions")?;
        still_here(&engine, "Releases", releases)?;
        require(contents(share, "release.json", 65536)? == record.to_string().as_bytes())?;
        require(contents(share, "version", 256)? == format!("{}\n", self.installed.version).as_bytes())?;
        let current = match fs::readlinkat(&engine.0, "Current", Vec::new()) {
            Ok(link) => Some(link.to_str().ok().and_then(|s| s.strip_prefix("Versions/")).filter(|s| digest_name(s)).ok_or(ErrorKind::InvalidData)?.to_owned()),
            Err(Errno::NOENT) => None,
            Err(e) => return Err(e.into()),
        };

        let mut by_digest = BTreeMap::<String, Group>::new();
        for version in names(releases)? {
            match Receipt::open(releases, &version) {
                Ok((receipt, file)) => by_digest.entry(receipt.digest).or_default().names.push((version, file)),
                Err(_) => report.sets.push("ignored invalid receipt".into()),
            }
        }
        for kept in [&self.installed, &self.previous] {
            require(by_digest.get(&kept.digest).is_some_and(|g| g.names.iter().any(|(v, _)| *v == kept.version)))?;
            manifest(&directory(&versions, &kept.digest)?, &kept.digest)?;
        }

        for digest in names(&versions)?.into_iter().filter(|s| digest_name(s)) {
            by_digest.entry(digest).or_default();
        }
        for (digest, mut group) in by_digest {
            if group.names.is_empty() {
                report.sets.push(format!("kept {digest} (no receipt)"));
                continue;
            }
            let reason = match (digest == self.installed.digest, digest == self.previous.digest) {
                (true, true) => Some("installed and previous"),
                (true, false) => Some("installed"),
                (false, true) => Some("previous"),
                _ if current.as_ref() == Some(&digest) => Some("standalone Current"),
                // A previous cleanup may have stopped between removing
                // the directory and unlinking its receipts.
                _ if matches!(fs::statat(&versions, digest.as_str(), AtFlags::SYMLINK_NOFOLLOW), Err(Errno::NOENT)) => {
                    report.sets.push(format!("already absent {digest}"));
                    self.remove_receipts(&engine, releases, group, report)?;
                    continue;
                }
                _ => match retire(&engine, releases, &versions, &digest, &group, &mut report.bytes) {
                    Ok(()) => None,
                    Err(e) if e.kind() == ErrorKind::WouldBlock => Some("locked"),
                    Err(error) => {
                        report.sets.push(format!("skipped {digest} ({:?})", error.kind()));
                        continue;
                    }
                },
            };
            if let Some(reason) = reason {
                // A lock or Current can move on. Keep one receipt so
                // the next install can identify this set as ours.
                if digest != self.installed.digest && digest != self.previous.digest {
                    group.names.pop();
                }
                report.sets.push(format!("kept {digest} ({reason})"));
            } else {
                report.sets.push(format!("retired {digest}"));
            }
            self.remove_receipts(&engine, releases, group, report)?;
        }
        Ok(())
    }

    fn remove_receipts(&self, engine: &File, releases: &File, group: Group, report: &mut Report) -> io::Result<()> {
        for (name, file) in group.names {
            if name != self.installed.version && name != self.previous.version {
                still_here(engine, "Releases", releases)?;
                still_here(releases, &name, &file)?;
                fs::unlinkat(releases, name.as_str(), AtFlags::empty())?;
                report.receipts += 1;
            }
        }
        Ok(())
    }
}

fn retire(engine: &File, releases: &File, versions: &File, digest: &str, receipts: &Group, bytes: &mut u64) -> io::Result<()> {
    let set = InstallLock::take(directory(versions, digest)?)?;
    let plan = Directory::check(set.try_clone()?, digest)?;
    still_here(engine, "Versions", versions)?;
    still_here(engine, "Releases", releases)?;
    receipts.check(releases)?;
    plan.remove(versions, digest, bytes)
}

// An old set has its own release signing key. The updater uses the
// receipt to identify the inventory. Browser verifies it before use.
#[derive(Deserialize)]
struct Manifest {
    format: u32,
    #[serde(default)]
    backends: Vec<Backend>,
    files: BTreeMap<String, Artifact>,
}

#[derive(Deserialize)]
#[serde(tag = "id", rename_all = "lowercase")]
enum Backend {
    Ladybird,
    Chromium,
}

#[derive(Deserialize)]
struct Artifact {
    size: u64,
}

fn sha256(body: &[u8]) -> String {
    Sha256::digest(body).iter().map(|b| format!("{b:02x}")).collect()
}

fn manifest(root: &File, digest: &str) -> io::Result<BTreeMap<String, Artifact>> {
    let body = contents(root, "Browser.json", 4 * 1024 * 1024)?;
    require(sha256(&body) == digest)?;
    let Manifest { format, backends, mut files } = serde_json::from_slice(&body)?;
    require(files.len() <= 16384 && files.contains_key("bin/olo-browser"))?;
    // Match the workers in the inventory even if an interrupted cleanup
    // already removed them from disk. Leave unfamiliar sets alone.
    let (ladybird, chromium) = match (format, backends.as_slice()) {
        (1, []) => (true, false),
        (2, [Backend::Chromium]) => (false, true),
        (2, [Backend::Ladybird, Backend::Chromium]) => (true, true),
        _ => return Err(ErrorKind::InvalidData.into()),
    };
    for name in ["bin/olo-browser-engine", "libexec/ladybird-hub"] {
        require(files.contains_key(name) == ladybird)?;
    }
    for name in ["lib/chromium/olo-browser-engine", "lib/chromium/olo-cef", "lib/chromium/libolo-chromium.so", "lib/chromium/libcef.so"] {
        require(files.contains_key(name) == chromium)?;
    }
    require(files.insert("Browser.json".into(), Artifact { size: body.len() as u64 }).is_none())?;
    require(files.insert("Browser.sig".into(), Artifact { size: 64 }).is_none())?;
    Ok(files)
}

fn still_here(parent: &File, name: &str, handle: &File) -> io::Result<()> {
    let named = fs::statat(parent, name, AtFlags::SYMLINK_NOFOLLOW)?;
    let info = handle.metadata()?;
    require(named.st_dev == info.dev() && named.st_ino == info.ino() && named.st_uid == geteuid().as_raw())
}

// Validate the whole tree before the first unlink. Retain each open
// directory so removal needs only single names relative to those handles.
struct Directory {
    dir: File,
    files: Vec<(String, u64, u64)>,
    dirs: Vec<(String, Directory)>,
}

impl Directory {
    fn check(root: File, digest: &str) -> io::Result<Self> {
        // An earlier install could have stopped after any unlink. Without
        // the manifest we can remove only an empty digest directory.
        let inventory = match manifest(&root, digest) {
            Ok(files) => files,
            Err(e) if e.kind() == ErrorKind::NotFound => BTreeMap::new(),
            Err(e) => return Err(e),
        };
        Self::scan(root, "", &inventory)
    }

    fn scan(dir: File, prefix: &str, inventory: &BTreeMap<String, Artifact>) -> io::Result<Self> {
        require(prefix.matches('/').count() <= 24)?;
        let mut files = Vec::new();
        let mut dirs = Vec::new();
        for name in names(&dir)? {
            let stat = fs::statat(&dir, name.as_str(), AtFlags::SYMLINK_NOFOLLOW)?;
            require(stat.st_uid == geteuid().as_raw())?;
            let path = format!("{prefix}{name}");
            match FileType::from_raw_mode(stat.st_mode) {
                FileType::Directory => {
                    // Even an empty directory must belong to the set.
                    let base = format!("{path}/");
                    require(inventory.range(base.clone()..).next().is_some_and(|(key, _)| key.starts_with(&base)))?;
                    let child = directory(&dir, &name)?;
                    dirs.push((name, Self::scan(child, &base, inventory)?));
                }
                FileType::RegularFile => {
                    let expected = inventory.get(&path).ok_or(ErrorKind::InvalidData)?;
                    require(stat.st_nlink == 1 && stat.st_size as u64 == expected.size)?;
                    files.push((name, stat.st_ino, expected.size));
                }
                _ => return Err(ErrorKind::InvalidData.into()),
            }
        }
        if prefix.is_empty() {
            // A retry needs the inventory right up to the final rmdir.
            files.sort_by_key(|(name, ..)| name == "Browser.json");
        }
        Ok(Self { dir, files, dirs })
    }

    fn remove(&self, parent: &File, name: &str, bytes: &mut u64) -> io::Result<()> {
        still_here(parent, name, &self.dir)?;
        for (child, dir) in &self.dirs {
            dir.remove(&self.dir, child, bytes)?;
        }
        for (file, ino, size) in &self.files {
            let stat = fs::statat(&self.dir, file.as_str(), AtFlags::SYMLINK_NOFOLLOW)?;
            require(stat.st_ino == *ino && stat.st_uid == geteuid().as_raw() && stat.st_nlink == 1 && stat.st_size as u64 == *size && FileType::from_raw_mode(stat.st_mode) == FileType::RegularFile)?;
            fs::unlinkat(&self.dir, file.as_str(), AtFlags::empty())?;
            *bytes = bytes.saturating_add(*size);
        }
        still_here(parent, name, &self.dir)?;
        fs::unlinkat(parent, name, AtFlags::REMOVEDIR)?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{place, place_files, place_prefix};
    use std::{fs, os::unix::fs::symlink, path::PathBuf};

    // Two Olo versions can ship the same set. The receipt names the
    // digest of the inventory, which is independent of the Olo version.
    fn release(home: &Path, version: &str, label: &str) -> (PathBuf, PathBuf) {
        release_with_backends(home, version, label, &[])
    }

    fn release_with_backends(home: &Path, version: &str, label: &str, backends: &[&str]) -> (PathBuf, PathBuf) {
        let source = home.join(version);
        let engine = source.join(ENGINE);
        let mut names = vec!["bin/olo-browser"];
        if backends.is_empty() || backends.contains(&"ladybird") {
            names.extend(["bin/olo-browser-engine", "libexec/ladybird-hub"]);
        }
        if backends.contains(&"chromium") {
            names.extend(["lib/chromium/olo-browser-engine", "lib/chromium/olo-cef", "lib/chromium/libolo-chromium.so", "lib/chromium/libcef.so"]);
        }
        let mut files = BTreeMap::new();
        for name in names {
            files.insert(name, serde_json::json!({"size": label.len(), "sha256": sha256(label.as_bytes()), "executable": true}));
        }
        let mut manifest = serde_json::json!({"format": 1, "files": files});
        if !backends.is_empty() {
            manifest["format"] = 2.into();
            manifest["backends"] = backends.iter().map(|id| serde_json::json!({"id": id, "version": label, "revision": label, "protocol": label})).collect();
        }
        let body = serde_json::to_vec(&manifest).unwrap();
        let digest = sha256(&body);
        let dir = engine.join("Versions").join(&digest);
        for name in files.keys() {
            let path = dir.join(name);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, label).unwrap();
        }
        fs::write(dir.join("Browser.json"), body).unwrap();
        fs::write(dir.join("Browser.sig"), [0; 64]).unwrap();
        fs::create_dir_all(engine.join("Releases")).unwrap();
        fs::write(engine.join("Releases").join(version), format!("{digest}\n")).unwrap();
        fs::create_dir(source.join("bin")).unwrap();
        fs::write(source.join("bin/olo-browser"), label).unwrap();
        fs::write(source.join("VERSION"), version).unwrap();
        (source, home.join(".local").join(ENGINE).join("Versions").join(digest))
    }

    #[test]
    fn first_install_excludes_other_writers_until_publication() {
        let scratch = crate::test_dir::new("install-lock-");
        let home = scratch.path();
        let prefix = home.join(".local");
        let (first, first_set) = release(home, "1", "first");
        let (second, second_set) = release(home, "2", "second");
        assert!(!prefix.join(ENGINE).exists());

        let receipts = prefix.join(ENGINE).join("Releases");
        let mut held_at_first_copy = None;
        let pending = place_files(&first, home, &mut |_, _| {
            held_at_first_copy.get_or_insert_with(|| File::open(&receipts).is_ok_and(|dir| matches!(dir.try_lock(), Err(TryLockError::WouldBlock))));
        })
        .unwrap();
        let legacy = File::open(&receipts).unwrap();
        assert!(matches!(legacy.try_lock(), Err(TryLockError::WouldBlock)));
        assert_eq!(held_at_first_copy, Some(true));
        let mut copied = false;
        let other = place_prefix(&second, &prefix, &[], None, &mut |_, _| copied = true);
        assert_eq!(other, Err(PlacementError::Busy.into()));
        assert!(!copied);
        assert!(first_set.exists() && !second_set.exists());
        // A sibling can fork while Setup still holds the legacy writer lock.
        let _inherited = pending.browser.as_ref().unwrap().releases.try_clone().unwrap();
        pending.record_install(None).unwrap();
        legacy.try_lock().unwrap();
        legacy.unlock().unwrap();
        drop(legacy);
        assert_eq!(fs::read_to_string(prefix.join("share/olo/version")).unwrap(), "1\n");
        let record: Value = serde_json::from_slice(&fs::read(prefix.join("share/olo/release.json")).unwrap()).unwrap();
        assert_eq!(record["version"], "1");
        assert_eq!(fs::read_to_string(prefix.join("bin/olo-browser")).unwrap(), "first");
        assert_eq!(fs::read_to_string(first_set.join("bin/olo-browser")).unwrap(), "first");

        place_prefix(&second, &prefix, &[], None, &mut |_, _| {}).unwrap();
        assert_eq!(fs::read_to_string(prefix.join("bin/olo-browser")).unwrap(), "second");
        assert_eq!(crate::installed_in(&prefix).version.as_deref(), Some("2"));
        assert!(second_set.exists());
    }

    #[test]
    fn skipped_cleanup_keeps_new_and_legacy_installers_out() {
        let scratch = crate::test_dir::new("install-lock-");
        let home = scratch.path();
        let prefix = home.join(".local");
        let (first, _) = release(home, "1", "first");
        let (second, second_set) = release(home, "2", "second");
        place(&first, home, &mut |_, _| {}).unwrap();
        let record: Value = serde_json::from_slice(&fs::read(prefix.join("share/olo/release.json")).unwrap()).unwrap();
        assert!(record.get("previous_browser").is_none());

        let mut during_copy = None;
        let pending = place_files(&first, home, &mut |_, _| {
            if during_copy.is_none() {
                during_copy = Some(place_prefix(&second, &prefix, &[], None, &mut |_, _| {}));
            }
        })
        .unwrap();
        let after_copy = place_files(&second, home, &mut |_, _| {});
        assert_eq!(during_copy, Some(Err(PlacementError::Busy.into())));
        assert!(matches!(after_copy, Err(PlacementError::Busy)));
        let releases = File::open(prefix.join(ENGINE).join("Releases")).unwrap();
        assert!(matches!(releases.try_lock(), Err(TryLockError::WouldBlock)));
        assert_eq!(fs::read_to_string(prefix.join("bin/olo-browser")).unwrap(), "first");
        assert!(!second_set.exists());

        drop(pending);
        releases.try_lock().unwrap();
        releases.unlock().unwrap();
        drop(releases);
        place_prefix(&second, &prefix, &[], None, &mut |_, _| {}).unwrap();
        assert_eq!(crate::installed_in(&prefix).version.as_deref(), Some("2"));
        assert_eq!(fs::read_to_string(prefix.join("bin/olo-browser")).unwrap(), "second");
    }

    #[test]
    fn placement_lock_does_not_follow_a_symlinked_share() {
        let scratch = crate::test_dir::new("install-lock-");
        let home = scratch.path();
        let (source, _) = release(home, "1", "first");
        let outside = home.join("outside");
        fs::create_dir(&outside).unwrap();
        let prefix = home.join(".local");
        fs::create_dir(&prefix).unwrap();
        symlink(&outside, prefix.join("share")).unwrap();

        assert!(matches!(place_files(&source, home, &mut |_, _| {}), Err(PlacementError::Copy(_))));
        assert!(!outside.join("olo").exists());
        assert!(!prefix.join("bin/olo-browser").exists());
    }

    #[test]
    fn placement_lock_does_not_follow_a_symlink_in_the_browser_chain() {
        for path in ["Browser", "Browser/Engine", "Browser/Engine/Releases"] {
            let scratch = crate::test_dir::new("install-lock-");
            let home = scratch.path();
            let (source, _) = release(home, "1", "first");
            let prefix = home.join(".local");
            let outside = home.join("outside");
            let link = prefix.join("share/olo").join(path);
            fs::create_dir(&outside).unwrap();
            fs::create_dir_all(link.parent().unwrap()).unwrap();
            symlink(&outside, &link).unwrap();

            assert!(matches!(place_files(&source, home, &mut |_, _| {}), Err(PlacementError::Copy(_))), "{path}");
            assert!(fs::read_dir(&outside).unwrap().next().is_none());
            assert!(!prefix.join("bin/olo-browser").exists());
        }
    }

    #[test]
    fn cleanup_waits_for_a_committed_install_and_the_last_window() {
        let scratch = crate::test_dir::new("upgrade-");
        let home = scratch.path();
        let prefix = home.join(".local");
        let (first, a) = release(home, "1", "early");
        let (second, b) = release_with_backends(home, "2", "middle", &["ladybird", "chromium"]);
        let (third, c) = release_with_backends(home, "3", "latest", &["chromium"]);
        let receipts = prefix.join(ENGINE).join("Releases");
        place(&first, home, &mut |_, _| {}).unwrap();
        fs::remove_file(prefix.join("share/olo/release.json")).unwrap();
        let upgrade = |src: &Path| place_prefix(src, &prefix, &[], None, &mut |_, _| {}).unwrap();
        upgrade(&second);
        let record: Value = serde_json::from_slice(&fs::read(prefix.join("share/olo/release.json")).unwrap()).unwrap();
        assert_eq!(record["previous_browser"]["version"], "1");
        assert!(a.exists() && b.exists());
        let pending = place_files(&third, home, &mut |_, _| {}).unwrap();
        assert!(matches!(place_files(&first, home, &mut |_, _| {}), Err(PlacementError::Busy)));
        // Model a child that has inherited the installation directory but has yet to exec.
        let _inherited = pending.share_lock.try_clone().unwrap();
        drop(pending);
        assert_eq!(crate::installed_in(&prefix).version.as_deref(), Some("2"));
        assert!(a.exists() && receipts.join("1").exists());

        let window = File::open(&a).unwrap();
        window.try_lock_shared().unwrap();
        upgrade(&third);
        assert!(a.join("bin/olo-browser-engine").exists() && receipts.join("1").exists());
        window.unlock().unwrap();
        drop(window);
        let activation = File::open(prefix.join(ENGINE)).unwrap();
        activation.try_lock().unwrap();
        upgrade(&third);
        assert!(a.exists());
        activation.unlock().unwrap();
        drop(activation);
        place(&third, home, &mut |_, _| {}).unwrap();
        assert!(!a.exists() && !receipts.join("1").exists());
        assert!(b.exists() && c.exists() && receipts.join("2").exists() && receipts.join("3").exists());

        upgrade(&second);
        upgrade(&second);
        assert!(b.exists() && c.exists());
        upgrade(&first);
        assert!(a.exists() && b.exists() && !c.exists());
        assert!(receipts.join("1").exists() && receipts.join("2").exists() && !receipts.join("3").exists());
        upgrade(&third);
        assert!(a.exists() && !b.exists() && c.join("lib/chromium/olo-browser-engine").exists());
    }

    #[test]
    fn cleanup_preserves_a_set_with_an_unrecognized_backend() {
        let scratch = crate::test_dir::new("upgrade-");
        let home = scratch.path();
        let (first, a) = release_with_backends(home, "1", "early", &["ladybird", "chromium", "other"]);
        let (second, b) = release(home, "2", "middle");
        let (third, _) = release_with_backends(home, "8", "latest", &["ladybird", "chromium"]);
        let (fourth, _) = release(home, "9", "last");
        for source in [&first, &second, &third, &fourth] {
            place(source, home, &mut |_, _| {}).unwrap();
        }
        assert!(!b.exists());
        assert!(home.join(".local").join(ENGINE).join("Releases/1").exists());
        assert!(a.join("Browser.sig").exists() && a.join("lib/chromium/olo-cef").exists() && a.join("libexec/ladybird-hub").exists());
    }

    #[test]
    fn the_next_install_finishes_an_interrupted_removal() {
        let scratch = crate::test_dir::new("upgrade-");
        let home = scratch.path();
        let engine = home.join(".local").join(ENGINE);
        let (first, a) = release(home, "1", "first");
        let (second, b) = release(home, "2", "second");
        let (third, c) = release(home, "3", "third");
        let (fourth, d) = release(home, "4", "fourth");
        place(&first, home, &mut |_, _| {}).unwrap();
        let activation = File::open(&engine).unwrap();
        activation.try_lock().unwrap();
        for source in [&second, &third, &fourth] {
            place(source, home, &mut |_, _| {}).unwrap();
        }
        activation.unlock().unwrap();
        drop(activation);

        // One removal stopped inside libexec, another before rmdir.
        for set in [&a, &b] {
            fs::remove_dir_all(set.join("bin")).unwrap();
            fs::remove_file(set.join("libexec/ladybird-hub")).unwrap();
        }
        fs::remove_dir(b.join("libexec")).unwrap();
        fs::remove_file(b.join("Browser.sig")).unwrap();
        fs::remove_file(b.join("Browser.json")).unwrap();
        place(&fourth, home, &mut |_, _| {}).unwrap();
        assert!(!a.exists() && !b.exists());
        assert!(!engine.join("Releases/1").exists() && !engine.join("Releases/2").exists());
        assert!(c.join("Browser.json").exists() && d.join("Browser.json").exists());
    }

    #[test]
    fn a_shared_digest_keeps_only_the_two_selected_receipts() {
        let scratch = crate::test_dir::new("upgrade-");
        let home = scratch.path();
        let (first, shared) = release(home, "1", "same");
        let (next, _) = release(home, "8", "same");
        let (last, _) = release(home, "12", "same");
        let receipts = home.join(".local").join(ENGINE).join("Releases");
        for source in [&first, &next, &last] {
            place(source, home, &mut |_, _| {}).unwrap();
        }
        assert!(!receipts.join("1").exists());
        fs::write(receipts.join("2"), format!("{}\n", "0".repeat(64))).unwrap();
        place(&last, home, &mut |_, _| {}).unwrap();
        assert_eq!(fs::read_dir(&receipts).unwrap().count(), 2);
        assert!(receipts.join("8").exists() && receipts.join("12").exists());
        assert_eq!(fs::read_to_string(shared.join("bin/olo-browser")).unwrap(), "same");
    }

    #[test]
    fn a_changed_rollback_receipt_stops_cleanup_but_setup_still_finishes() {
        let scratch = crate::test_dir::new("upgrade-");
        let home = scratch.path();
        let receipts = home.join(".local").join(ENGINE).join("Releases");
        let (first, a) = release(home, "1", "early");
        let (second, b) = release(home, "2", "middle");
        let (third, c) = release(home, "8", "latest");
        place(&first, home, &mut |_, _| {}).unwrap();
        place(&second, home, &mut |_, _| {}).unwrap();
        let placement = place_files(&third, home, &mut |_, _| {}).unwrap();
        fs::copy(receipts.join("1"), receipts.join("2")).unwrap();
        placement.record_install(None).unwrap();
        assert_eq!(crate::installed_in(&home.join(".local")).version.as_deref(), Some("8"));
        assert!(a.exists() && b.exists() && c.exists());
        assert_eq!(fs::read_dir(&receipts).unwrap().count(), 3);
    }

    #[test]
    fn a_standalone_set_can_retire_when_current_moves_on() {
        let scratch = crate::test_dir::new("upgrade-");
        let home = scratch.path();
        let engine = home.join(".local").join(ENGINE);
        let (first, a) = release(home, "1", "early");
        let (second, b) = release(home, "2", "middle");
        let (third, c) = release(home, "3", "latest");
        let (fourth, _) = release(home, "4", "fourth");
        let (fifth, _) = release(home, "5", "fifth");
        place(&first, home, &mut |_, _| {}).unwrap();
        symlink(a.strip_prefix(&engine).unwrap(), engine.join("Current")).unwrap();
        place(&second, home, &mut |_, _| {}).unwrap();
        place(&third, home, &mut |_, _| {}).unwrap();
        assert!(a.exists() && engine.join("Releases/1").exists());
        fs::remove_file(engine.join("Current")).unwrap();
        fs::write(engine.join("Releases/2"), "../Current\n").unwrap();
        fs::write(c.join("notes"), "keep").unwrap();
        place(&fourth, home, &mut |_, _| {}).unwrap();
        place(&fifth, home, &mut |_, _| {}).unwrap();
        assert!(!a.exists() && !engine.join("Releases/1").exists());
        assert!(b.exists() && c.join("Browser.json").exists());
        assert_eq!(fs::read_to_string(c.join("notes")).unwrap(), "keep");
        fs::remove_file(c.join("notes")).unwrap();
        fs::create_dir(c.join("unlisted")).unwrap();
        place(&fifth, home, &mut |_, _| {}).unwrap();
        assert!(c.join("unlisted").exists() && c.join("Browser.json").exists());
    }

    #[test]
    fn an_outside_link_in_the_inventory_spares_the_whole_set() {
        let scratch = crate::test_dir::new("upgrade-");
        let home = scratch.path();
        let (first, a) = release(home, "1", "early");
        let (second, _) = release(home, "2", "middle");
        let (third, _) = release(home, "3", "latest");
        place(&first, home, &mut |_, _| {}).unwrap();
        place(&second, home, &mut |_, _| {}).unwrap();
        let outside = home.join("elsewhere");
        fs::rename(a.join("libexec"), &outside).unwrap();
        symlink(&outside, a.join("libexec")).unwrap();
        place(&third, home, &mut |_, _| {}).unwrap();
        assert_eq!(fs::read_to_string(outside.join("ladybird-hub")).unwrap(), "early");
        assert!(a.join("libexec").is_symlink() && a.join("bin/olo-browser").exists());
        assert!(home.join(".local").join(ENGINE).join("Releases/1").exists());
    }

    #[test]
    fn swapping_a_checked_set_for_a_link_leaves_both_alone() {
        let scratch = crate::test_dir::new("upgrade-");
        let home = scratch.path();
        let (first, a) = release(home, "1", "early");
        place(&first, home, &mut |_, _| {}).unwrap();
        let parent = File::open(a.parent().unwrap()).unwrap();
        let digest = a.file_name().unwrap().to_str().unwrap();
        let set = directory(&parent, digest).unwrap();
        set.try_lock().unwrap();
        let plan = Directory::check(set, digest).unwrap();
        let moved = home.join("moved");
        fs::rename(&a, &moved).unwrap();
        symlink(&first, &a).unwrap();
        let mut removed = 0;
        assert!(plan.remove(&parent, digest, &mut removed).is_err());
        assert_eq!(removed, 0);
        assert!(a.is_symlink() && first.join("bin/olo-browser").exists() && moved.join("bin/olo-browser").exists());
    }
}
