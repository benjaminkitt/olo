//! The recipient sees the offer before accepting any payload. File names
//! always come from verified digests. A sender cannot choose a local path.

use std::{
    fs::{self, File},
    io::{Read, Write},
    net::{SocketAddr, TcpListener},
    os::unix::fs::{MetadataExt, PermissionsExt},
    path::{Path, PathBuf},
};

use anyhow::{Context, Result, bail, ensure};
use olo_files::file::{open_regular, read_bounded};
use otalk_package::MAX_ARCHIVE;
use rustix::fs::{AtFlags, Dir, Mode, OFlags, openat, unlinkat};
use serde::{Deserialize, Serialize, de::DeserializeOwned};

use crate::{Cancel, FORMAT, Offer, Station, channel::Connection, file_bytes, offer, private, write_new};

const FRAME: usize = 256 * 1024;
const CHUNK: usize = 64 * 1024;
const STAGING: &str = ".otalk-incoming-v1-";
const SUFFIX: usize = 12;
const DIRECTORY: OFlags = OFlags::RDONLY.union(OFlags::DIRECTORY).union(OFlags::CLOEXEC).union(OFlags::NOFOLLOW);

// A receiver holds a shared lock from before creating its staging folder
// through publication. Cleanup skips the inbox while any receiver writes.
fn reclaim(path: &Path) -> Result<()> {
    let inbox: File = rustix::fs::open(path, DIRECTORY, Mode::empty())?.into();
    if inbox.try_lock().is_err() {
        return Ok(());
    }
    for entry in Dir::read_from(&inbox)? {
        let entry = entry?;
        if let Ok(name) = entry.file_name().to_str()
            && name.starts_with(STAGING)
        {
            let _ = discard(&inbox, name);
        }
    }
    Ok(())
}

// Leave old unnamed temp directories and anything unrecognized alone.
// Open the parent before inspecting its entries and never follow a link.
fn discard(inbox: &File, name: &str) -> Result<()> {
    let Some((digest, suffix)) = name.strip_prefix(STAGING).and_then(|id| id.split_once('-')) else { return Ok(()) };
    if suffix.len() != SUFFIX || !suffix.bytes().all(|b| b.is_ascii_alphanumeric()) || digest_name(digest).is_err() {
        return Ok(());
    }
    let dir: File = openat(inbox, name, DIRECTORY, Mode::empty())?.into();
    let meta = dir.metadata()?;
    let owner = rustix::process::geteuid().as_raw();
    if meta.uid() != owner || meta.mode() & 0o077 != 0 {
        return Ok(());
    }
    let archive = format!("{digest}.otpack");
    let mut files = Vec::new();
    for entry in Dir::read_from(&dir)? {
        let entry = entry?;
        let filename = entry.file_name().to_str()?;
        if matches!(filename, "." | "..") {
            continue;
        }
        if filename != archive && filename != "receipt.json" {
            return Ok(());
        }
        let file: File = openat(&dir, filename, OFlags::PATH | OFlags::NOFOLLOW | OFlags::CLOEXEC, Mode::empty())?.into();
        let info = file.metadata()?;
        if !info.is_file() || info.nlink() != 1 || info.uid() != owner || info.mode() & 0o077 != 0 {
            return Ok(());
        }
        files.push(filename.to_owned());
    }
    for file in files {
        unlinkat(&dir, file.as_str(), AtFlags::empty())?;
    }
    unlinkat(inbox, name, AtFlags::REMOVEDIR)?;
    Ok(())
}

