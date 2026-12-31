//! Tar, plain or in gzip, bzip2, xz or zstd: read and written (GNU tar's
//! headers, long names, permissions, times, symbolic and hard links).

use std::{
    cell::Cell,
    collections::{HashMap, hash_map::Entry as Slot},
    ffi::OsStr,
    fs::File,
    io::{self, Read, Seek, Write},
    os::unix::{ffi::OsStrExt, fs::MetadataExt},
    path::PathBuf,
    sync::atomic::{AtomicBool, Ordering},
};

use tar::{Archive, Builder, EntryType, Header, HeaderMode};

use crate::{
    Codec, Control, Entry, EntryKind, Error, Result, safe_path,
    sink::{Sink, WalkKind, Walked},
    stopped_or,
};

fn bad(e: io::Error) -> Error {
    if e.kind() == io::ErrorKind::Other || e.kind() == io::ErrorKind::InvalidData || e.kind() == io::ErrorKind::UnexpectedEof { Error::Bad(e.to_string()) } else { Error::Io(e) }
}

// tar reads long names, long link targets and PAX extensions into
// memory before returning an entry. Bound the headers for one entry,
// leaving its payload to stream regardless of size.
const HEADER_BYTES: u64 = 1 << 20;

struct Stream<'a, R> {
    reader: R,
    left: &'a Cell<u64>,
    cancel: &'a AtomicBool,
}

impl<R: Read> Read for Stream<'_, R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if self.cancel.load(Ordering::Relaxed) {
            return Err(io::Error::other(Error::Cancelled));
        }
        let left = self.left.get();
        if left == 0 && !buf.is_empty() {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "A tar entry has too much header data."));
        }
        let allowed = left.min(buf.len() as u64) as usize;
        let n = self.reader.read(&mut buf[..allowed])?;
        self.left.set(left - n as u64);
        Ok(n)
    }
}

fn entries<R: Read>(reader: R, cancel: &AtomicBool, mut visit: impl FnMut(&mut tar::Entry<'_, Stream<'_, R>>) -> Result<bool>) -> Result<()> {
    let left = Cell::new(HEADER_BYTES);
    let mut a = Archive::new(Stream { reader, left: &left, cancel });
    for entry in a.entries().map_err(bad)? {
        if cancel.load(Ordering::Relaxed) {
            return Err(Error::Cancelled);
        }
        let mut e = entry.map_err(bad)?;
        // Skipping an entry also reads its data and the padding up to
        // the next 512-byte block. Sparse holes take no bytes in the tar.
        let size = if e.header().entry_type().is_gnu_sparse() { e.header().entry_size().map_err(bad)? } else { e.size() };
        left.set((size.saturating_add(511) & !511).saturating_add(HEADER_BYTES));
        if !visit(&mut e)? {
            break;
        }
    }
    Ok(())
}

/// A PAX mtime supersedes the fixed header, which often holds zero
/// for a date before 1970. Keep the second containing the instant,
/// even for a fraction just before the epoch.
fn pax_seconds(text: &str) -> Option<i64> {
    let (whole, fraction) = text.split_once('.').unwrap_or((text, "0"));
    let seconds = whole.parse::<i64>().ok()?;
    if fraction.is_empty() || !fraction.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    if whole.starts_with('-') && fraction.bytes().any(|b| b != b'0') { seconds.checked_sub(1) } else { Some(seconds) }
}

fn mtime<R: Read>(entry: &mut tar::Entry<'_, R>) -> Option<i64> {
    // The low 64 bits also recover negative times from older Olo archives.
    let mut time = entry.header().mtime().ok().map(|t| t as i64);
    if let Ok(Some(fields)) = entry.pax_extensions() {
        for field in fields.flatten().filter(|f| f.key_bytes() == b"mtime") {
            time = field.value().ok().and_then(pax_seconds);
        }
    }
    time
}

