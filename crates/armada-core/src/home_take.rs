//! A person's download from the host's home ([`olo_armada_proto::files::FileAsk::HomeTake`]):
//! the items asked, listed as a manifest and then their files' bytes, as
//! [`olo_armada_proto::files::home_take`] says.
//!
//! Each item is found from home's descriptor ([`Home::find`]), its entry itself: a link is
//! listed as a link, with its words, and nothing is read through it. A folder is read a
//! level at a time from descriptors opened without following a link; a file is found
//! again when its bytes are sent, its item from home's descriptor and the folders in it
//! from there, and sent only while it is the file listed. Only the folders down to the
//! file being sent are held, however many items were asked. Nothing outside home is read:
//! a folder swapped for a link meanwhile fails to open, and the file in it is said
//! changed.
//!
//! **A Cut lets go only of what it sent.** Each folder and link is noted as it was listed,
//! and each file as it was when its bytes had gone ([`Was`]). When the app asks for an
//! original to go, the item is found again and compared with that, everything in it too,
//! and moved to the Trash right after. One that changed, or that something came into, or
//! that wasn't sent whole, stays.

use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet};
use std::ffi::{CStr, CString, OsString};
use std::io::{self, BufRead, BufReader, Read as _, Write as _};
use std::os::fd::{AsRawFd as _, OwnedFd};
use std::os::unix::ffi::OsStrExt as _;
use std::os::unix::net::UnixStream;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::time::Instant;

use olo_armada_proto::files::FileAnswer;
use olo_armada_proto::files::home_take::{self as wire, Ask, Entry, Kind, Manifest, Reply, Skip};
use olo_armada_proto::folders::{Ident, Source};
use olo_files::kept::{Tree, Was, same_but_name, stamp, was};
use sha2::Digest as _;

use super::changes::{Refused, STILL_AT_IT, no_trash, to_trash};
use super::trash::{self, Trash, Unwritten};
use super::{ArmadaEngine, DiskCall, Found, Home, before, ident_of, open_at, read_link_at, read_names, stat_at, stat_of, upload};

/// Why a download ended: a code and the person's words.
struct Refusal {
    code: &'static str,
    words: String,
}

impl Refusal {
    fn new(code: &'static str, words: impl Into<String>) -> Self {
        Self { code, words: words.into() }
    }
}

impl From<io::Error> for Refusal {
    fn from(e: io::Error) -> Self {
        Self::new("take_failed", format!(/* words */ "The host couldn’t finish the download. {e}."))
    }
}

/// The app's side of the stream isn't what comes there.
fn misread() -> Refusal {
    Refusal::new("take_frame", /* words */ "The host couldn’t read what was asked of it. Start the download again.")
}

/// The item asked, by its name, isn't the one the person saw.
fn changed(name: &[u8]) -> Refusal {
    let why = Refused::changed(&String::from_utf8_lossy(name));
    Refusal::new(why.code, why.words)
}

/// An item asked, by its number: its path from home, which item the person saw there, and
/// everything in it by its path within it (its own name first), an item as it was when it
/// was listed and a file when its bytes had gone. None once something in it was passed over
/// or changed: it wasn't sent whole, so it is never let go of.
struct Root {
    path: String,
    ident: Option<Ident>,
    held: Option<Tree>,
}

/// A file listed, to be opened again when its bytes are sent.
struct Listed {
    entry: usize,
    root: usize,
    /// Its path within its root (the root's own name first).
    path: Vec<u8>,
    ident: Ident,
}

fn frame(reader: &mut impl BufRead) -> Result<Ask, Refusal> {
    next(reader)?.ok_or_else(|| io::Error::from(io::ErrorKind::UnexpectedEof).into())
}

/// The app's next ask: none where it has gone.
fn next(reader: &mut impl BufRead) -> Result<Option<Ask>, Refusal> {
    let mut line = Vec::new();
    reader.take(wire::MAX_FRAME as u64 + 1).read_until(b'\n', &mut line)?;
    if line.len() > wire::MAX_FRAME {
        return Err(misread());
    }
    if !line.ends_with(b"\n") {
        return Ok(None);
    }
    serde_json::from_slice(&line).map(Some).map_err(|_| misread())
}

fn say(out: &mut UnixStream, reply: &Reply) -> io::Result<()> {
    let mut line = serde_json::to_vec(reply)?;
    line.push(b'\n');
    out.write_all(&line)
}

