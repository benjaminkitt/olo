//! File providers exchange one tar stream. Only plain files and directories
//! cross the boundary. Rebuild headers before relaying a remote archive.
use super::*;
use super::{preview::Stamp, upload};
use olo_rex_client::{BytesDataStream, RexStream};
use std::os::unix::fs::MetadataExt as _;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt};

#[path = "archive_time.rs"]
mod times;

pub(super) type Stream = BytesDataStream<RexStream>;
const MAX_ENTRIES: usize = 100_000;
const MAX_NAMES: usize = 16 << 20;
const BLOCK: usize = 512;
const END: [u8; BLOCK * 2] = [0; BLOCK * 2];
const INVALID: &str = "The file archive is incomplete or invalid.";
const CHANGED_FILE: &str = "A selected file or folder changed during the transfer.";

#[derive(Default, Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Count {
    pub entries: usize,
    pub size: u64,
}

impl Count {
    fn include(&mut self, bytes: u64) -> Result<(), String> {
        self.entries += 1;
        self.size = self.size.checked_add(bytes).ok_or(INVALID)?;
        if self.entries > MAX_ENTRIES {
            return Err("This folder contains too many entries to transfer.".into());
        }
        Ok(())
    }
}

fn safe_name(name: &str) -> bool {
    name.len() <= 4096 && !name.contains('\\') && name.split('/').all(leaf)
}

fn header(name: &str, dir: bool, size: u64) -> Result<tar::Header, String> {
    if !safe_name(name) {
        return Err(INVALID.into());
    }
    let mut h = tar::Header::new_ustar();
    h.set_entry_type(if dir { tar::EntryType::Directory } else { tar::EntryType::Regular });
    h.set_size(size);
    h.set_mode(if dir { 0o700 } else { 0o600 });
    h.set_path(name).map_err(message)?;
    h.set_cksum();
    Ok(h)
}

fn pax_field(key: &str, value: &str) -> String {
    let body = format!(" {key}={value}\n");
    let mut length = body.len() + 1;
    while length != body.len() + length.to_string().len() {
        length = body.len() + length.to_string().len();
    }
    format!("{length}{body}")
}

// Rebuild the path and time only. Never pass a host's ownership,
// permissions or extended attributes through to another machine.
fn wire_header(name: &str, directory: bool, size: u64, modified: SystemTime) -> Result<Vec<u8>, String> {
    if !safe_name(name) {
        return Err(INVALID.into());
    }
    let mut record = String::new();
    let mut h = if name.is_ascii()
        && let Ok(h) = header(name, directory, size)
    {
        h
    } else {
        record.push_str(&pax_field("path", name));
        header("entry", directory, size)?
    };
    times::write(&mut h, modified, &mut record);
    h.set_cksum();
    if record.is_empty() {
        return Ok(h.as_bytes().to_vec());
    }
    let length = record.len();
    let mut ext = header("PaxHeaders/path", false, length as u64)?;
    ext.set_entry_type(tar::EntryType::XHeader);
    ext.set_cksum();
    let mut bytes = ext.as_bytes().to_vec();
    bytes.extend_from_slice(record.as_bytes());
    bytes.extend_from_slice(&END[..padding(length as u64)]);
    bytes.extend_from_slice(h.as_bytes());
    Ok(bytes)
}

fn extended_path(mut records: &[u8]) -> Result<(Option<String>, Option<SystemTime>), String> {
    let mut name = None;
    let mut modified = None;
    while !records.is_empty() {
        let boundary = records.iter().position(|&b| b == b' ').ok_or(INVALID)?;
        let n = std::str::from_utf8(&records[..boundary]).map_err(message)?.parse::<usize>().map_err(message)?;
        let field = records.get(boundary + 1..n).and_then(|s| s.strip_suffix(b"\n")).ok_or(INVALID)?;
        let (key, value) = std::str::from_utf8(field).map_err(message)?.split_once('=').ok_or(INVALID)?;
        match key {
            "path" if name.is_none() && safe_name(value.trim_end_matches('/')) => name = Some(value.to_owned()),
            "mtime" if modified.is_none() => modified = Some(times::parse(value).ok_or(INVALID)?),
            "atime" | "ctime" if times::parse(value).is_some() => {}
            "uid" | "gid" | "uname" | "gname" => {}
            _ => return Err(INVALID.into()),
        }
        records = &records[n..];
    }
    Ok((name, modified))
}

