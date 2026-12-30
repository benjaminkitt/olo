//! Browser checks one immutable engine directory before starting a worker.
//! The selected directory stays open until its last worker exits.

use crate::Backend;
use ed25519_dalek::{Signature, VerifyingKey};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeMap,
    env,
    fs::{self, File, OpenOptions},
    io::{self, Read, Write},
    os::unix::fs::{MetadataExt, OpenOptionsExt, symlink},
    path::{Path, PathBuf},
};

pub const MANIFEST: &str = "Browser.json";
pub const SIGNATURE: &str = "Browser.sig";
pub const WORKER: &str = Backend::Ladybird.worker();
const BROWSER: &str = "bin/olo-browser";
const CEF_HELPER: &str = "lib/chromium/olo-cef";
const LADYBIRD: &[&str] = &[
    WORKER,
    Backend::Ladybird.adapter(),
    "lib/libavcodec-ladybird.so.63",
    "lib/libavformat-ladybird.so.63",
    "lib/libavutil-ladybird.so.61",
    "lib/libswresample-ladybird.so.7",
    "share/Lagom/themes/Default.ini",
    "share/Lagom/themes/Dark.ini",
    "libexec/ladybird-hub",
    "libexec/ladybird-render",
    "libexec/ladybird-gpu",
    "libexec/ladybird-audio",
    "libexec/ladybird-camera",
    "libexec/ladybird-video",
    "libexec/ladybird-media",
    "libexec/ladybird-image",
    "libexec/ladybird-net",
    "libexec/ladybird-probe",
    "libexec/ladybird-webrtc",
    "share/Lagom/ladybird/ladybird.css",
    "share/Lagom/ladybird/WebCompat.json",
    "share/licenses/Ladybird",
    "share/licenses/ThirdParty.txt",
];
const CHROMIUM: &[&str] = &[
    Backend::Chromium.worker(),
    Backend::Chromium.adapter(),
    CEF_HELPER,
    "lib/chromium/libcef.so",
    "lib/chromium/icudtl.dat",
    "lib/chromium/v8_context_snapshot.bin",
    "lib/chromium/resources.pak",
    "lib/chromium/chrome_100_percent.pak",
    "lib/chromium/chrome_200_percent.pak",
    "lib/chromium/locales/en-US.pak",
    "share/licenses/CEF",
    "share/licenses/Chromium.html",
];
const SHARED: &[&str] = &[
    BROWSER,
    "share/Browser/build.json",
    "share/Browser/Shield.txt",
    "share/olo/icons/svg/browser.svg",
    "share/olo/words/de.txt",
    "share/olo/words/en.txt",
    "share/olo/words/es.txt",
    "share/olo/words/fr.txt",
    "share/olo/words/hi.txt",
    "share/olo/words/it.txt",
    "share/olo/words/ja.txt",
    "share/olo/words/ko.txt",
    "share/olo/words/nl.txt",
    "share/olo/words/pt-BR.txt",
    "share/olo/words/ru.txt",
    "share/olo/words/zh-Hans.txt",
    "share/olo/words/zh-Hant.txt",
];
const MAX_MANIFEST: u64 = 4 * 1024 * 1024;
const PROFILE: u32 = 1;

#[derive(Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
struct Artifact {
    size: u64,
    sha256: String,
    executable: bool,
}

#[derive(Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
struct Pin {
    id: Backend,
    version: String,
    revision: String,
    protocol: String,
}

// Keep the original signed bytes for a Ladybird-only release. The pins
// consume all manifest fields outside the common inventory below.
#[derive(Serialize, Deserialize, PartialEq, Eq)]
#[serde(untagged, deny_unknown_fields)]
enum Pins {
    Ladybird { format: u32, engine: String, revision: String, hub: String },
    Set { format: u32, backends: Vec<Pin> },
}

impl Pins {
    fn for_backends(backends: &[Backend]) -> Self {
        if backends == [Backend::Ladybird] {
            let engine = Backend::Ladybird;
            return Self::Ladybird { format: 1, engine: engine.version().into(), revision: engine.revision().into(), hub: engine.protocol().into() };
        }
        let backends = backends.iter().map(|&id| Pin { id, version: id.version().into(), revision: id.revision().into(), protocol: id.protocol().into() }).collect();
        Self::Set { format: 2, backends }
    }
}

#[derive(Serialize, Deserialize)]
struct Manifest {
    #[serde(flatten)]
    pins: Pins,
    abi: u32,
    profile: u32,
    architecture: String,
    files: BTreeMap<String, Artifact>,
}

fn invalid(reason: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, reason)
}

struct Scan<'a> {
    signed: Option<&'a Manifest>,
    release_prefix: Option<&'a Path>,
    buffer: Vec<u8>,
    done: u64,
    total: u64,
    update: &'a mut dyn FnMut(u64, u64) -> bool,
}