pub fn list(file: File, codec: Codec, cancel: &AtomicBool) -> Result<Vec<Entry>> {
    let mut out = Vec::new();
    entries(codec.reader(file)?, cancel, |e| {
        let h = e.header();
        let name = String::from_utf8_lossy(&e.path_bytes()).into_owned();
        let link = || e.link_name_bytes().map(|l| String::from_utf8_lossy(&l).into_owned()).unwrap_or_default();
        let kind = match h.entry_type() {
            EntryType::Directory => EntryKind::Dir,
            EntryType::Symlink => EntryKind::Symlink(link()),
            EntryType::Link => EntryKind::Hardlink(link()),
            EntryType::Regular | EntryType::Continuous | EntryType::GNUSparse => EntryKind::File,
            _ => return Ok(true),
        };
        out.push(Entry { path: safe_path(&name), name, kind, size: e.size(), mode: h.mode().ok(), mtime: mtime(e), encrypted: false });
        Ok(true)
    })?;
    Ok(out)
}

/// Resolve chains in archive names before stripping the chosen folder.
/// Remember the end of each chain so a long chain is walked only once.
fn original(links: &mut HashMap<PathBuf, PathBuf>, mut path: PathBuf) -> Result<PathBuf> {
    let mut chain = Vec::new();
    while let Some(target) = links.remove(&path) {
        chain.push(path);
        path = target;
    }
    if chain.contains(&path) {
        return Err(Error::Bad("A hard link refers to itself.".into()));
    }
    for link in chain {
        links.insert(link, path.clone());
    }
    Ok(path)
}

pub fn extract(mut file: File, codec: Codec, sink: &mut Sink, ctl: &Control) -> Result<()> {
    let size = file.metadata()?.len();
    ctl.total(size);
    let mut links = HashMap::new();
    let mut wanted = Vec::new();
    entries(codec.reader(ctl.counted(&file))?, ctl.cancel, |e| {
        let name = String::from_utf8_lossy(&e.path_bytes()).into_owned();
        let Some(path) = safe_path(&name) else { return Ok(true) };
        let h = e.header();
        let (kind, mode) = (h.entry_type(), h.mode().ok());
        if kind == EntryType::Link {
            if let Some(target) = e.link_name_bytes().and_then(|t| safe_path(&String::from_utf8_lossy(&t))) {
                links.insert(path.clone(), target.clone());
                if let Some(rel) = sink.map(path) {
                    ctl.item(&name)?;
                    wanted.push((rel, target));
                }
            }
            return Ok(true);
        }
        let Some(rel) = sink.map(path) else { return Ok(true) };
        ctl.item(&name)?;
        match kind {
            EntryType::Directory => sink.dir(&rel, mode, mtime(e))?,
            EntryType::Symlink => {
                if let Some(link) = e.link_name_bytes() {
                    sink.symlink(&rel, OsStr::from_bytes(&link));
                }
            }
            EntryType::Regular | EntryType::Continuous | EntryType::GNUSparse => {
                let time = mtime(e);
                sink.file(&rel, e, mode, time).map_err(|err| stopped_or(err, ctl))?;
            }
            _ => {}
        }
        Ok(true)
    })?;
    let mut needed = HashMap::new();
    for (rel, target) in wanted {
        ctl.check()?;
        let target = original(&mut links, target)?;
        if let Some(plain) = sink.map(target.clone()) {
            sink.hardlink(&rel, plain);
        } else {
            match needed.entry(target) {
                Slot::Vacant(slot) => {
                    slot.insert(rel);
                }
                Slot::Occupied(slot) => sink.hardlink(&rel, slot.get().clone()),
            }
        }
    }
    // A selected hard link can refer to an earlier file outside the
    // selection. Read that file under the first selected name only.
    if !needed.is_empty() {
        file.rewind()?;
        ctl.total(size.saturating_mul(2));
        entries(codec.reader(ctl.counted(file))?, ctl.cancel, |e| {
            if matches!(e.header().entry_type(), EntryType::Regular | EntryType::Continuous | EntryType::GNUSparse)
                && let Some(rel) = safe_path(&String::from_utf8_lossy(&e.path_bytes())).and_then(|path| needed.remove(&path))
            {
                let (mode, mtime) = (e.header().mode().ok(), mtime(e));
                sink.file(&rel, e, mode, mtime).map_err(|err| stopped_or(err, ctl))?;
            }
            Ok(!needed.is_empty())
        })?;
        if !needed.is_empty() {
            return Err(Error::Bad("A linked file is missing.".into()));
        }
    }
    Ok(())
}