/// Serves a download after [`olo_armada_proto::files::FileAsk::HomeTake`] (a person's,
/// checked by the caller).
pub(crate) fn serve(engine: &ArmadaEngine, reader: &mut BufReader<UnixStream>, out: &mut UnixStream) -> Option<FileAnswer> {
    let home = match Home::open(&engine.home_dir) {
        Ok(home) => home,
        Err(e) => return Some(FileAnswer::refused("no_home", super::no_home(&e))),
    };
    if serde_json::to_writer(&mut *out, &FileAnswer::go_on()).is_err() || out.write_all(b"\n").is_err() {
        return None;
    }
    if let Err(why) = take(&home, reader, out) {
        let _ = say(out, &Reply::Refused { code: why.code.into(), error: why.words });
    }
    None
}

fn take(home: &Home, reader: &mut BufReader<UnixStream>, out: &mut UnixStream) -> Result<(), Refusal> {
    let mut roots: Vec<Root> = Vec::new();
    let cut = loop {
        match frame(reader)? {
            Ask::Item { path, ident } => {
                if roots.len() >= wire::MAX_ITEMS {
                    return Err(Refusal::new("too_many", format!(/* words */ "That’s more than {} items at once. Choose fewer.", "10,000")));
                }
                roots.push(Root { path, ident, held: None });
            }
            Ask::EndItems { cut } => break cut,
            _ => return Err(misread()),
        }
    };
    let mut manifest = Manifest::default();
    let mut files = Vec::new();
    let mut entries = 0usize;
    for (at, root) in roots.iter_mut().enumerate() {
        let path = &root.path;
        let found = home.find(path, false).map_err(|why| Refusal::new(why.code(), why.said(path)))?;
        let Some((parent, name)) = found.parent.clone() else {
            return Err(Refusal::new("not_allowed", /* words */ "Your whole home can’t be downloaded at once. Choose the items in it."));
        };
        if upload::staging_name(name.as_bytes()) {
            return Err(Refusal::new("not_found", super::Unfound::Missing.said(path)));
        }
        let c = CString::new(name.as_bytes()).map_err(|_| Refusal::new("not_found", super::Unfound::Missing.said(path)))?;
        // (A Cut names the item the person saw. With none named it could take any other.)
        if root.ident.map_or(cut, |seen| seen != ident_of(&found.st)) {
            return Err(changed(name.as_bytes()));
        }
        root.held = cut.then(Tree::default);
        let mut lister = Lister { manifest: &mut manifest, files: &mut files, entries: &mut entries, out: &mut *out, root: at, seen: root.ident, held: &mut root.held };
        before(DiskCall::Read, &parent, &c)?;
        lister.list(&parent, &c, name.as_bytes().to_vec(), 0)?;
    }
    say(out, &Reply::EndManifest)?;
    // (The person may take a while to choose what to do with names taken on the desktop;
    // a stream that ends still wakes this read.)
    out.set_read_timeout(None)?;
    let mut skip: HashSet<usize> = HashSet::new();
    loop {
        match frame(reader)? {
            Ask::Skip { roots } if roots.len() <= wire::SKIPPED_AT_ONCE => skip.extend(roots),
            Ask::Start => break,
            Ask::Stop => return Ok(()),
            _ => return Err(misread()),
        }
    }
    out.set_read_timeout(Some(super::super::files::STALL))?;
    let mut buf = vec![0u8; 256 * 1024];
    let mut held: Vec<(Vec<u8>, OwnedFd)> = Vec::new();
    let mut held_root = usize::MAX;
    let mut parent: Option<Arc<OwnedFd>> = None;
    for file in files.iter().filter(|f| !skip.contains(&f.root)) {
        if held_root != file.root {
            held.clear();
            held_root = file.root;
            parent = home.find(&roots[file.root].path, false).ok().and_then(|found| found.parent).map(|(dir, _)| dir);
        }
        let sent = send(parent.as_deref(), file, &mut held, &mut buf, out)?;
        let root = &mut roots[file.root].held;
        match (sent, root.as_mut()) {
            (Some(sent), Some(held)) => held.insert(file.path.clone(), sent),
            _ => *root = None,
        }
    }
    drop(held);
    say(out, &Reply::Done)?;
    if !cut {
        return Ok(());
    }
    // (The app puts the copies in place and has its disk keep them before it asks for the
    // first to go, however long that takes; its end of the stream closing ends this.)
    out.set_read_timeout(None)?;
    // Moving one hard link changes the inode's change time for all
    // its names. A later batch can contain another name of that file.
    let mut renamed = HashMap::new();
    while let Some(ask) = next(reader)? {
        match ask {
            Ask::LetGo { roots: asked } if asked.len() <= wire::LET_GO_AT_ONCE => let_go(home, &roots, &asked, &skip, &mut renamed, out)?,
            Ask::Stop => break,
            _ => return Err(misread()),
        }
    }
    Ok(())
}