impl<'a> Scan<'a> {
    fn new(signed: Option<&'a Manifest>, total: u64, update: &'a mut dyn FnMut(u64, u64) -> bool) -> Self {
        Self { signed, release_prefix: None, buffer: vec![0; 128 * 1024], done: 0, total, update }
    }

    fn progress(&mut self, read: u64) -> io::Result<()> {
        self.done = self.done.saturating_add(read);
        if !(self.update)(self.done, self.total) {
            return Err(io::Error::new(io::ErrorKind::Interrupted, "Browser package check cancelled"));
        }
        Ok(())
    }
}

fn artifact(path: &Path, name: &str, scan: &mut Scan<'_>) -> io::Result<Artifact> {
    let file = OpenOptions::new().read(true).custom_flags((rustix::fs::OFlags::NOFOLLOW | rustix::fs::OFlags::NONBLOCK).bits() as i32).open(path)?;
    scan_file(file, name, scan)
}

fn scan_file(mut file: File, name: &str, scan: &mut Scan<'_>) -> io::Result<Artifact> {
    let info = file.metadata()?;
    if !info.is_file() || info.mode() & 0o6022 != 0 {
        return Err(invalid("Unexpected file or permissions in Browser package"));
    }
    if let Some(manifest) = scan.signed
        && manifest.files.get(name).is_none_or(|a| a.size != info.len())
    {
        return Err(invalid("Unexpected file or size in Browser package"));
    }
    // An incomplete update can still be growing as we read it.
    let mut left = info.len();
    let mut hash = Sha256::new();
    loop {
        let n = file.read(&mut scan.buffer)?;
        if n == 0 && left == 0 {
            break;
        }
        if n == 0 || n as u64 > left {
            return Err(invalid("Browser component changed size during verification"));
        }
        left -= n as u64;
        scan.progress(n as u64)?;
        hash.update(&scan.buffer[..n]);
    }
    Ok(Artifact { size: info.len(), sha256: hex::encode(hash.finalize()), executable: info.mode() & 0o111 != 0 })
}

fn check_directory(info: &fs::Metadata) -> io::Result<()> {
    if !info.is_dir() || info.mode() & 0o022 != 0 {
        return Err(invalid("A Browser package directory must only be writable by its owner"));
    }
    Ok(())
}

// An older olo-release inherits Fedora's 0002 umask. Only Browser can
// repair this mode, inside its own release, after verifying the manifest.
fn check_installed_directory(path: &Path, dir: &Path, scan: &Scan<'_>) -> io::Result<()> {
    use rustix::fs::{Mode, OFlags, ResolveFlags, fchmod, openat2};
    let info = path.symlink_metadata()?;
    if let (Some(prefix), Some(signed)) = (scan.release_prefix, scan.signed)
        && info.is_dir()
        && info.mode() & 0o7777 == 0o775
        && signed.files.keys().any(|file| Path::new(file).parent().is_some_and(|parent| parent.starts_with(dir)))
    {
        let relative = path.strip_prefix(prefix).map_err(|_| invalid("Unexpected Browser installation prefix"))?;
        let directory = File::from(openat2(File::open(prefix)?, relative, OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC, Mode::empty(), ResolveFlags::BENEATH | ResolveFlags::NO_SYMLINKS)?);
        let opened = directory.metadata()?;
        if opened.uid() == rustix::process::geteuid().as_raw() && opened.dev() == info.dev() && opened.ino() == info.ino() && opened.mode() == info.mode() {
            fchmod(&directory, Mode::from_raw_mode(0o755))?;
        }
        return check_directory(&path.symlink_metadata()?);
    }
    check_directory(&info)
}

fn collect(root: &Path, dir: &Path, files: &mut BTreeMap<String, Artifact>, scan: &mut Scan<'_>) -> io::Result<()> {
    if dir.components().count() > 24 || files.len() > 16384 {
        return Err(invalid("Browser package has too many entries"));
    }
    let path = root.join(dir);
    check_installed_directory(&path, dir, scan)?;
    for entry in fs::read_dir(path)? {
        let entry = entry?;
        let name = dir.join(entry.file_name());
        let relative = name.to_str().ok_or_else(|| invalid("Invalid Browser package path"))?;
        let ty = entry.file_type()?;
        if ty.is_dir() {
            collect(root, &name, files, scan)?;
        } else if !ty.is_file() {
            return Err(invalid("A Browser package must contain only directories and regular files"));
        } else if !matches!(relative, MANIFEST | SIGNATURE) {
            files.insert(relative.to_owned(), artifact(&entry.path(), relative, scan)?);
        }
    }
    Ok(())
}

fn inventory(root: &Path, scan: &mut Scan<'_>) -> io::Result<BTreeMap<String, Artifact>> {
    let mut files = BTreeMap::new();
    collect(root, Path::new(""), &mut files, scan)?;
    Ok(files)
}