fn padding(size: u64) -> usize {
    ((BLOCK as u64 - size % BLOCK as u64) % BLOCK as u64) as usize
}

// The destination can request a later item after the preceding upload
// finishes. Keep the identity from the offer until we read that root.
pub(super) struct DroppedPath {
    path: PathBuf,
    identity: (u64, u64, i64, i64),
}

impl DroppedPath {
    pub(super) fn new(path: PathBuf, metadata: &std::fs::Metadata) -> Self {
        Self { path, identity: identity(metadata) }
    }

    pub(super) async fn collect(&self) -> Result<Tree, String> {
        Tree::collect_root(self.path.clone(), Some(self)).await
    }
}

struct Member {
    path: PathBuf,
    name: String,
    file: Option<Stamp>,
    modified: SystemTime,
    identity: (u64, u64, i64, i64),
}

fn identity(m: &std::fs::Metadata) -> (u64, u64, i64, i64) {
    (m.dev(), m.ino(), m.ctime(), m.ctime_nsec())
}

pub(super) struct Tree {
    members: Vec<Member>,
    pub count: Count,
}

impl Tree {
    pub async fn collect(path: PathBuf) -> Result<Self, String> {
        Self::collect_root(path, None).await
    }

    async fn collect_root(path: PathBuf, mut offered: Option<&DroppedPath>) -> Result<Self, String> {
        let name = path.file_name().and_then(|s| s.to_str()).filter(|s| leaf(s)).ok_or(INVALID)?.to_owned();
        let mut names = name.len();
        let mut work = vec![(path, name)];
        let mut tree = Self { members: vec![], count: Count::default() };
        while let Some((path, name)) = work.pop() {
            let m = match tokio::fs::symlink_metadata(&path).await {
                Ok(m) => m,
                Err(e) if offered.is_some() && e.kind() == std::io::ErrorKind::NotFound => return Err(CHANGED_FILE.into()),
                Err(e) => return Err(message(e)),
            };
            if offered.take().is_some_and(|root| root.identity != identity(&m)) {
                return Err(CHANGED_FILE.into());
            }
            let stamp = Stamp::of(&m);
            if !m.is_dir() && stamp.is_none() {
                return Err("Folders can contain only regular files and folders.".into());
            }
            let size = stamp.map_or(0, |s| s.size);
            if !safe_name(&name) {
                return Err(INVALID.into());
            }
            tree.count.include(size)?;
            if m.is_dir() {
                let mut dir = tokio::fs::read_dir(&path).await.map_err(message)?;
                while let Some(child) = dir.next_entry().await.map_err(message)? {
                    let next = child.file_name().into_string().map_err(|_| INVALID)?;
                    let relative = format!("{name}/{next}");
                    names = names.saturating_add(relative.len());
                    if names > MAX_NAMES || work.len() + tree.members.len() >= MAX_ENTRIES || !leaf(&next) {
                        return Err("This folder is too large or has unsupported file names.".into());
                    }
                    work.push((child.path(), relative));
                }
            }
            tree.members.push(Member { path, name, file: stamp, modified: m.modified().map_err(message)?, identity: identity(&m) });
        }
        Ok(tree)
    }