/// [`Ask::LetGo`]: the originals of roots `asked` moved to the host's Trash, each said as it
/// goes or stays. Their records are written to the disk together first, so each is compared
/// with what was sent right before it moves, and once more in the Trash, which gives back
/// one somebody changed in between.
fn let_go(home: &Home, roots: &[Root], asked: &[usize], skipped: &HashSet<usize>, renamed: &mut HashMap<Was, Was>, out: &mut UnixStream) -> Result<(), Refusal> {
    let stop = AtomicBool::new(false);
    let said_at = Cell::new(Instant::now());
    let saying = RefCell::new(out);
    // (Said now and then that it is still at it: a large folder takes a while. An app that has gone
    // is found so when an item's answer is said.)
    let goes_on = || {
        if said_at.get().elapsed() >= STILL_AT_IT {
            said_at.set(Instant::now());
            let _ = say(&mut saying.borrow_mut(), &Reply::StillAtIt);
        }
        true
    };
    let trash = Trash::open(home, true).and_then(|trash| trash.ok_or_else(no_trash)?.kept(&goes_on));
    let find = |at: usize, renamed: &HashMap<Was, Was>| {
        let root = roots.get(at).filter(|_| !skipped.contains(&at));
        let leaf = root.map_or("", |root| root.path.rsplit('/').next().unwrap_or(&root.path));
        let Some((root, held, sent)) = root.and_then(|root| root.held.as_ref().and_then(|held| Some((root, held, held.root()?)))) else {
            return Err(Refused::changed(leaf));
        };
        let found = to_trash(home, &Source { path: root.path.clone(), ident: Some(Ident { dev: sent.0.0, ino: sent.0.1 }) })?;
        if was(&found.st) != *renamed.get(sent).unwrap_or(sent) {
            return Err(Refused::changed(leaf));
        }
        Ok((found, held, leaf, *sent))
    };
    let mut records = Vec::with_capacity(asked.len());
    for &at in asked {
        records.push(trash.as_ref().map_err(Clone::clone).and_then(|trash| {
            let (found, ..) = find(at, renamed)?;
            trash.record(home, &found.parts, &found.st, 1, &stop)
        }));
    }
    let written = trash::write_through(&records.iter().filter_map(|record| record.as_ref().ok()).collect::<Vec<_>>());
    for (&at, record) in asked.iter().zip(records) {
        let went = written.clone().and(record).and_then(|record| {
            let trash = trash.as_ref().map_err(Clone::clone)?;
            let (Found { parts, parent, st, .. }, held, leaf, sent) = find(at, renamed)?;
            let Some((parent, name)) = parent else { return Err(Refused::changed(leaf)) };
            let linked = st.st_nlink > 1 && st.st_mode & libc::S_IFMT == libc::S_IFREG;
            let mut after = None;
            // (A rename changes a file's change time, as an edit in between would: that is
            // known by the file being held, or read, from here on.)
            let mut unwritten = None;
            let mut still = |dir: &OwnedFd, name: &CStr, moved: bool| {
                if !moved {
                    let Ok(file) = Unwritten::of(dir, name, &goes_on) else { return false };
                    unwritten = file;
                }
                let same = if linked {
                    let Ok(now) = stat_at(dir.as_raw_fd(), name) else { return false };
                    if moved {
                        // Record the new time before the final check of
                        // the lease or contents. A later edit still stops Cut.
                        after = Some(was(&now));
                        same_but_name(&now, &sent)
                    } else {
                        was(&now) == was(&st)
                    }
                } else {
                    held.still(dir, name, moved, &mut || goes_on())
                };
                same && unwritten.as_ref().is_none_or(|file| file.still(&goes_on).unwrap_or(false))
            };
            let receipt = trash.take_in(home, &parent, &name, &parts, record, &mut still, &mut |_| Ok(()), &stop)?;
            if let Some(now) = after {
                renamed.insert(sent, now);
            }
            Ok(receipt)
        });
        said_at.set(Instant::now());
        match went {
            Ok(receipt) => say(&mut saying.borrow_mut(), &Reply::Went { root: at, receipt })?,
            Err(why) => say(&mut saying.borrow_mut(), &Reply::Stayed { root: at, code: why.code.into(), error: why.words })?,
        }
    }
    Ok(())
}