// The whole folder is private until the rename. Writing directly to these
// two known names lets a future receiver identify even a partial write.
fn staged(dir: &File, name: &str, bytes: &[u8]) -> Result<()> {
    let mut file: File = openat(dir, name, OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::CLOEXEC | OFlags::NOFOLLOW, Mode::RUSR | Mode::WUSR)?.into();
    file.write_all(bytes)?;
    file.sync_all()?;
    Ok(())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Phase {
    Waiting,
    Connecting,
    Offline,
    Offered,
    Declined,
    Transferring,
    Verifying,
    Delivered,
    Cancelled,
}

#[derive(Debug, Clone, Copy, Serialize)]
pub struct Progress {
    pub phase: Phase,
    pub bytes: u64,
    pub total: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Delivery {
    pub sha256: String,
    pub bytes: u64,
    pub peer: String,
    /// A forgotten alias can later name another certificate.
    #[serde(default)]
    pub peer_id: String,
    pub file: String,
    pub duplicate: bool,
    pub id: String,
    pub kind: String,
    pub version: u32,
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Response {
    Accept,
    Complete,
    Decline,
    Received { sha256: String, duplicate: bool },
}

fn send_json(stream: &mut impl Write, value: &impl Serialize) -> Result<()> {
    let body = serde_json::to_vec(value)?;
    ensure!(body.len() <= FRAME, "The transfer manifest exceeds 256 KiB.");
    stream.write_all(&(body.len() as u32).to_be_bytes())?;
    stream.write_all(&body)?;
    stream.flush()?;
    Ok(())
}

fn read_json<T: DeserializeOwned>(stream: &mut impl Read) -> Result<T> {
    let mut size = [0; 4];
    stream.read_exact(&mut size)?;
    let size = u32::from_be_bytes(size) as usize;
    ensure!((1..=FRAME).contains(&size), "Invalid transfer message length.");
    let mut bytes = vec![0; size];
    stream.read_exact(&mut bytes)?;
    Ok(serde_json::from_slice(&bytes)?)
}

fn digest_name(id: &str) -> Result<()> {
    ensure!(id.len() == 64 && id.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)), "Use the SHA-256 shown in the package preview.");
    Ok(())
}

fn delivery(offer: &Offer, alias: &str, peer_id: String, duplicate: bool) -> Delivery {
    let package = &offer.inspection;
    Delivery {
        sha256: package.sha256.clone(),
        bytes: offer.bytes,
        peer: alias.into(),
        peer_id,
        file: format!("{}.otpack", package.sha256),
        duplicate,
        id: package.id.clone(),
        kind: package.kind.clone(),
        version: package.version,
    }
}

struct ProgressSink<'a> {
    notify: &'a mut dyn FnMut(Progress),
    cancel: &'a Cancel,
    total: u64,
    done: u64,
}

impl ProgressSink<'_> {
    fn report(&mut self, phase: Phase) {
        (self.notify)(Progress { phase, bytes: self.done, total: self.total });
    }

    fn copied(&mut self, count: usize) -> Result<()> {
        self.done += count as u64;
        self.report(Phase::Transferring);
        self.cancel.check()?;
        Ok(())
    }

    fn finish(&mut self, result: Result<Delivery>) -> Result<Delivery> {
        if result.is_ok() {
            self.report(Phase::Delivered);
        } else if self.cancel.check().is_err() {
            self.report(Phase::Cancelled);
        }
        result
    }
}

pub struct Receiver {
    station: Station,
    socket: TcpListener,
}

impl Station {
    /// Nothing listens until the recipient explicitly opens an address.
    pub fn listen(&self, bind: SocketAddr) -> Result<Receiver> {
        reclaim(&self.root.join("inbox"))?;
        if !bind.ip().is_loopback() {
            olo_net::watch();
        }
        let socket = TcpListener::bind(bind)?;
        socket.set_nonblocking(true)?;
        Ok(Receiver { station: self.clone(), socket })
    }