/// A file written through a compression, finished at the end.
enum Out {
    Plain(io::BufWriter<File>),
    Gz(flate2::write::GzEncoder<io::BufWriter<File>>),
    Bz(bzip2::write::BzEncoder<io::BufWriter<File>>),
    Xz(liblzma::write::XzEncoder<io::BufWriter<File>>),
    Zst(zstd::stream::write::Encoder<'static, io::BufWriter<File>>),
}

impl Write for Out {
    fn write(&mut self, b: &[u8]) -> io::Result<usize> {
        match self {
            Out::Plain(w) => w.write(b),
            Out::Gz(w) => w.write(b),
            Out::Bz(w) => w.write(b),
            Out::Xz(w) => w.write(b),
            Out::Zst(w) => w.write(b),
        }
    }
    fn flush(&mut self) -> io::Result<()> {
        match self {
            Out::Plain(w) => w.flush(),
            Out::Gz(w) => w.flush(),
            Out::Bz(w) => w.flush(),
            Out::Xz(w) => w.flush(),
            Out::Zst(w) => w.flush(),
        }
    }
}

impl Out {
    fn new(f: File, codec: Codec) -> io::Result<Out> {
        let w = io::BufWriter::with_capacity(1 << 16, f);
        Ok(match codec {
            Codec::None => Out::Plain(w),
            Codec::Gzip => Out::Gz(flate2::write::GzEncoder::new(w, flate2::Compression::default())),
            Codec::Bzip2 => Out::Bz(bzip2::write::BzEncoder::new(w, bzip2::Compression::default())),
            Codec::Xz => Out::Xz(liblzma::write::XzEncoder::new(w, 6)),
            Codec::Zstd => Out::Zst(zstd::stream::write::Encoder::new(w, 3)?),
        })
    }

    fn finish(self) -> io::Result<()> {
        let mut w = match self {
            Out::Plain(w) => w,
            Out::Gz(w) => w.finish()?,
            Out::Bz(w) => w.finish()?,
            Out::Xz(w) => w.finish()?,
            Out::Zst(w) => w.finish()?,
        };
        w.flush()?;
        w.get_ref().sync_all()
    }
}

pub fn compress(walked: &[Walked], file: File, codec: Codec, ctl: &Control) -> Result<()> {
    let mut b = Builder::new(Out::new(file, codec)?);
    b.follow_symlinks(false);
    b.mode(HeaderMode::Complete);
    for w in walked {
        ctl.item(&w.name)?;
        let mut h = Header::new_gnu();
        h.set_metadata_in_mode(&w.metadata, HeaderMode::Complete);
        // tar writes the low eight bytes as an unsigned number. GNU tar
        // needs the sign extended through the entire 12-byte binary field.
        let seconds = w.metadata.mtime();
        if seconds < 0 {
            h.as_old_mut().mtime.copy_from_slice(&i128::from(seconds).to_be_bytes()[4..]);
        }
        match &w.kind {
            WalkKind::Dir => {
                h.set_size(0);
                b.append_data(&mut h, format!("{}/", w.name), io::empty()).map_err(|e| stopped_or(e, ctl))?;
            }
            WalkKind::Symlink(target) => {
                h.set_size(0);
                b.append_link(&mut h, &w.name, target).map_err(|e| stopped_or(e, ctl))?;
            }
            WalkKind::File => {
                w.with_source(ctl, |r| b.append_data(&mut h, &w.name, r).map_err(|e| stopped_or(e, ctl)))?;
            }
        }
    }
    b.into_inner().map_err(|e| stopped_or(e, ctl))?.finish()?;
    Ok(())
}