    pub async fn send(&self, pane: &Pane, stream: &mut Stream) -> Result<(), String> {
        let said = olo_kit::tr!("Uploading {}…", self.members[0].name);
        let mut done = 0;
        let mut last = Instant::now();
        let mut buf = vec![0u8; 65536];
        pane.progress(said.clone(), 0, self.count.size);
        for member in &self.members {
            let size = member.file.map_or(0, |s| s.size);
            let h = wire_header(&member.name, member.file.is_none(), size, member.modified)?;
            stream.write_all(&h).await.map_err(message)?;
            let Some(stamp) = member.file else { continue };
            let mut file = upload::open(&member.path, stamp).await?;
            let mut remaining = size;
            while remaining > 0 {
                let n = remaining.min(buf.len() as u64) as usize;
                file.read_exact(&mut buf[..n]).await.map_err(message)?;
                stream.write_all(&buf[..n]).await.map_err(message)?;
                remaining -= n as u64;
                done += n as u64;
                if last.elapsed() >= Duration::from_millis(100) {
                    pane.check()?;
                    pane.progress(said.clone(), done, self.count.size);
                    last = Instant::now();
                }
            }
            if upload::inspect(&member.path).await? != stamp {
                return Err(CHANGED_FILE.into());
            }
            stream.write_all(&END[..padding(size)]).await.map_err(message)?;
        }
        for member in &self.members {
            if identity(&tokio::fs::symlink_metadata(&member.path).await.map_err(message)?) != member.identity {
                return Err(CHANGED_FILE.into());
            }
        }
        pane.check()?;
        stream.write_all(&END).await.map_err(message)
    }
}

pub(super) async fn send_data(stream: &mut Stream, name: &str, data: &[u8]) -> Result<(), String> {
    let size = data.len() as u64;
    let h = wire_header(name, false, size, SystemTime::now())?;
    stream.write_all(&h).await.map_err(message)?;
    stream.write_all(data).await.map_err(message)?;
    stream.write_all(&END[..padding(size)]).await.map_err(message)?;
    stream.write_all(&END).await.map_err(message)
}

pub(super) struct Expected<'a> {
    pub name: &'a str,
    pub directory: bool,
    pub entries: Option<usize>,
    pub size: Option<u64>,
}

pub(super) async fn receive(pane: &Pane, source: &Pane, stream: &mut Stream, want: Expected<'_>, stage: Option<&Path>, target: Option<&mut Stream>) -> Result<(), String> {
    let (mut tx, mut rx) = tokio::io::duplex(65536);
    let said = olo_kit::tr!("Downloading {} from {}…", want.name, source.label);
    let announced = want.size.unwrap_or(0);
    pane.progress(said.clone(), 0, announced);
    let read = async {
        while let Some(chunk) = stream.read_chunk_until_eof().await.map_err(message)? {
            tx.write_all(&chunk).await.map_err(message)?;
        }
        stream.finish_transfer().await.map_err(message)?;
        tx.shutdown().await.map_err(message)
    };
    let mut last = Instant::now();
    let consume = unpack(&mut rx, want, stage, target, |count| {
        if last.elapsed() >= Duration::from_millis(100) {
            source.check()?;
            pane.check()?;
            pane.progress(said.clone(), count, announced);
            last = Instant::now();
        }
        Ok(())
    });
    tokio::try_join!(read, consume)?;
    source.check()?;
    pane.check()
}