fn require(files: &BTreeMap<String, Artifact>, components: &[&str]) -> io::Result<()> {
    for &name in components {
        let executable = name.starts_with("bin/") || name.starts_with("libexec/") || name == Backend::Chromium.worker() || name == CEF_HELPER;
        if files.get(name).is_none_or(|a| a.size == 0 || (executable && !a.executable)) {
            return Err(io::Error::new(io::ErrorKind::InvalidData, format!("Missing or unusable Browser component {name}")));
        }
    }
    Ok(())
}

// A staged worker without its adapter (or vice versa) is an incomplete
// package. Reject it even when another backend is complete.
fn backends(files: &BTreeMap<String, Artifact>) -> io::Result<Vec<Backend>> {
    require(files, SHARED)?;
    let mut found = Vec::new();
    for (backend, components) in [(Backend::Ladybird, LADYBIRD), (Backend::Chromium, CHROMIUM)] {
        if components.iter().any(|&name| files.contains_key(name)) {
            require(files, components)?;
            found.push(backend);
        }
    }
    if found.is_empty() {
        return Err(invalid("Browser package has no engine"));
    }
    Ok(found)
}

/// Release tooling submits these exact bytes for detached Ed25519 signing.
pub fn prepare(root: &Path) -> io::Result<Vec<u8>> {
    let files = inventory(root, &mut Scan::new(None, 0, &mut |_, _| true))?;
    let body = serde_json::to_vec_pretty(&Manifest { pins: Pins::for_backends(&backends(&files)?), abi: 1, profile: PROFILE, architecture: env::consts::ARCH.into(), files })?;
    if body.len() as u64 > MAX_MANIFEST {
        return Err(invalid("Browser package manifest is too large"));
    }
    let mut out = File::create_new(root.join(MANIFEST))?;
    out.write_all(&body)?;
    out.sync_all()?;
    Ok(body)
}

fn trust() -> io::Result<VerifyingKey> {
    let mut key = option_env!("OLO_BROWSER_SIGNING_PUBLIC").map(str::to_owned);
    if cfg!(any(debug_assertions, feature = "development"))
        && let Ok(public) = env::var("OLO_BROWSER_ENGINE_DEV_KEY")
    {
        key = Some(public);
    }
    let mut raw = [0; 32];
    hex::decode_to_slice(key.ok_or_else(|| invalid("This Browser build has no engine signing key"))?, &mut raw).map_err(|_| invalid("Invalid Browser signing key"))?;
    VerifyingKey::from_bytes(&raw).map_err(|_| invalid("Invalid Browser signing key"))
}

fn bounded(path: PathBuf, limit: u64) -> io::Result<Vec<u8>> {
    let mut bytes = Vec::new();
    let file = OpenOptions::new().read(true).custom_flags((rustix::fs::OFlags::NOFOLLOW | rustix::fs::OFlags::NONBLOCK).bits() as i32).open(path)?;
    if !file.metadata()?.is_file() {
        return Err(invalid("Expected a regular file in Browser package"));
    }
    file.take(limit + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > limit {
        return Err(invalid("Oversized Browser manifest or signature"));
    }
    Ok(bytes)
}

pub struct Installation {
    pub root: PathBuf,
    pub digest: String,
    pub bytes: u64,
    backends: Vec<Backend>,
    _reader: File,
}

fn installed_digest(root: &Path) -> Option<&str> {
    let name = root.file_name()?.to_str()?;
    (root.parent()?.file_name()? == "Versions" && name.len() == 64 && name.bytes().all(|c| c.is_ascii_hexdigit())).then_some(name)
}

/// The installer can switch Current while a Start Page is waiting for
/// its first navigation. Keep that window with its own executable.
pub fn running_version() -> Option<PathBuf> {
    let exe = env::current_exe().ok()?;
    let root = exe.parent()?.parent()?;
    installed_digest(root)?;
    exe.ends_with(BROWSER).then(|| root.to_owned())
}

fn running_release(exe: &Path) -> io::Result<Option<(&Path, &'static str)>> {
    let Some(version) = option_env!("OLO_RELEASE_VERSION") else { return Ok(None) };
    let prefix = exe.parent().and_then(Path::parent).ok_or_else(|| invalid("Missing Browser installation prefix"))?;
    Ok(Some((prefix, version)))
}

/// Setup and older updaters copy share/olo one file at a time. Give each
/// release its own receipt so installing it can't redirect a running UI.
pub fn bundled_version() -> io::Result<Option<PathBuf>> {
    if let Some(root) = running_version() {
        return Ok(Some(root));
    }
    let exe = env::current_exe()?;
    let Some((prefix, version)) = running_release(&exe)? else { return Ok(None) };
    release_directory(prefix, version).map(Some)
}

fn release_directory(prefix: &Path, version: &str) -> io::Result<PathBuf> {
    if !version.starts_with(|c: char| c.is_ascii_alphanumeric()) || !version.bytes().all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b)) {
        return Err(invalid("Invalid Browser release name"));
    }
    let base = prefix.join("share/olo/Browser/Engine");
    let receipt = bounded(base.join("Releases").join(version), 65)?;
    let Some(digest) = receipt.strip_suffix(b"\n") else { return Err(invalid("Incomplete Browser receipt")) };
    if digest.len() != 64 || !digest.iter().all(u8::is_ascii_hexdigit) {
        return Err(invalid("Invalid Browser receipt"));
    }
    let root = base.join("Versions").join(std::str::from_utf8(digest).map_err(|_| invalid("Invalid Browser receipt"))?);
    if !root.symlink_metadata()?.is_dir() {
        return Err(invalid("Expected a Browser version directory"));
    }
    Ok(root)
}