    /// Check the selected file against the digest the sender reviewed.
    /// Pin its bytes in memory for this one bounded transfer.
    pub fn send(&self, to: &str, address: SocketAddr, path: impl AsRef<Path>, expected: &str, cancel: &Cancel, mut progress: impl FnMut(Progress)) -> Result<Delivery> {
        let cancel = &cancel.watching(&self.paired_path(to)?)?;
        let peer = self.paired(to)?;
        let peer_id = peer.peer()?.fingerprint;
        let confirm = || -> Result<()> {
            cancel.check()?;
            ensure!(self.paired(to)?.certificate == peer.certificate, "This pairing was withdrawn.");
            Ok(())
        };
        let bytes = file_bytes(path.as_ref())?;
        let offer = offer(&bytes)?;
        ensure!(offer.inspection.sha256 == expected, "The file changed. Review the offer again before sending.");
        if !address.ip().is_loopback() {
            olo_net::watch();
        }
        let mut sink = ProgressSink { notify: &mut progress, cancel, total: offer.bytes, done: 0 };
        let result = (|| {
            sink.report(Phase::Connecting);
            let connection = match Connection::connect(address, cancel) {
                Ok(socket) => socket,
                Err(e) => {
                    if cancel.check().is_ok() {
                        sink.report(Phase::Offline);
                        return Err(e).with_context(|| format!("Cannot reach {to}. Ask them to start receiving and try again."));
                    }
                    return Err(e.into());
                }
            };
            let mut socket = self.client(&peer, connection)?;
            confirm()?;
            send_json(&mut socket, &offer)?;
            sink.report(Phase::Offered);
            match read_json::<Response>(&mut socket)? {
                Response::Accept => {}
                Response::Decline => {
                    sink.report(Phase::Declined);
                    bail!("{to} declined the offer.");
                }
                _ => bail!("The recipient did not accept the manifest."),
            }
            confirm()?;
            for part in bytes.chunks(CHUNK) {
                cancel.check()?;
                socket.write_all(part)?;
                sink.copied(part.len())?;
            }
            // Let Stop win even when the entire file fit in one write.
            confirm()?;
            send_json(&mut socket, &Response::Complete)?;
            sink.report(Phase::Verifying);
            let reply = read_json::<Response>(&mut socket).context("No receipt arrived. Send the same file again to check its delivery.")?;
            let Response::Received { sha256, duplicate } = reply else { bail!("The recipient could not verify this package.") };
            ensure!(sha256 == offer.inspection.sha256, "The receipt names a different package.");
            Ok(delivery(&offer, to, peer_id, duplicate))
        })();
        sink.finish(result)
    }

    fn save(&self, from: &str, peer_id: String, offer: &Offer, bytes: &[u8], cancel: &Cancel) -> Result<Delivery> {
        let mut receipt = delivery(offer, from, peer_id, false);
        let inbox = self.root.join("inbox");
        let folder = inbox.join(&receipt.sha256);
        let gate: File = rustix::fs::open(&inbox, DIRECTORY, Mode::empty())?.into();
        gate.lock_shared()?;
        let prefix = format!("{STAGING}{}-", receipt.sha256);
        let staging = tempfile::Builder::new().prefix(&prefix).rand_bytes(SUFFIX).permissions(fs::Permissions::from_mode(0o700)).tempdir_in(&inbox)?.keep();
        let name = staging.file_name().and_then(|n| n.to_str()).context("Invalid delivery folder.")?;
        let published = (|| -> Result<bool> {
            let dir: File = openat(&gate, name, DIRECTORY, Mode::empty())?.into();
            staged(&dir, &receipt.file, bytes)?;
            staged(&dir, "receipt.json", &serde_json::to_vec(&receipt)?)?;
            dir.sync_all()?;
            cancel.check()?;
            match olo_files::file::rename_new(&staging, &folder) {
                Ok(()) => Ok(true),
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => Ok(false),
                Err(e) => Err(e.into()),
            }
        })();
        if matches!(published, Ok(true)) {
            gate.sync_all()?;
        } else {
            let _ = discard(&gate, name);
            published?;
            // The bytes are common to all senders. A receipt belongs to
            // exactly one peer, even if two profiles use the same alias.
            self.received(&receipt.sha256)?;
            let lock = File::open(&folder)?;
            lock.lock()?;
            cancel.check()?;
            let receipts = self.receipts(&receipt.sha256)?;
            receipt.duplicate = receipts.iter().any(|r| r.peer_id == receipt.peer_id);
            if !receipt.duplicate {
                let path = folder.join(format!("receipt-{}.json", receipt.peer_id));
                write_new(&path, &serde_json::to_vec(&receipt)?)?;
            }
        }
        Ok(receipt)
    }