async fn unpack(
    input: &mut (impl AsyncRead + Unpin),
    want: Expected<'_>,
    stage: Option<&Path>,
    mut relay: Option<&mut Stream>,
    mut check: impl FnMut(u64) -> Result<(), String>,
) -> Result<(), String> {
    let mut seen = HashMap::new();
    let mut folders = Vec::new();
    let mut count = Count::default();
    let mut names = 0usize;
    let mut buf = vec![0u8; 65536];
    let mut raw = [0u8; BLOCK];
    loop {
        input.read_exact(&mut raw).await.map_err(message)?;
        if raw == [0; BLOCK] {
            input.read_exact(&mut raw).await.map_err(message)?;
            if raw != [0; BLOCK] {
                return Err(INVALID.into());
            }
            break;
        }
        let mut extra = (None, None);
        if raw[156] == b'x' {
            let ext = checked_header(&raw)?;
            let len = usize::try_from(ext.size().map_err(message)?).map_err(message)?;
            if len == 0 || len > buf.len() {
                return Err(INVALID.into());
            }
            let padded = len + padding(len as u64);
            input.read_exact(&mut buf[..padded]).await.map_err(message)?;
            if buf[len..padded].iter().any(|&b| b != 0) {
                return Err(INVALID.into());
            }
            extra = extended_path(&buf[..len])?;
            input.read_exact(&mut raw).await.map_err(message)?;
        }
        let (name, directory, bytes) = decode(&raw, extra.0.as_deref())?;
        let modified = times::read(&raw, extra.1)?;
        names = names.saturating_add(name.len());
        count.include(bytes)?;
        let valid_parent = match name.rsplit_once('/') {
            Some((parent, _)) => seen.get(parent) == Some(&true),
            None => name == want.name && directory == want.directory,
        };
        if !valid_parent || names > MAX_NAMES || seen.insert(name.clone(), directory).is_some() || want.entries.is_some_and(|n| count.entries > n) || want.size.is_some_and(|n| count.size > n) {
            return Err(INVALID.into());
        }
        let mut file = None;
        if let Some(stage) = stage {
            let path = stage.join(&name);
            if directory {
                let mut dir = tokio::fs::DirBuilder::new();
                dir.mode(0o700).create(&path).await.map_err(message)?;
                if let Some(time) = modified {
                    folders.push(times::Folder::created(path, time).await?);
                }
            } else {
                file = Some(tokio::fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(path).await.map_err(message)?);
            }
        }
        if let Some(t) = &mut relay {
            let h = wire_header(&name, directory, bytes, modified.unwrap_or_else(SystemTime::now))?;
            t.write_all(&h).await.map_err(message)?;
        }
        let mut remaining = bytes;
        while remaining > 0 {
            let n = remaining.min(buf.len() as u64) as usize;
            input.read_exact(&mut buf[..n]).await.map_err(message)?;
            if let Some(file) = &mut file {
                file.write_all(&buf[..n]).await.map_err(message)?;
            }
            if let Some(t) = &mut relay {
                t.write_all(&buf[..n]).await.map_err(message)?;
            }
            remaining -= n as u64;
            check(count.size - remaining)?;
        }
        if let Some(mut file) = file {
            file.flush().await.map_err(message)?;
            if let Some(time) = modified {
                let file = file.into_std().await;
                tokio::task::spawn_blocking(move || file.set_modified(time)).await.map_err(message)?.map_err(message)?;
            }
        }
        let pad = &mut buf[..padding(bytes)];
        input.read_exact(pad).await.map_err(message)?;
        if pad.iter().any(|&b| b != 0) {
            return Err(INVALID.into());
        }
        if let Some(t) = &mut relay {
            t.write_all(pad).await.map_err(message)?;
        }
        check(count.size)?;
    }
    let mut trailing = 0;
    loop {
        let n = input.read(&mut buf).await.map_err(message)?;
        if n == 0 {
            break;
        }
        trailing += n;
        if trailing > 1 << 20 || buf[..n].iter().any(|&b| b != 0) {
            return Err(INVALID.into());
        }
    }
    if seen.is_empty() || !trailing.is_multiple_of(BLOCK) || want.entries.is_some_and(|n| count.entries != n) || want.size.is_some_and(|n| count.size != n) {
        return Err(INVALID.into());
    }
    if let Some(t) = &mut relay {
        t.write_all(&END).await.map_err(message)?;
    }
    if !folders.is_empty() {
        tokio::task::spawn_blocking(move || times::finish(folders)).await.map_err(message)??;
    }
    Ok(())
}

fn checked_header(raw: &[u8; BLOCK]) -> Result<&tar::Header, String> {
    let h = tar::Header::from_byte_slice(raw);
    let sum = raw[..148].iter().chain(&raw[156..]).map(|&b| b as u32).sum::<u32>() + 8 * u32::from(b' ');
    if h.cksum().map_err(message)? != sum {
        return Err(INVALID.into());
    }
    Ok(h)
}

fn decode(raw: &[u8; BLOCK], path: Option<&str>) -> Result<(String, bool, u64), String> {
    let h = checked_header(raw)?;
    let bytes = h.size().map_err(message)?;
    let ty = h.entry_type();
    if !(ty.is_file() || ty.is_dir() && bytes == 0) {
        return Err(INVALID.into());
    }
    let original = h.path_bytes();
    let raw_name = match path {
        Some(path) => path,
        None => std::str::from_utf8(&original).map_err(message)?,
    };
    let name = if ty.is_dir() { raw_name.strip_suffix('/').unwrap_or(raw_name) } else { raw_name };
    if !safe_name(name) {
        return Err(INVALID.into());
    }
    Ok((name.to_owned(), ty.is_dir(), bytes))
}

#[cfg(test)]
mod tests;
