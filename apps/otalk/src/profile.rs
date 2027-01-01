//! The profile is the unit of isolation for installed source, records and running apps.

use anyhow::{Context, Result, bail, ensure};
use otalk_package::Registry;
use std::fs::{self, DirBuilder, File, OpenOptions};
use std::io::{Read, Write};
use std::os::unix::fs::{DirBuilderExt, FileTypeExt, MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};

#[derive(Clone, Debug)]
pub struct Profile {
    pub root: PathBuf,
    pub key: String,
}

pub fn private(path: &Path) -> Result<()> {
    DirBuilder::new().recursive(true).mode(0o700).create(path)?;
    let info = fs::symlink_metadata(path)?;
    // SAFETY: geteuid has no arguments and doesn't retain pointers.
    ensure!(info.is_dir() && info.uid() == unsafe { libc::geteuid() } && info.mode() & 0o077 == 0, "Choose a private directory you own (mode 0700). Check {}.", path.display());
    Ok(())
}

impl Profile {
    pub fn new(path: Option<&Path>) -> Result<Self> {
        let path = path.map(Path::to_owned).unwrap_or_else(|| olo_xdg::data_dir().join("otalk"));
        ensure!(path.is_absolute(), "Use an absolute path for --profile.");
        private(&path)?;
        let root = path.canonicalize()?;
        let digest = blake3::hash(root.as_os_str().as_encoded_bytes());
        let key = digest.to_hex()[..24].to_string();
        Ok(Self { root, key })
    }

    pub fn registry(&self) -> Registry {
        Registry::new(&self.root)
    }

    fn socket_directory(&self, runtime: &Path) -> Result<PathBuf> {
        // A Linux socket path can use 107 bytes before the terminating NUL.
        let fits = |p: &Path| p.as_os_str().len() + "/offers-".len() + 24 <= 107;
        let local = self.root.join(".run");
        if fits(&local) {
            return Ok(local);
        }
        let dir = runtime.join(format!("otalk-{}", self.key));
        if fits(&dir) {
            return Ok(dir);
        }
        let dir = runtime.join(format!("ot-{}", self.key));
        if fits(&dir) {
            return Ok(dir);
        }
        // A personal app nests a second profile for Rex. Retain the
        // full 96 bits of the profile key in a shorter directory name.
        use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
        let digest = blake3::hash(self.root.as_os_str().as_encoded_bytes());
        let dir = runtime.join(URL_SAFE_NO_PAD.encode(&digest.as_bytes()[..12]));
        ensure!(fits(&dir), "Choose a shorter runtime directory for local sockets.");
        Ok(dir)
    }

    pub fn run(&self) -> Result<PathBuf> {
        let dir = self.socket_directory(&olo_xdg::runtime_dir())?;
        private(&dir)?;
        Ok(dir)
    }

    pub fn lock(&self, name: &str) -> Result<File> {
        Ok(OpenOptions::new().mode(0o600).custom_flags(libc::O_NOFOLLOW).create(true).truncate(false).read(true).write(true).open(self.run()?.join(name))?)
    }

    // Only the shared sample records depend on the seeded week. A
    // standalone utility reports actual scan and sample times.
    pub fn fixture(&self) -> Result<bool> {
        match read(&self.root.join(".fixture"), 16) {
            Ok(s) if matches!(s.as_slice(), b"atlas" | b"rae" | b"blank" | b"large") => Ok(true),
            Ok(s) if otalk_examples::DEMOS.iter().any(|id| id.as_bytes() == s) => Ok(false),
            Ok(_) => bail!("Unknown sample profile. Check .fixture."),
            Err(e) if e.downcast_ref::<std::io::Error>().is_some_and(|e| e.kind() == std::io::ErrorKind::NotFound) => Ok(false),
            Err(e) => Err(e),
        }
    }

    pub fn records(&self) -> Result<PathBuf> {
        let records = self.root.join(".records");
        private(&records)?;
        Ok(records)
    }
}

