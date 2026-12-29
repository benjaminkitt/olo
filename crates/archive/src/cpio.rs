//! cpio (read): the "new" ASCII headers (070701, 070702: initramfs,
//! RPM's payload) and the portable old ones (070707), plain or in a
//! compression.

use std::{
    collections::HashMap,
    ffi::OsStr,
    fs::File,
    io::{self, Read, Seek},
    os::unix::ffi::OsStrExt,
    path::{Path, PathBuf},
    sync::atomic::{AtomicBool, Ordering},
};

use crate::{
    Codec, Control, Entry, EntryKind, Error, Result, safe_path,
    sink::{LINK_LIMIT, Sink},
    stopped_or,
};

pub fn is_cpio(h: &[u8]) -> bool {
    h.starts_with(b"070701") || h.starts_with(b"070702") || h.starts_with(b"070707")
}

type Inode = (u64, u64, u64);

struct Header {
    name: String,
    mode: u32,
    mtime: i64,
    size: u64,
    links: Option<Inode>,
    /// Bytes of padding after the data.
    pad: u64,
}

fn field(b: &[u8], radix: u32) -> io::Result<u64> {
    let s = std::str::from_utf8(b).map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "a cpio header that isn't text"))?;
    u64::from_str_radix(s, radix).map_err(|_| io::Error::new(io::ErrorKind::InvalidData, format!("“{s}” isn't a number")))
}

fn skip(r: &mut impl Read, n: u64) -> io::Result<()> {
    if io::copy(&mut r.take(n), &mut io::sink())? != n {
        return Err(io::ErrorKind::UnexpectedEof.into());
    }
    Ok(())
}

/// The next header, or None after the trailer.
fn next(r: &mut impl Read) -> io::Result<Option<Header>> {
    let mut magic = [0u8; 6];
    match crate::read_up_to(r, &mut magic)? {
        0 => return Ok(None),
        6 => {}
        _ => return Err(io::ErrorKind::UnexpectedEof.into()),
    }
    let (namesize, mode, mtime, size, links, newc) = match &magic {
        b"070701" | b"070702" => {
            let mut h = [0u8; 104];
            r.read_exact(&mut h)?;
            let f = |i: usize| field(&h[i * 8..i * 8 + 8], 16);
            let links = (f(4)? > 1).then_some((f(7)?, f(8)?, f(0)?));
            (f(11)?, f(1)? as u32, f(5)? as i64, f(6)?, links, true)
        }
        b"070707" => {
            let mut h = [0u8; 70];
            r.read_exact(&mut h)?;
            // dev ino mode uid gid nlink rdev (6 each), mtime 11, namesize 6, filesize 11
            let links = (field(&h[30..36], 8)? > 1).then_some((field(&h[..6], 8)?, 0, field(&h[6..12], 8)?));
            (field(&h[53..59], 8)?, field(&h[12..18], 8)? as u32, field(&h[42..53], 8)? as i64, field(&h[59..70], 8)?, links, false)
        }
        _ => return Err(io::Error::new(io::ErrorKind::InvalidData, "not a cpio header")),
    };
    if namesize == 0 || namesize > 64 * 1024 {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "a cpio name of no length"));
    }
    let mut name = vec![0u8; namesize as usize];
    r.read_exact(&mut name)?;
    if newc {
        let used = 110 + namesize;
        skip(r, (4 - used % 4) % 4)?;
    }
    let name = String::from_utf8_lossy(&name[..name.iter().position(|&b| b == 0).unwrap_or(name.len())]).into_owned();
    if name == "TRAILER!!!" {
        return Ok(None);
    }
    let pad = if newc { (4 - size % 4) % 4 } else { 0 };
    Ok(Some(Header { name, mode, mtime, size, links, pad }))
}

fn kind_of(mode: u32) -> Option<EntryKind> {
    match mode & 0o170000 {
        0o040000 => Some(EntryKind::Dir),
        0o100000 => Some(EntryKind::File),
        0o120000 => Some(EntryKind::Symlink(String::new())),
        _ => None,
    }
}

pub fn list(file: File, codec: Codec, cancel: &AtomicBool) -> Result<Vec<Entry>> {
    let mut r = codec.reader(file)?;
    let mut out = Vec::new();
    let mut groups: HashMap<Inode, Vec<usize>> = HashMap::new();
    while let Some(h) = next(&mut r).map_err(|e| Error::Bad(e.to_string()))? {
        if cancel.load(Ordering::Relaxed) {
            return Err(Error::Cancelled);
        }
        let mut kind = kind_of(h.mode);
        if let Some(EntryKind::Symlink(_)) = kind {
            let mut t = vec![0u8; h.size.min(4096) as usize];
            r.read_exact(&mut t)?;
            skip(&mut r, h.size - t.len() as u64 + h.pad)?;
            kind = Some(EntryKind::Symlink(String::from_utf8_lossy(&t).into_owned()));
        } else {
            skip(&mut r, h.size + h.pad)?;
        }
        let Some(kind) = kind else { continue };
        let name = h.name.trim_start_matches("./").to_owned();
        if name.is_empty() || name == "." {
            continue;
        }
        if kind == EntryKind::File
            && let Some(id) = h.links
        {
            groups.entry(id).or_default().push(out.len());
        }
        out.push(Entry { path: safe_path(&name), name, kind, size: h.size, mode: Some(h.mode & 0o7777), mtime: Some(h.mtime), encrypted: false });
    }
    for entries in groups.values() {
        let target = entries.iter().copied().find(|&i| out[i].size != 0).unwrap_or(entries[0]);
        for &i in entries {
            if i != target {
                out[i].kind = EntryKind::Hardlink(out[target].name.clone());
                out[i].size = out[target].size;
            }
        }
    }
    Ok(out)
}