impl Installation {
    pub fn verify(root: &Path) -> io::Result<Self> {
        Self::open(root, &trust()?, None)
    }

    /// Check what Setup will install, including the copy launched by Deskbar.
    pub fn verify_release(prefix: &Path) -> io::Result<Self> {
        if cfg!(any(debug_assertions, feature = "development")) {
            return Err(invalid("A development build cannot verify an Olo release"));
        }
        let version = option_env!("OLO_RELEASE_VERSION").ok_or_else(|| invalid("Missing Browser release name"))?;
        let root = release_directory(prefix, version)?;
        Self::open(&root, &trust()?, Some(File::open(prefix.join(BROWSER))?))
    }

    pub(crate) fn for_browser(root: &Path, mut progress: impl FnMut(u64, u64) -> bool) -> io::Result<Self> {
        // An update may already have replaced bin/olo-browser. Check the
        // executable that opened this window, even after its last unlink.
        let exe = env::current_exe()?;
        Self::inspect(root, &trust()?, Some(File::open("/proc/self/exe")?), running_release(&exe)?, &mut progress)
    }

    /// Verify the running Browser and the entire package on a worker thread.
    /// Return false from the progress callback to stop reading the package.
    pub fn check_for_browser(root: &Path, progress: impl FnMut(u64, u64) -> bool) -> io::Result<()> {
        Self::for_browser(root, progress).map(drop)
    }

    /// About Browser checks the selected backend against the same signed set as launch.
    pub fn check_backend_for_browser(root: &Path, backend: Backend, progress: impl FnMut(u64, u64) -> bool) -> io::Result<()> {
        Self::for_browser(root, progress)?.require_backend(backend)
    }

    /// Return `Unsupported` if this signed set omits the selected backend.
    pub fn require_backend(&self, backend: Backend) -> io::Result<()> {
        if !self.backends.contains(&backend) {
            return Err(io::Error::new(io::ErrorKind::Unsupported, format!("This Browser package does not include {}", backend.name())));
        }
        Ok(())
    }

    fn open(root: &Path, key: &VerifyingKey, ui: Option<File>) -> io::Result<Self> {
        Self::inspect(root, key, ui, None, &mut |_, _| true)
    }

    /// List the engines offered at first launch without reading every
    /// library. Opening a page still verifies every file and the running UI.
    pub fn choices(root: &Path) -> io::Result<Vec<Backend>> {
        Ok(Self::signed_manifest(&root.canonicalize()?, &trust()?)?.1)
    }

    fn signed_manifest(root: &Path, key: &VerifyingKey) -> io::Result<(Manifest, Vec<Backend>, String)> {
        let body = bounded(root.join(MANIFEST), MAX_MANIFEST)?;
        let sig = bounded(root.join(SIGNATURE), 64)?;
        let signature = Signature::from_slice(&sig).map_err(|_| invalid("Invalid Browser signature"))?;
        key.verify_strict(&body, &signature).map_err(|_| invalid("Browser package signature did not verify"))?;
        let digest = hex::encode(Sha256::digest(&body));
        if installed_digest(root).is_some_and(|name| name != digest) {
            return Err(invalid("Browser version directory does not match its manifest"));
        }
        let manifest: Manifest = serde_json::from_slice(&body)?;
        let backends = backends(&manifest.files)?;
        if manifest.pins != Pins::for_backends(&backends) || manifest.abi != 1 || manifest.profile != PROFILE || manifest.architecture != env::consts::ARCH {
            return Err(invalid("Browser needs a matching engine and profile format"));
        }
        Ok((manifest, backends, digest))
    }