    fn receipts(&self, digest: &str) -> Result<Vec<Delivery>> {
        digest_name(digest)?;
        let folder = self.root.join("inbox").join(digest);
        ensure!(folder.try_exists()?, "There is no delivery with this digest.");
        private(&folder)?;
        let read = |path: &Path| -> Result<Delivery> {
            ensure!(path.symlink_metadata()?.is_file(), "The receipt is missing.");
            let receipt: Delivery = serde_json::from_slice(&read_bounded(open_regular(path)?, FRAME as u64)?)?;
            ensure!(receipt.sha256 == digest && receipt.file == format!("{digest}.otpack"), "This receipt names another file.");
            Ok(receipt)
        };
        let mut receipts = vec![read(&folder.join("receipt.json"))?];
        for entry in fs::read_dir(folder)? {
            let path = entry?.path();
            if let Some(name) = path.file_name().and_then(|n| n.to_str()).filter(|s| s.starts_with("receipt-")) {
                let receipt = read(&path)?;
                ensure!(name == format!("receipt-{}.json", receipt.peer_id), "This receipt names another peer.");
                receipts.push(receipt);
            }
        }
        Ok(receipts)
    }

    pub fn inbox(&self) -> Result<Vec<Delivery>> {
        reclaim(&self.root.join("inbox"))?;
        let mut result = Vec::new();
        for entry in fs::read_dir(self.root.join("inbox"))? {
            let name = entry?.file_name();
            if let Some(id) = name.to_str().filter(|n| !n.starts_with('.')) {
                result.extend(self.receipts(id)?);
            }
        }
        result.sort_by(|a, b| (&a.sha256, &a.peer_id).cmp(&(&b.sha256, &b.peer_id)));
        Ok(result)
    }

    pub fn received(&self, digest: &str) -> Result<PathBuf> {
        let receipt = self.receipts(digest)?.remove(0);
        let path = self.root.join("inbox").join(digest).join(&receipt.file);
        ensure!(path.symlink_metadata()?.is_file() && crate::inspect(&path)?.inspection.sha256 == digest, "The received package changed. Ask for another copy.");
        Ok(path)
    }
}

impl Receiver {
    pub fn addr(&self) -> Result<SocketAddr> {
        Ok(self.socket.local_addr()?)
    }

