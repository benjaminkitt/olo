//! A direct, explicitly paired transfer of one packed otalk app or layer.
//! Opening a profile and reviewing a package never use the network. The
//! recipient keeps the file in a private inbox until someone installs it.
//! Run network and disk operations on a worker.

#![forbid(unsafe_code)]

mod channel;
mod transfer;
pub use channel::Cancel;
pub use transfer::{Delivery, Phase, Progress, Receiver};

use std::{
    collections::BTreeMap,
    fs::{self, File},
    io::Write,
    os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt},
    path::{Path, PathBuf},
};

use anyhow::{Context, Result, ensure};
use olo_files::file::{open_regular, read_bounded};
use olo_pqc::tls;
use otalk_package::{Inspection, MAX_ARCHIVE, inspect_bytes};
use rustls::{
    RootCertStore,
    pki_types::{CertificateDer, PrivatePkcs8KeyDer},
};
use serde::{Deserialize, Serialize};

pub const FORMAT: u32 = 1;
const DNS: &str = "otalk.olo";
const CARD_LIMIT: u64 = 64 * 1024;

#[derive(Clone, Debug)]
pub struct Station {
    root: PathBuf,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct Peer {
    pub name: String,
    pub fingerprint: String,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Card {
    format: u32,
    name: String,
    certificate: Vec<u8>,
}

impl Card {
    fn peer(&self) -> Result<Peer> {
        ensure!(self.format == FORMAT, "This card needs a different version of otalk.");
        ensure!(!self.name.trim().is_empty() && self.name.len() <= 128 && !self.name.contains(char::is_control), "Use a name of 1 to 128 bytes without control characters.");
        let mut roots = RootCertStore::empty();
        roots.add(CertificateDer::from(self.certificate.as_slice()))?;
        Ok(Peer { name: self.name.clone(), fingerprint: tls::sha384_hex(&self.certificate) })
    }

    fn read(path: &Path) -> Result<Self> {
        let bytes = read_bounded(open_regular(path)?, CARD_LIMIT)?;
        Ok(serde_json::from_slice(&bytes)?)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Offer {
    pub format: u32,
    pub bytes: u64,
    pub inspection: Inspection,
}

fn file_bytes(path: &Path) -> Result<Vec<u8>> {
    Ok(read_bounded(open_regular(path)?, MAX_ARCHIVE as u64)?)
}

fn offer(bytes: &[u8]) -> Result<Offer> {
    Ok(Offer { format: FORMAT, bytes: bytes.len() as u64, inspection: inspect_bytes(bytes)? })
}

pub fn inspect(path: impl AsRef<Path>) -> Result<Offer> {
    offer(&file_bytes(path.as_ref())?)
}

fn private(path: &Path) -> Result<()> {
    fs::DirBuilder::new().mode(0o700).recursive(true).create(path)?;
    let m = path.symlink_metadata()?;
    ensure!(m.is_dir() && m.mode() & 0o077 == 0 && m.uid() == rustix::process::geteuid().as_raw(), "Choose a private inbox directory you own.");
    Ok(())
}

fn write_new(path: &Path, bytes: &[u8]) -> Result<()> {
    let folder = path.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or(Path::new("."));
    let mut file = tempfile::NamedTempFile::new_in(folder)?;
    file.write_all(bytes)?;
    file.as_file().sync_all()?;
    file.persist_noclobber(path)?;
    File::open(folder)?.sync_all()?;
    Ok(())
}

fn alias_name(alias: &str) -> Result<()> {
    ensure!(!alias.is_empty() && alias.len() <= 48 && alias.bytes().all(|b| b.is_ascii_alphanumeric() || b"-_".contains(&b)), "Use a peer name of 1 to 48 letters, digits, underscores or hyphens.");
    Ok(())
}

impl Station {
    pub fn open(profile: impl AsRef<Path>) -> Result<Self> {
        if profile.as_ref().try_exists()? {
            ensure!(profile.as_ref().symlink_metadata()?.is_dir(), "Choose a profile directory without a symbolic link.");
        }
        let root = profile.as_ref().join(".sharing");
        private(&root)?;
        private(&root.join("peers"))?;
        private(&root.join("inbox"))?;
        Ok(Self { root })
    }

    fn identity(&self) -> Result<(CertificateDer<'static>, PrivatePkcs8KeyDer<'static>)> {
        let folder = self.root.join("identity");
        if !folder.try_exists()? {
            let pair = tls::generate_mldsa87_self_signed(DNS).map_err(anyhow::Error::msg)?;
            let staging = tempfile::tempdir_in(&self.root)?;
            fs::set_permissions(staging.path(), fs::Permissions::from_mode(0o700))?;
            write_new(&staging.path().join("certificate.der"), pair.cert.as_ref())?;
            write_new(&staging.path().join("private.der"), pair.key.secret_pkcs8_der())?;
            match olo_files::file::rename_new(staging.path(), &folder) {
                Ok(()) => File::open(&self.root)?.sync_all()?,
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
                Err(e) => return Err(e.into()),
            }
        }
        private(&folder)?;
        let read = |name: &str| -> Result<Vec<u8>> {
            let path = folder.join(name);
            let meta = path.symlink_metadata()?;
            ensure!(meta.is_file() && meta.mode() & 0o077 == 0 && meta.uid() == rustix::process::geteuid().as_raw(), "Restore the private sharing identity from a backup.");
            Ok(read_bounded(open_regular(&path)?, CARD_LIMIT)?)
        };
        Ok((read("certificate.der")?.into(), read("private.der")?.into()))
    }

    pub fn card(&self, name: &str, path: impl AsRef<Path>) -> Result<Peer> {
        let (cert, _) = self.identity()?;
        let card = Card { format: FORMAT, name: name.into(), certificate: cert.to_vec() };
        let peer = card.peer()?;
        write_new(path.as_ref(), &serde_json::to_vec(&card)?)?;
        Ok(peer)
    }

    fn paired_path(&self, alias: &str) -> Result<PathBuf> {
        alias_name(alias)?;
        Ok(self.root.join("peers").join(alias))
    }

    pub fn pair(&self, alias: &str, path: impl AsRef<Path>, expected: &str) -> Result<Peer> {
        let target = self.paired_path(alias)?;
        let card = Card::read(path.as_ref())?;
        let peer = card.peer()?;
        ensure!(expected == peer.fingerprint, "The fingerprint differs. Confirm it with the recipient.");
        let (own, _) = self.identity()?;
        ensure!(own.as_ref() != card.certificate, "Choose another profile's card.");
        if target.try_exists()? {
            ensure!(Card::read(&target)?.peer()? == peer, "This name belongs to another peer. Forget it before pairing again.");
        } else {
            write_new(&target, &serde_json::to_vec(&card)?)?;
        }
        Ok(peer)
    }

    fn paired(&self, alias: &str) -> Result<Card> {
        let path = self.paired_path(alias)?;
        ensure!(path.symlink_metadata().is_ok_and(|m| m.is_file()), "Pair with {alias} before sharing a file.");
        Card::read(&path).context("Cannot read the peer card")
    }

    pub fn peers(&self) -> Result<BTreeMap<String, Peer>> {
        let mut peers = BTreeMap::new();
        for entry in fs::read_dir(self.root.join("peers"))? {
            let name = entry?.file_name().into_string().map_err(|_| anyhow::anyhow!("Invalid peer name."))?;
            if !name.starts_with('.') {
                peers.insert(name.clone(), self.paired(&name)?.peer()?);
            }
        }
        Ok(peers)
    }

    pub fn forget(&self, alias: &str) -> Result<()> {
        fs::remove_file(self.paired_path(alias)?)?;
        File::open(self.root.join("peers"))?.sync_all()?;
        Ok(())
    }
}