    fn inspect(root: &Path, key: &VerifyingKey, ui: Option<File>, release: Option<(&Path, &str)>, progress: &mut dyn FnMut(u64, u64) -> bool) -> io::Result<Self> {
        let root = root.canonicalize()?;
        let lock = OpenOptions::new().read(true).custom_flags(rustix::fs::OFlags::DIRECTORY.bits() as i32).open(&root)?;
        lock.try_lock_shared()?;
        let (manifest, backends, digest) = Self::signed_manifest(&root, key)?;
        let bytes = manifest.files.values().try_fold(0u64, |size, artifact| size.checked_add(artifact.size)).ok_or_else(|| invalid("Invalid Browser package size"))?;
        // The signed inventory includes the window executable. Hash it
        // separately only when the caller runs a different copy.
        let mut ui = ui;
        if let Some(file) = &ui {
            let running = file.metadata()?;
            let bundled = root.join(BROWSER).symlink_metadata()?;
            if running.dev() == bundled.dev() && running.ino() == bundled.ino() {
                ui = None;
            }
        }
        let ui_size = if ui.is_some() { manifest.files.get(BROWSER).map_or(0, |file| file.size) } else { 0 };
        let mut scan = Scan::new(Some(&manifest), bytes.saturating_add(ui_size), progress);
        if let Some((prefix, version)) = release
            && release_directory(prefix, version).as_ref().ok() == Some(&root)
        {
            scan.release_prefix = Some(prefix);
        }
        scan.progress(0)?;
        if inventory(&root, &mut scan)? != manifest.files {
            return Err(invalid("Browser package contents changed after signing"));
        }
        if let Some(file) = ui
            && scan_file(file, BROWSER, &mut scan)? != manifest.files[BROWSER]
        {
            return Err(invalid("Browser and the installed engine belong to different builds"));
        }
        Ok(Self { root, digest, bytes, backends, _reader: lock })
    }

    /// Switch a complete staged copy on the same filesystem. An interrupted
    /// activation can leave a verified version next to the old selection.
    pub fn activate(&self, base: &Path) -> io::Result<()> {
        // Reject a destination inside the signed tree before creating
        // even the first missing directory there.
        let base = std::path::absolute(base)?;
        let mut parent = base.as_path();
        while !parent.try_exists()? {
            if parent.file_name().is_none() {
                return Err(invalid("Invalid Browser installation directory"));
            }
            parent = parent.parent().ok_or_else(|| invalid("Missing installation parent"))?;
        }
        if parent.canonicalize()?.starts_with(&self.root) {
            return Err(invalid("The engine directory cannot be inside a version"));
        }
        fs::create_dir_all(&base)?;
        let base = base.canonicalize()?;
        let dir = File::open(&base)?;
        dir.try_lock()?;
        let versions = base.join("Versions");
        fs::create_dir_all(&versions)?;
        if !versions.symlink_metadata()?.is_dir() {
            return Err(invalid("Browser needs a local Versions directory"));
        }
        let target = versions.join(&self.digest);
        if self.root != target {
            if target.try_exists()? {
                return Err(io::Error::new(io::ErrorKind::AlreadyExists, "Version already installed"));
            }
            sync_version(&self.root)?;
            fs::rename(&self.root, &target)?;
            File::open(&versions)?.sync_all()?;
        }
        let staging = tempfile::Builder::new().prefix(".activate-").tempdir_in(&base)?;
        symlink(Path::new("Versions").join(&self.digest), staging.path().join("Current"))?;
        fs::rename(staging.path().join("Current"), base.join("Current"))?;
        dir.sync_all()
    }
}

// The selection must survive a power loss with every file it names.
// Only the installer pays this cost, once per newly downloaded version.
fn sync_version(path: &Path) -> io::Result<()> {
    for entry in fs::read_dir(path)? {
        let entry = entry?;
        let ty = entry.file_type()?;
        if ty.is_dir() {
            sync_version(&entry.path())?;
        } else if ty.is_file() {
            File::open(entry.path())?.sync_all()?;
        } else {
            return Err(invalid("Unexpected entry in a Browser version"));
        }
    }
    File::open(path)?.sync_all()
}

const MARKER: &str = "OloProfile";

/// A fresh profile needs a durable format number before its worker can write.
/// Keep the file private until the package check has passed and the
/// selected tab still needs this profile.
pub(crate) struct ProfileMarker(tempfile::NamedTempFile);

impl ProfileMarker {
    pub(crate) fn missing(path: &Path) -> io::Result<bool> {
        Ok(!path.join(MARKER).try_exists()?)
    }

    pub(crate) fn stage(path: &Path) -> io::Result<Self> {
        use std::os::unix::fs::DirBuilderExt;
        fs::DirBuilder::new().recursive(true).mode(0o700).create(path)?;
        let mut file = tempfile::NamedTempFile::new_in(path)?;
        writeln!(file, "{PROFILE}")?;
        file.as_file().sync_all()?;
        Ok(Self(file))
    }