/// newc usually stores a hard-linked file's bytes with its last name.
/// Write them under the first selected name, wherever the data appears.
#[derive(Default)]
struct Group {
    first: Option<(PathBuf, u32, i64)>,
    has_data: bool,
    written: bool,
}

fn write(r: &mut impl Read, h: &Header, rel: &Path, sink: &mut Sink, ctl: &Control) -> Result<()> {
    let mut data = (&mut *r).take(h.size);
    sink.file(rel, &mut data, Some(h.mode), Some(h.mtime)).map_err(|e| stopped_or(e, ctl))?;
    if data.limit() != 0 {
        return Err(Error::Bad(format!("“{}” ends too soon.", h.name)));
    }
    skip(r, h.pad).map_err(|e| stopped_or(e, ctl))
}

pub fn extract(mut file: File, codec: Codec, sink: &mut Sink, ctl: &Control) -> Result<()> {
    let size = file.metadata()?.len();
    ctl.total(size);
    let mut r = codec.reader(ctl.counted(&file))?;
    let mut groups: HashMap<Inode, Group> = HashMap::new();
    while let Some(h) = next(&mut r).map_err(|e| stopped_or(e, ctl))? {
        ctl.check()?;
        let name = h.name.trim_start_matches("./").to_owned();
        let rel = safe_path(&name).and_then(|r| sink.map(r));
        let (mode, mtime) = (Some(h.mode & 0o7777), Some(h.mtime));
        if let Some(id) = h.links
            && kind_of(h.mode) == Some(EntryKind::File)
        {
            let g = groups.entry(id).or_default();
            if let Some(rel) = rel {
                ctl.item(&name)?;
                if let Some((first, ..)) = &g.first {
                    sink.hardlink(&rel, first.clone());
                } else {
                    g.first = Some((rel, h.mode, h.mtime));
                }
            }
            g.has_data |= h.size != 0;
            if h.size != 0
                && !g.written
                && let Some((first, ..)) = &g.first
            {
                write(&mut r, &h, first, sink, ctl)?;
                g.written = true;
            } else {
                skip(&mut r, h.size + h.pad).map_err(|e| stopped_or(e, ctl))?;
            }
            continue;
        }
        match (kind_of(h.mode), rel) {
            (Some(EntryKind::Dir), Some(rel)) => {
                ctl.item(&name)?;
                sink.dir(&rel, mode, mtime)?;
                skip(&mut r, h.size + h.pad)?;
            }
            (Some(EntryKind::File), Some(rel)) => {
                ctl.item(&name)?;
                write(&mut r, &h, &rel, sink, ctl)?;
            }
            // (A target longer than a link can hold is left out, never cut.)
            (Some(EntryKind::Symlink(_)), Some(rel)) if h.size <= LINK_LIMIT as u64 => {
                let mut t = vec![0u8; h.size as usize];
                r.read_exact(&mut t)?;
                skip(&mut r, h.pad)?;
                sink.symlink(&rel, OsStr::from_bytes(&t));
            }
            _ => skip(&mut r, h.size + h.pad).map_err(|e| stopped_or(e, ctl))?,
        }
    }
    drop(r);
    let mut needed = HashMap::new();
    for (id, g) in groups {
        let Some((rel, mode, mtime)) = g.first else { continue };
        if !g.has_data {
            sink.file(&rel, &mut io::empty(), Some(mode), Some(mtime))?;
        } else if !g.written {
            needed.insert(id, rel);
        }
    }
    // The payload preceded every selected name. Revisit only that case.
    if !needed.is_empty() {
        file.rewind()?;
        ctl.total(size.saturating_mul(2));
        let mut r = codec.reader(ctl.counted(file))?;
        while let Some(h) = next(&mut r).map_err(|e| stopped_or(e, ctl))? {
            ctl.check()?;
            if h.size != 0
                && kind_of(h.mode) == Some(EntryKind::File)
                && let Some(rel) = h.links.and_then(|id| needed.remove(&id))
            {
                write(&mut r, &h, &rel, sink, ctl)?;
                if needed.is_empty() {
                    break;
                }
            } else {
                skip(&mut r, h.size + h.pad).map_err(|e| stopped_or(e, ctl))?;
            }
        }
        if !needed.is_empty() {
            return Err(Error::Bad("A linked file is missing.".into()));
        }
    }
    Ok(())
}