/// What walks an item into the manifest, saying each entry as it goes.
struct Lister<'a> {
    manifest: &'a mut Manifest,
    files: &'a mut Vec<Listed>,
    entries: &'a mut usize,
    out: &'a mut UnixStream,
    root: usize,
    /// Which item the person saw, where the app said.
    seen: Option<Ident>,
    /// What a Cut keeps note of ([`Root::held`]).
    held: &'a mut Option<Tree>,
}

impl Lister<'_> {
    fn entry(&mut self, path: Vec<u8>, kind: Kind, st: &libc::stat) -> Result<usize, Refusal> {
        if let Some(held) = self.held {
            held.insert(path.clone(), was(st));
        }
        let ident = (!path.contains(&b'/')).then(|| ident_of(st));
        let entry = Entry { root: self.root, path, kind, ident };
        self.manifest.add(&entry).map_err(|why| Refusal::new("take_limit", why))?;
        say(self.out, &Reply::Entry(entry))?;
        *self.entries += 1;
        Ok(*self.entries - 1)
    }

    fn skipped(&mut self, path: Vec<u8>, why: Skip) -> Result<(), Refusal> {
        *self.held = None;
        self.manifest.skip(self.root, &path).map_err(|why| Refusal::new("take_limit", why))?;
        say(self.out, &Reply::Skipped { root: self.root, path, why })?;
        Ok(())
    }

    /// Item `name` of folder `dir` (held), listed as `path`: a folder with everything in
    /// it, a file, a link as a link; anything else passed over.
    fn list(&mut self, dir: &OwnedFd, name: &CString, path: Vec<u8>, depth: usize) -> Result<(), Refusal> {
        let st = match stat_at(dir.as_raw_fd(), name) {
            Ok(st) => st,
            Err(_) => return self.skipped(path, Skip::Unreadable),
        };
        // (What is listed here is what is sent, and what a Cut lets go of: another put there
        // since the item was found is neither.)
        if depth == 0 && self.seen.is_some_and(|seen| seen != ident_of(&st)) {
            return Err(changed(&path));
        }
        match st.st_mode & libc::S_IFMT {
            libc::S_IFREG => {
                // (One the person can't read is said so now, not as changed when its
                // bytes are sent.)
                if open_at(dir.as_raw_fd(), name, libc::O_RDONLY | libc::O_NONBLOCK | libc::O_NOCTTY).is_err() {
                    return self.skipped(path, Skip::Unreadable);
                }
                let entry = self.entry(path.clone(), Kind::File { size: st.st_size as u64, executable: st.st_mode & 0o111 }, &st)?;
                self.files.push(Listed { entry, root: self.root, path, ident: ident_of(&st) });
            }
            libc::S_IFLNK => match read_link_at(dir.as_raw_fd(), name) {
                Ok(target) => {
                    self.entry(path, Kind::Link { target }, &st)?;
                }
                Err(_) => self.skipped(path, Skip::Unreadable)?,
            },
            libc::S_IFDIR => {
                // (Opened first, so a folder that can't be read is passed over whole.)
                let sub = match open_at(dir.as_raw_fd(), name, libc::O_PATH | libc::O_DIRECTORY) {
                    Ok(sub) if stat_of(sub.as_raw_fd()).is_ok_and(|now| ident_of(&now) == ident_of(&st)) => sub,
                    _ => return self.skipped(path, Skip::Unreadable),
                };
                let names = match read_names(&sub) {
                    Ok(names) => names,
                    Err(_) => return self.skipped(path, Skip::Unreadable),
                };
                // (As it was before its names were read: one added since shows.)
                self.entry(path.clone(), Kind::Folder, &st)?;
                if depth + 1 >= wire::MAX_DEPTH && !names.is_empty() {
                    return Err(Refusal::new("take_limit", /* words */ "This download has more than 128 folder levels. Download a folder farther down."));
                }
                let mut names: Vec<OsString> = names.into_iter().filter(|n| !upload::staging_name(n.as_bytes())).collect();
                names.sort();
                for child in names {
                    let Ok(c) = CString::new(child.as_bytes()) else { continue };
                    let mut below = path.clone();
                    below.push(b'/');
                    below.extend_from_slice(child.as_bytes());
                    self.list(&sub, &c, below, depth + 1)?;
                }
            }
            _ => self.skipped(path, Skip::NotAFile)?,
        }
        Ok(())
    }
}