pub fn remove_socket(path: &Path) -> Result<()> {
    match fs::symlink_metadata(path) {
        Ok(info) => {
            ensure!(info.file_type().is_socket(), "Another file occupies {}.", path.display());
            fs::remove_file(path)?;
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => (),
        Err(e) => return Err(e.into()),
    }
    Ok(())
}

pub fn now() -> i64 {
    jiff::Timestamp::now().as_millisecond()
}

pub fn read(path: &Path, limit: u64) -> Result<Vec<u8>> {
    let mut bytes = Vec::new();
    let file = OpenOptions::new().read(true).custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK).open(path).with_context(|| format!("Cannot open {}.", path.display()))?;
    ensure!(file.metadata()?.is_file(), "Choose a regular file.");
    file.take(limit + 1).read_to_end(&mut bytes)?;
    ensure!(bytes.len() as u64 <= limit, "The file exceeds the {limit} byte limit.");
    Ok(bytes)
}

/// Export to a new file. A second export must never replace someone else's work.
pub fn export(path: &Path, bytes: &[u8]) -> Result<()> {
    let dir = path.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or(Path::new("."));
    let mut file = tempfile::NamedTempFile::new_in(dir)?;
    file.write_all(bytes)?;
    file.as_file().sync_all()?;
    file.persist_noclobber(path)?;
    File::open(dir)?.sync_all()?;
    Ok(())
}

/// Recovery records must reach the filesystem before another process
/// can observe the action they describe.
pub fn replace(path: &Path, bytes: &[u8]) -> Result<()> {
    let dir = path.parent().context("Missing profile folder.")?;
    let mut file = tempfile::NamedTempFile::new_in(dir)?;
    file.write_all(bytes)?;
    file.as_file().sync_all()?;
    file.persist(path)?;
    File::open(dir)?.sync_all()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;

    #[test]
    fn isolated_ui_lint_home_has_room_for_the_longest_offer_socket() {
        let p = Profile { root: PathBuf::from("/var/tmp/olo-live-lint-12345678901234567890/home/jobs/large/otalk/.otalk-hours-atlas"), key: "f".repeat(24) };
        let runtime = Path::new("/var/tmp/otalk-tests.000000/sessions/run");
        let dir = p.socket_directory(runtime).unwrap();
        assert!(dir.starts_with(runtime));
        assert!(dir.join(format!("offers-{}", p.key)).as_os_str().len() <= 107);
        let short = p.socket_directory(Path::new("/var/tmp/otalk-sessions.01/check-12345678/run")).unwrap();
        assert!(short.ends_with(format!("ot-{}", p.key)));
        assert!(short.join(format!("offers-{}", p.key)).as_os_str().len() <= 107);
        let nested = PathBuf::from(format!("/{}", "r".repeat(57)));
        let tight = p.socket_directory(&nested).unwrap();
        assert!(tight.starts_with(&nested));
        assert_eq!(tight.join(format!("offers-{}", p.key)).as_os_str().len(), 107);
        let other = Profile { root: p.root.join("rex-tools"), key: "b".repeat(24) };
        assert_ne!(other.socket_directory(&nested).unwrap(), tight);
        assert!(p.socket_directory(&runtime.join("long-directory-name")).is_err());
    }

    #[test]
    fn separate_profiles_and_noclobber_exports() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let a = Profile::new(Some(&tmp.path().join("atlas")))?;
        let b = Profile::new(Some(&tmp.path().join("rae")))?;
        assert_ne!(a.run()?, b.run()?);
        assert_ne!(a.records()?, b.records()?);
        assert_eq!(a.key, Profile::new(Some(&a.root.join(".")))?.key);
        let out = b.root.join("backup");
        export(&out, b"one")?;
        assert!(export(&out, b"two").is_err());
        assert!(remove_socket(&out).is_err());
        assert_eq!(read(&out, 3)?, b"one");
        assert!(read(&out, 2).is_err());
        symlink(&out, a.root.join("link"))?;
        assert!(read(&a.root.join("link"), 5).is_err());
        symlink(&b.root, a.root.join("directory"))?;
        assert!(Profile::new(Some(&a.root.join("directory"))).is_err());
        Ok(())
    }
}