    /// Accept one connection from the selected peer. The host explicitly
    /// approves this manifest before any package bytes are sent.
    pub fn receive(&self, from: &str, cancel: &Cancel, accept: impl FnOnce(&Offer) -> bool, mut progress: impl FnMut(Progress)) -> Result<Delivery> {
        let cancel = &cancel.watching(&self.station.paired_path(from)?)?;
        let peer = self.station.paired(from)?;
        let peer_id = peer.peer()?.fingerprint;
        let mut sink = ProgressSink { notify: &mut progress, cancel, total: 0, done: 0 };
        let result = (|| {
            sink.report(Phase::Waiting);
            let connection = Connection::accept(&self.socket, cancel)?;
            let mut socket = self.station.server(&peer, connection)?;
            let selected = read_json::<Offer>(&mut socket)?;
            ensure!(selected.format == FORMAT && (1..=MAX_ARCHIVE as u64).contains(&selected.bytes), "Unsupported offer or package size.");
            digest_name(&selected.inspection.sha256)?;
            sink.total = selected.bytes;
            sink.report(Phase::Offered);
            if !accept(&selected) {
                send_json(&mut socket, &Response::Decline)?;
                sink.report(Phase::Declined);
                bail!("The offer was declined.");
            }
            cancel.check()?;
            send_json(&mut socket, &Response::Accept)?;
            let mut bytes = vec![0; selected.bytes as usize];
            for part in bytes.chunks_mut(CHUNK) {
                cancel.check()?;
                socket.read_exact(part)?;
                sink.copied(part.len())?;
            }
            ensure!(matches!(read_json::<Response>(&mut socket)?, Response::Complete), "The sender stopped before completing this transfer.");
            sink.report(Phase::Verifying);
            ensure!(offer(&bytes)? == selected, "The file differs from the offer. The inbox is unchanged.");
            ensure!(self.station.paired(from)?.certificate == peer.certificate, "This pairing was withdrawn.");
            let delivery = self.station.save(from, peer_id, &selected, &bytes, cancel)?;
            // The file is durable even if the sender lost the acknowledgement.
            let _ = send_json(&mut socket, &Response::Received { sha256: delivery.sha256.clone(), duplicate: delivery.duplicate });
            Ok(delivery)
        })();
        sink.finish(result)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::{DirBuilderExt, symlink};

    #[test]
    fn simultaneous_receivers_publish_one_delivery() -> Result<()> {
        let root = tempfile::tempdir_in("/var/tmp")?;
        let station = Station::open(root.path())?;
        let packed = root.path().join("weekly.otpack");
        let source = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../data/otalk/layers/weekly-totals.otalk");
        otalk_package::Layer::open(source)?.pack(&packed)?;
        let bytes = fs::read(&packed)?;
        let selection = offer(&bytes)?;
        let start = std::sync::Barrier::new(3);
        let receive = || {
            start.wait();
            station.save("source", "one".into(), &selection, &bytes, &Cancel::new()?)
        };
        std::thread::scope(|threads| -> Result<()> {
            let a = threads.spawn(receive);
            let b = threads.spawn(receive);
            start.wait();
            let _ = station.inbox()?;
            assert_ne!(a.join().unwrap()?.duplicate, b.join().unwrap()?.duplicate);
            Ok(())
        })?;
        assert_eq!(station.inbox()?.len(), 1);
        assert_eq!(fs::read(station.received(&selection.inspection.sha256)?)?, bytes);
        assert_eq!(fs::read_dir(station.root.join("inbox"))?.count(), 1);
        Ok(())
    }

    #[test]
    fn interrupted_receives_leave_no_bytes_and_never_remove_live_or_unknown_files() -> Result<()> {
        let root = tempfile::tempdir_in("/var/tmp")?;
        let station = Station::open(root.path())?;
        let inbox = station.root.join("inbox");
        let digest = "a".repeat(64);
        let name = |n| format!(".otalk-incoming-v1-{digest}-{n:012}");
        let stage = |n| -> Result<PathBuf> {
            let dir = inbox.join(name(n));
            fs::DirBuilder::new().mode(0o700).create(&dir)?;
            write_new(&dir.join(format!("{digest}.otpack")), b"incomplete")?;
            Ok(dir)
        };
        let active = File::open(&inbox)?;
        active.lock_shared()?;
        let pending = stage(1)?;
        let ready = stage(2)?;
        write_new(&ready.join("receipt.json"), b"receipt")?;
        let unknown = stage(3)?;
        write_new(&unknown.join("notes.txt"), b"mine")?;
        let external = root.path().join("original");
        write_new(&external, b"outside")?;
        let linked = stage(4)?;
        symlink(&external, linked.join("receipt.json"))?;
        symlink(&unknown, inbox.join(name(5)))?;
        let legacy = inbox.join(".tmpABC123");
        fs::create_dir(&legacy)?;
        write_new(&legacy.join("receipt.json"), b"other")?;
        assert!(station.inbox()?.is_empty());
        assert!(pending.exists() && ready.exists());
        drop(active);
        assert!(Station::open(root.path())?.inbox()?.is_empty());
        assert!(!pending.exists() && !ready.exists());
        assert_eq!(fs::read(unknown.join("notes.txt"))?, b"mine");
        assert_eq!(fs::read(unknown.join(format!("{digest}.otpack")))?, b"incomplete");
        assert_eq!(fs::read(linked.join("receipt.json"))?, b"outside");
        assert!(inbox.join(name(5)).is_symlink());
        assert_eq!(fs::read(legacy.join("receipt.json"))?, b"other");
        Ok(())
    }
}