/// File `file`'s bytes sent: [`Reply::File`], its bytes, then their digest, or
/// [`Reply::Changed`] where it isn't the file listed or changed while it was read. `held`
/// keeps the folders opened on the way, for the files after it. What the file was as its
/// bytes went, or none where they aren't all of it.
fn send(parent: Option<&OwnedFd>, file: &Listed, held: &mut Vec<(Vec<u8>, OwnedFd)>, buf: &mut [u8], out: &mut UnixStream) -> Result<Option<Was>, Refusal> {
    let Some(opened) = parent.and_then(|parent| open_listed(parent, file, held)) else {
        say(out, &Reply::Changed { entry: file.entry })?;
        return Ok(None);
    };
    let mut src = std::fs::File::from(opened);
    let before = stat_of(src.as_raw_fd())?;
    let size = before.st_size as u64;
    say(out, &Reply::File { entry: file.entry, size })?;
    let mut digest = sha2::Sha256::new();
    let mut left = size;
    let mut short = false;
    while left > 0 {
        let want = buf.len().min(left as usize);
        let n = if short {
            0
        } else {
            match src.read(&mut buf[..want]) {
                Ok(n) => n,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(_) => 0,
            }
        };
        if n == 0 {
            // (Shorter than it was: the rest sent as nothing, so the stream keeps its
            // place, and the file said changed.)
            short = true;
            buf[..want].fill(0);
            out.write_all(&buf[..want])?;
            left -= want as u64;
            continue;
        }
        digest.update(&buf[..n]);
        out.write_all(&buf[..n])?;
        left -= n as u64;
    }
    let same = !short && stat_of(src.as_raw_fd()).is_ok_and(|after| stamp(&after) == stamp(&before));
    if same {
        let hex = digest.finalize().iter().map(|b| format!("{b:02x}")).collect::<String>();
        say(out, &Reply::Digest { sha256: hex })?;
    } else {
        say(out, &Reply::Changed { entry: file.entry })?;
    }
    Ok(same.then(|| was(&before)))
}

/// The file listed opened again from `parent`, the folder its root is in, a folder at a
/// time, never through a link: none where anything on the way, or the file, isn't what it
/// was.
fn open_listed(parent: &OwnedFd, file: &Listed, held: &mut Vec<(Vec<u8>, OwnedFd)>) -> Option<OwnedFd> {
    let (dir_path, name) = match file.path.iter().rposition(|&b| b == b'/') {
        Some(split) => (&file.path[..split], &file.path[split + 1..]),
        None => (&file.path[..0], &file.path[..]),
    };
    // (The folders held kept where they lead to this one.)
    while let Some((path, _)) = held.last() {
        if dir_path == path.as_slice() || (dir_path.starts_with(path) && dir_path.get(path.len()) == Some(&b'/')) {
            break;
        }
        held.pop();
    }
    let mut at = held.last().map_or(0, |(path, _)| path.len());
    while at < dir_path.len() {
        let start = if at == 0 { 0 } else { at + 1 };
        let end = dir_path[start..].iter().position(|&b| b == b'/').map_or(dir_path.len(), |i| start + i);
        let part = CString::new(&dir_path[start..end]).ok()?;
        let from = held.last().map_or(parent.as_raw_fd(), |(_, fd)| fd.as_raw_fd());
        let fd = open_at(from, &part, libc::O_PATH | libc::O_DIRECTORY).ok()?;
        held.push((dir_path[..end].to_vec(), fd));
        at = end;
    }
    let from = held.last().map_or(parent.as_raw_fd(), |(_, fd)| fd.as_raw_fd());
    let name = CString::new(name).ok()?;
    let fd = open_at(from, &name, libc::O_RDONLY | libc::O_NONBLOCK | libc::O_NOCTTY).ok()?;
    let st = stat_of(fd.as_raw_fd()).ok()?;
    (st.st_mode & libc::S_IFMT == libc::S_IFREG && ident_of(&st) == file.ident).then_some(fd)
}