    pub(crate) fn publish(self, path: &Path) -> io::Result<()> {
        if self.0.path().parent() != Some(path) {
            return Err(invalid("Browser profile changed during launch"));
        }
        if let Err(e) = self.0.persist_noclobber(path.join(MARKER))
            && e.error.kind() != io::ErrorKind::AlreadyExists
        {
            return Err(e.error);
        }
        File::open(path)?.sync_all()
    }
}

/// The worker checks the file on disk even if the window prepared it.
/// Another version can have created the profile in the meantime.
pub(crate) fn check_profile(path: &Path) -> io::Result<()> {
    if ProfileMarker::missing(path)? {
        ProfileMarker::stage(path)?.publish(path)?;
    }
    if bounded(path.join(MARKER), 32)? != format!("{PROFILE}\n").as_bytes() {
        return Err(invalid("This profile needs a different version of Browser"));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use ed25519_dalek::{Signer, SigningKey};
    use std::os::unix::fs::PermissionsExt;

    fn components(root: &Path, name: &str, parts: &[&str]) {
        for component in parts {
            let path = root.join(component);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(&path, format!("{component} {name}")).unwrap();
            fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
        }
    }

    fn staged(base: &Path, name: &str, key: &SigningKey) -> PathBuf {
        let root = base.join(name);
        components(&root, name, SHARED);
        components(&root, name, LADYBIRD);
        let sig = key.sign(&prepare(&root).unwrap());
        fs::write(root.join(SIGNATURE), sig.to_bytes()).unwrap();
        root
    }

    #[test]
    fn a_signed_package_only_offers_the_backends_it_includes() {
        let dir = tempfile::tempdir().unwrap();
        let key = SigningKey::from_bytes(&[9; 32]);
        let open = |root: &Path| Installation::open(root, &key.verifying_key(), None).unwrap();
        let first = staged(dir.path(), "legacy", &key);
        let legacy: serde_json::Value = serde_json::from_slice(&fs::read(first.join(MANIFEST)).unwrap()).unwrap();
        assert_eq!(legacy["format"], 1);
        assert_eq!(legacy["engine"], Backend::Ladybird.version());
        assert_eq!(legacy["revision"], Backend::Ladybird.revision());
        assert_eq!(legacy["hub"], Backend::Ladybird.protocol());
        assert!(legacy.get("backends").is_none());
        let ladybird = open(&first);
        ladybird.require_backend(Backend::Ladybird).unwrap();
        assert_eq!(ladybird.require_backend(Backend::Chromium).unwrap_err().kind(), io::ErrorKind::Unsupported);

        let root = dir.path().join("chromium");
        components(&root, "one", SHARED);
        components(&root, "one", CHROMIUM);
        let sig = key.sign(&prepare(&root).unwrap());
        fs::write(root.join(SIGNATURE), sig.to_bytes()).unwrap();
        let chromium = open(&root);
        chromium.require_backend(Backend::Chromium).unwrap();
        assert_eq!(chromium.require_backend(Backend::Ladybird).unwrap_err().kind(), io::ErrorKind::Unsupported);
    }

    #[test]
    fn combined_packages_need_both_complete_engines_and_matching_pins() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("both");
        let key = SigningKey::from_bytes(&[7; 32]);
        components(&root, "set", SHARED);
        components(&root, "set", LADYBIRD);
        components(&root, "set", CHROMIUM);
        let helper = root.join("lib/chromium/olo-cef");
        fs::set_permissions(&helper, fs::Permissions::from_mode(0o644)).unwrap();
        assert!(prepare(&root).is_err());
        fs::set_permissions(&helper, fs::Permissions::from_mode(0o755)).unwrap();
        let manifest: serde_json::Value = serde_json::from_slice(&prepare(&root).unwrap()).unwrap();
        assert_eq!(manifest["format"], 2);
        let signed = |manifest: &serde_json::Value| {
            let body = serde_json::to_vec(manifest).unwrap();
            fs::write(root.join(MANIFEST), &body).unwrap();
            fs::write(root.join(SIGNATURE), key.sign(&body).to_bytes()).unwrap();
            Installation::open(&root, &key.verifying_key(), None)
        };
        let both = signed(&manifest).unwrap();
        both.require_backend(Backend::Ladybird).unwrap();
        both.require_backend(Backend::Chromium).unwrap();
        drop(both);

        let mut stale = manifest.clone();
        stale["backends"][1]["protocol"] = "older".into();
        assert!(signed(&stale).is_err());
        let mut unknown = manifest.clone();
        unknown["adapter"] = "../other.so".into();
        assert!(signed(&unknown).is_err());
        let mut mixed = manifest.clone();
        mixed["backends"].as_array_mut().unwrap().remove(0);
        assert!(signed(&mixed).is_err());
        let mut incomplete = manifest;
        let worker = "lib/chromium/olo-browser-engine";
        incomplete["files"].as_object_mut().unwrap().remove(worker).unwrap();
        fs::remove_file(root.join(worker)).unwrap();
        assert!(signed(&incomplete).is_err());
    }

    #[test]
    fn an_old_updater_with_umask_002_can_open_only_its_signed_browser() {
        let home = tempfile::tempdir().unwrap();
        let prefix = home.path();
        let base = prefix.join("share/olo/Browser/Engine");
        let version = "2026.12.17-b181";
        let key = SigningKey::from_bytes(&[8; 32]);
        let stage = staged(prefix, "stage", &key);
        let digest = Installation::open(&stage, &key.verifying_key(), None).unwrap().digest;
        let root = base.join("Versions").join(&digest);
        fs::create_dir_all(base.join("Versions")).unwrap();
        fs::create_dir_all(base.join("Releases")).unwrap();
        fs::rename(stage, &root).unwrap();
        fs::write(base.join("Releases").join(version), format!("{digest}\n")).unwrap();
        let mode = |p: &Path| p.metadata().unwrap().mode() & 0o7777;
        let set = |p: &Path, mode| fs::set_permissions(p, fs::Permissions::from_mode(mode)).unwrap();
        let check = |version| Installation::inspect(&root, &key.verifying_key(), Some(File::open(root.join(BROWSER)).unwrap()), Some((prefix, version)), &mut |_, _| true);
        let icons = root.join("share/olo/icons");
        set(&root, 0o775);
        set(&icons, 0o775);
        assert!(Installation::open(&root, &key.verifying_key(), None).is_err());
        assert!(check("other").is_err());
        let signature = fs::read(root.join(SIGNATURE)).unwrap();
        fs::write(root.join(SIGNATURE), [0; 64]).unwrap();
        assert!(check(version).is_err());
        assert_eq!(mode(&root), 0o775);
        fs::write(root.join(SIGNATURE), signature).unwrap();
        check(version).unwrap();
        assert_eq!((mode(&root), mode(&icons)), (0o755, 0o755));
        let outside = prefix.join("outside");
        fs::rename(&icons, &outside).unwrap();
        set(&outside, 0o775);
        symlink(&outside, &icons).unwrap();
        assert!(check(version).is_err());
        assert_eq!(mode(&outside), 0o775);
        fs::remove_file(&icons).unwrap();
        fs::rename(outside, &icons).unwrap();
        set(&icons, 0o777);
        assert!(check(version).is_err());
        assert_eq!(mode(&icons), 0o777);
    }

    #[test]
    fn an_update_keeps_the_open_browsers_signed_version_for_rollback() {
        let temp = tempfile::tempdir().unwrap();
        let prefix = temp.path();
        let base = prefix.join("share/olo/Browser/Engine");
        let receipts = base.join("Releases");
        fs::create_dir_all(&receipts).unwrap();
        fs::create_dir_all(base.join("Versions")).unwrap();
        let ui = prefix.join(BROWSER);
        fs::create_dir_all(ui.parent().unwrap()).unwrap();
        let install = |version: &str, key: &SigningKey| {
            let stage = staged(prefix, version, key);
            let digest = Installation::open(&stage, &key.verifying_key(), None).unwrap().digest;
            let root = base.join("Versions").join(&digest);
            fs::rename(stage, &root).unwrap();
            fs::write(receipts.join(version), format!("{digest}\n")).unwrap();
            fs::copy(root.join(BROWSER), prefix.join("next")).unwrap();
            fs::rename(prefix.join("next"), &ui).unwrap();
            root
        };
        let old = SigningKey::from_bytes(&[5; 32]);
        let new = SigningKey::from_bytes(&[6; 32]);
        let first = install("2026.12.16-b181", &old);
        let running = File::open(&ui).unwrap();
        let second = install("2026.12.17-a192", &new);
        let previous = release_directory(prefix, "2026.12.16-b181").unwrap();
        let current = release_directory(prefix, "2026.12.17-a192").unwrap();
        assert_eq!((previous, current), (first.clone(), second.clone()));
        let check = |root: &Path, key: &SigningKey, file| Installation::open(root, &key.verifying_key(), Some(file));
        check(&first, &old, running).unwrap();
        check(&second, &new, File::open(&ui).unwrap()).unwrap();
        assert!(check(&first, &old, File::open(&ui).unwrap()).is_err());
        assert!(check(&second, &old, File::open(&ui).unwrap()).is_err());
        fs::copy(first.join(BROWSER), &ui).unwrap();
        check(&first, &old, File::open(&ui).unwrap()).unwrap();
        fs::write(receipts.join("broken"), b"../Current\n").unwrap();
        assert!(release_directory(prefix, "broken").is_err());
        symlink(receipts.join("2026.12.16-b181"), receipts.join("link")).unwrap();
        assert!(release_directory(prefix, "link").is_err());
        assert!(!base.join("Current").exists());
    }

    #[test]
    fn activation_keeps_the_running_set_and_rejects_partial_or_mixed_updates() {
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path();
        let key = SigningKey::from_bytes(&[3; 32]);
        let open = |path: &Path| Installation::open(path, &key.verifying_key(), None);
        let current = base.join("Current");
        let first = staged(base, "one", &key);
        assert!(open(&first).unwrap().activate(&first).is_err());
        assert!(!first.join("Versions").exists());
        let nested = first.join("new-store");
        assert!(open(&first).unwrap().activate(&nested).is_err());
        assert!(!nested.exists());
        let versions = base.join("Versions");
        symlink(&first, &versions).unwrap();
        assert!(open(&first).unwrap().activate(base).is_err());
        assert!(!current.exists());
        fs::remove_file(versions).unwrap();
        open(&first).unwrap().activate(base).unwrap();
        let running = open(&current).unwrap();
        let update = staged(base, "two", &key);
        for (dir, mode) in [(update.clone(), 0o775), (update.join("bin"), 0o757)] {
            let original = dir.metadata().unwrap().permissions();
            fs::set_permissions(&dir, fs::Permissions::from_mode(mode)).unwrap();
            assert!(open(&update).is_err());
            fs::set_permissions(&dir, original).unwrap();
        }
        let mislabeled = base.join("Versions").join("0".repeat(64));
        fs::rename(&update, &mislabeled).unwrap();
        assert!(open(&mislabeled).is_err());
        fs::rename(&mislabeled, &update).unwrap();
        let attempt = Installation::inspect(&update, &key.verifying_key(), None, None, &mut |done, total| done < total / 2);
        assert_eq!(attempt.err().unwrap().kind(), io::ErrorKind::Interrupted);
        assert_eq!(open(&current).unwrap().digest, running.digest);
        assert!(Installation::open(&update, &key.verifying_key(), Some(File::open(running.root.join(BROWSER)).unwrap())).is_err());
        let window = update.join(BROWSER);
        let signed_window = fs::read(&window).unwrap();
        fs::copy(running.root.join(BROWSER), &window).unwrap();
        assert!(Installation::open(&update, &key.verifying_key(), Some(File::open(&window).unwrap())).is_err());
        fs::write(&window, signed_window).unwrap();
        let rules = update.join("share/Browser/Shield.txt");
        let approved = fs::read(&rules).unwrap();
        File::options().write(true).open(&rules).unwrap().set_len(256 * 1024).unwrap();
        let oversized = Installation::inspect(&update, &key.verifying_key(), None, None, &mut |checked, total| {
            assert!(checked <= total, "Verification read past the signed package size");
            true
        });
        assert!(oversized.is_err());
        fs::write(&rules, vec![b'x'; approved.len()]).unwrap();
        assert!(open(&update).is_err());
        assert_eq!(open(&current).unwrap().digest, running.digest);
        fs::write(&rules, approved).unwrap();
        let helper = update.join("libexec/ladybird-render");
        let good = fs::read(&helper).unwrap();
        fs::copy(running.root.join("libexec/ladybird-render"), &helper).unwrap();
        assert!(open(&update).is_err());
        fs::remove_file(&helper).unwrap();
        assert!(open(&update).is_err());
        symlink(running.root.join(WORKER), &helper).unwrap();
        assert!(open(&update).is_err());
        fs::remove_file(&helper).unwrap();
        fs::write(&helper, good).unwrap();
        fs::set_permissions(&helper, fs::Permissions::from_mode(0o755)).unwrap();
        assert_eq!(open(&current).unwrap().digest, running.digest);
        open(&update).unwrap().activate(base).unwrap();
        assert_ne!(open(&current).unwrap().digest, running.digest);
        assert_eq!(open(&running.root).unwrap().digest, running.digest);
        open(&running.root).unwrap().activate(base).unwrap();
        assert_eq!(open(&current).unwrap().digest, running.digest);
        let untrusted = staged(base, "three", &SigningKey::from_bytes(&[4; 32]));
        assert!(open(&untrusted).is_err());
    }

    #[test]
    fn an_older_engine_leaves_a_newer_profile_intact() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("Profile");
        check_profile(&path).unwrap();
        check_profile(&path).unwrap();
        let fresh = temp.path().join("New");
        let pending = ProfileMarker::stage(&fresh).unwrap();
        assert!(!fresh.join(MARKER).exists());
        fs::write(fresh.join(MARKER), b"2\n").unwrap();
        pending.publish(&fresh).unwrap();
        assert!(check_profile(&fresh).is_err());
        assert_eq!(fs::read(fresh.join(MARKER)).unwrap(), b"2\n");
    }
}
