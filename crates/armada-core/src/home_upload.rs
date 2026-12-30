//! Receive a person's File Manager upload on FILES. The manifest and conflict
//! choice come before staging. TAKEN is the batch's permission to publish.
//!
//! **Replace loses nothing.** Before a file is replaced, its place in the host's Trash is
//! kept and the batch's record says what is about to happen ([`Exchange`]), both on the
//! disk. The two files then change names in one step, and the old one is moved from the
//! upload's name to the Trash. Where any of it fails the names change back and the upload
//! is refused. If the daemon ends partway, [`recover`] gives a file still under the
//! upload's name its own name again.
//!
//! **Committed means kept.** The host says so once its disk has every file: the app then
//! puts a Cut's originals in the Trash. The files are on the disk before any has its name,
//! and once more after for the names. Where that second write fails, what was put in place
//! is taken away again, but not an item somebody has changed by then, or added to: that
//! stays, and is said.
//!
//! **What people can see goes one item at a time.** Whatever has had a name people see is
//! removed only by [`remove_known`]: each thing in it is taken out of its folder into one of
//! the daemon's own, looked at there, and only then unlinked. A daemon's end in between
//! gives it back ([`bring_out`]).

use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet};
use std::ffi::{CStr, CString, OsStr};
use std::fs::{self, File, OpenOptions};
use std::io::{self, BufRead, BufReader, Read, Write};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{DirBuilderExt, FileExt as _, OpenOptionsExt};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc;

use olo_armada_proto::files::{self, FileAnswer, home_upload as wire};
use olo_armada_proto::folders::{Ident, TrashReceipt};
use olo_armada_proto::new_id;
use olo_files::file::{OwnFolder, TO_MOVE};
use olo_files::kept::{self, Locked, Quiet, Tree, Was, Written, same_but_name, stamp, was};
use serde::{Deserialize, Serialize};
use sha2::Digest as _;

use super::trash::{self, Trash};
use super::{
    ArmadaEngine, DiskCall, Found, Home, before, disk_of, disk_written, hold, ident_of, mode_written, open_at, own_folder, read_names, read_names_while, shut, stat_at, stat_of, written_through,
};

const STAGE_PREFIX: &str = ".olo-upload-";
const RECOVERY_DIR: &str = "home-uploads";
/// What a record's name ends in. A daemon of an earlier release reads those that end in
/// [`OLD_RECORD`] alone, and has none of these: it would remove what a line of its own kind
/// names, though one after it says that a person's items are in there, and with the folder a
/// record is of not there to look in, the record itself.
const RECORD: &str = "v2";
const OLD_RECORD: &str = "json";
/// The most bytes in a line of a record. (A batch's has a line for each item, however many.)
const MAX_LINE: u64 = 1024 * 1024;

pub(super) fn staging_name(name: &[u8]) -> bool {
    name.strip_prefix(STAGE_PREFIX.as_bytes()).is_some_and(|id| id.len() == 36 && uuid_bytes(id))
}

fn uuid_bytes(id: &[u8]) -> bool {
    id.iter().enumerate().all(|(index, byte)| match index {
        8 | 13 | 18 | 23 => *byte == b'-',
        _ => byte.is_ascii_hexdigit(),
    })
}

#[derive(Debug)]
pub(super) struct Refusal {
    pub(super) code: &'static str,
    pub(super) error: String,
}

impl Refusal {
    fn new(code: &'static str, error: impl Into<String>) -> Self {
        Self { code, error: error.into() }
    }
}

impl From<io::Error> for Refusal {
    fn from(error: io::Error) -> Self {
        Self::new("upload_failed", format!("The host couldn’t finish the upload. {}", super::ended(&error.to_string())))
    }
}

fn frame<T: serde::de::DeserializeOwned>(reader: &mut impl BufRead) -> Result<T, Refusal> {
    let mut line = Vec::new();
    reader.take(wire::MAX_FRAME as u64 + 1).read_until(b'\n', &mut line)?;
    if line.len() > wire::MAX_FRAME {
        return Err(Refusal::new("upload_frame", "An upload record is too long. Shorten its folder or file names."));
    }
    if !line.ends_with(b"\n") {
        return Err(io::Error::from(io::ErrorKind::UnexpectedEof).into());
    }
    serde_json::from_slice(&line).map_err(|_| Refusal::new("upload_frame", "The host couldn’t read an upload record. Start the upload again."))
}

fn say(out: &mut UnixStream, reply: &wire::Reply) -> io::Result<()> {
    write_record(out, reply)
}

pub(crate) fn serve(engine: &ArmadaEngine, dir: &str, reader: &mut BufReader<UnixStream>, out: &mut UnixStream) -> Option<FileAnswer> {
    let home = match Home::open(&engine.home_dir) {
        Ok(home) => home,
        Err(e) => return Some(FileAnswer::refused("no_home", super::no_home(&e))),
    };
    let dest = match home.find(dir, true) {
        Ok(dest) if dest.is_folder() => match super::changes::not_in_trash(&home, &dest) {
            Ok(()) => dest,
            Err(why) => return Some(FileAnswer::refused(why.code, why.words)),
        },
        Ok(_) => return Some(FileAnswer::refused("not_a_folder", "Choose a folder to upload into.")),
        Err(why) => return Some(FileAnswer::refused(why.code(), why.said(dir))),
    };
    if serde_json::to_writer(&mut *out, &FileAnswer::go_on()).is_err() || out.write_all(b"\n").is_err() {
        return None;
    }
    recover(engine);
    if let Err(why) = upload(engine, &home, dir, &dest, reader, out) {
        let _ = say(out, &wire::Reply::Refused { code: why.code.into(), error: why.error });
    }
    None
}

fn manifest(reader: &mut impl BufRead) -> Result<(Vec<wire::Entry>, Vec<usize>), Refusal> {
    let mut entries = Vec::new();
    let mut roots = Vec::new();
    let mut within_root = HashMap::new();
    let mut bounds = wire::Bounds::default();
    loop {
        match frame(reader)? {
            wire::Ask::Entry(entry) => {
                bounds.add(&entry).map_err(|why| Refusal::new("upload_limit", why))?;
                if let Some(split) = entry.path.iter().rposition(|&b| b == b'/') {
                    if roots.len().checked_sub(1) != Some(entry.root) || within_root.get(&entry.path[..split]) != Some(&true) {
                        return Err(Refusal::new("upload_manifest", "An upload entry has no parent folder. Choose the files again."));
                    }
                } else {
                    if entry.root != roots.len() {
                        return Err(Refusal::new("upload_manifest", "The upload lists its roots out of order. Choose the files again."));
                    }
                    roots.push(entries.len());
                    within_root.clear();
                }
                if entry.path.split(|&b| b == b'/').any(staging_name) || within_root.insert(entry.path.clone(), entry.kind == wire::Kind::Folder).is_some() {
                    return Err(Refusal::new("upload_manifest", "The upload contains a repeated or reserved name. Rename the item and try again."));
                }
                entries.push(entry);
            }
            wire::Ask::EndManifest => return Ok((entries, roots)),
            _ => return Err(Refusal::new("upload_manifest", "The host expected the list of files to upload. Start the upload again.")),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
struct Identity {
    dev: u64,
    ino: u64,
    kind: u32,
}

impl Identity {
    fn of(st: libc::stat) -> Self {
        Self { dev: st.st_dev, ino: st.st_ino, kind: st.st_mode & libc::S_IFMT }
    }

    /// This identity, of an item on `record`'s disk, as it is where `dest` is that folder
    /// now: a disk can have another number once it is mounted again.
    fn on(mut self, record: &Recorded, dest: &Found) -> Self {
        if self.dev == record.identity.dev {
            self.dev = dest.st.st_dev;
        }
        self
    }
}

/// Keep the identity and modification stamp that the person was asked about.
struct Existing(libc::stat);

impl Existing {
    fn unchanged(&self, st: libc::stat) -> bool {
        Identity::of(self.0) == Identity::of(st) && (self.0.st_ctime, self.0.st_ctime_nsec) == (st.st_ctime, st.st_ctime_nsec)
    }
}

struct Conflict {
    replace: Option<Existing>,
}

#[derive(Clone, Serialize, Deserialize)]
struct StageName {
    name: String,
    identity: Identity,
}

struct Root {
    final_name: CString,
    replace: Option<Existing>,
    stage: StageName,
    /// What was staged, noted before anyone could see it ([`Batch::publish`]).
    made: Tree,
    /// Each file as it was once written, and its SHA-256, by its path in the root (none: the
    /// root itself).
    files: HashMap<Vec<u8>, (Was, String)>,
    published: bool,
}

impl Root {
    /// Where the file it replaces in folder `dest` was, from home.
    fn origin(&self, dest: &Found) -> Vec<std::ffi::OsString> {
        let mut origin = dest.parts.clone();
        origin.push(OsStr::from_bytes(self.final_name.to_bytes()).to_owned());
        origin
    }

    /// The line of the batch's record that says it is about to be replaced, with that place kept
    /// for what it replaces: none where it replaces nothing.
    fn exchange(&self, place: &trash::Place) -> Option<Line> {
        let (old, (_, made), (_, sha256)) = (self.replace.as_ref()?, self.made.root()?, self.files.get(&b""[..])?);
        let exchange = Exchange {
            stage: self.stage.clone(),
            made: [made[0], made[1], made[2]],
            sha256: sha256.clone(),
            name: self.final_name.to_bytes().to_vec(),
            old: Identity::of(old.0),
            slot: place.slot.as_bytes().to_vec(),
            record: place.record,
        };
        Some(Line::Exchange { exchange })
    }

    /// New file `file` of the upload, at `path` in this root, its `size` bytes read into it,
    /// then given its name by `named`. Nobody else writes to it meanwhile.
    fn fill(&mut self, path: &[u8], file: File, size: u64, reader: &mut BufReader<UnixStream>, named: impl FnOnce() -> io::Result<()>) -> Result<File, Refusal> {
        let changed = || Refusal::from(io::Error::other("The upload’s temporary file changed."));
        let held = kept::hold_new(&file).map_err(|_| changed())?;
        let sha256 = receive(reader, &file, size)?;
        named()?;
        let written = was(&stat_of(file.as_raw_fd())?);
        if !kept::written_alone(&file, held) {
            return Err(changed());
        }
        self.files.insert(path.to_vec(), (written, sha256));
        Ok(file)
    }
}

fn lookup(dir: &OwnedFd, name: &CStr) -> io::Result<Option<libc::stat>> {
    before(DiskCall::Look, dir, name)?;
    match stat_at(dir.as_raw_fd(), name) {
        Ok(st) => Ok(Some(st)),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

fn name_c(name: &[u8]) -> io::Result<CString> {
    CString::new(name).map_err(|_| io::ErrorKind::InvalidInput.into())
}

fn same_at(dir: &OwnedFd, name: &CStr, identity: Identity) -> io::Result<bool> {
    Ok(lookup(dir, name)?.is_some_and(|st| Identity::of(st) == identity))
}

fn rename(dir: i32, from: &CStr, to: &CStr, flags: u32) -> io::Result<()> {
    // SAFETY: the descriptor and the two single component names are held.
    if unsafe { libc::renameat2(dir, from.as_ptr(), dir, to.as_ptr(), flags) } == 0 { Ok(()) } else { Err(io::Error::last_os_error()) }
}

fn mkdir(dir: i32, name: &CStr, mode: libc::mode_t) -> io::Result<()> {
    // SAFETY: the descriptor and the name are held.
    if unsafe { libc::mkdirat(dir, name.as_ptr(), mode) } == 0 { Ok(()) } else { Err(io::Error::last_os_error()) }
}

/// Item `name` of folder `dir` (held) unlinked: a folder only empty.
fn unlink(dir: &OwnedFd, name: &CStr, folder: bool) -> io::Result<()> {
    // SAFETY: a held folder and one name.
    if unsafe { libc::unlinkat(dir.as_raw_fd(), name.as_ptr(), if folder { libc::AT_REMOVEDIR } else { 0 }) } == 0 { Ok(()) } else { Err(io::Error::last_os_error()) }
}

fn make_file(dir: i32, name: &CStr, executable: u32) -> io::Result<File> {
    // SAFETY: the descriptor is held. Exclusivity applies to the final component.
    let fd = unsafe { libc::openat(dir, name.as_ptr(), libc::O_WRONLY | libc::O_CLOEXEC | libc::O_EXCL | libc::O_CREAT | libc::O_NOFOLLOW, 0o666 | executable) };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: fd has just been opened and belongs to this file.
    Ok(unsafe { File::from_raw_fd(fd) })
}

fn stage(dir: &Found, kind: &wire::Kind) -> io::Result<StageName> {
    let name = format!("{STAGE_PREFIX}{}", new_id());
    let c = name_c(name.as_bytes())?;
    let fd = dir.fd.as_raw_fd();
    let st = match kind {
        wire::Kind::Folder => {
            mkdir(fd, &c, 0o777)?;
            stat_at(fd, &c)?
        }
        wire::Kind::File { executable, .. } => {
            let file = make_file(fd, &c, *executable)?;
            stat_of(file.as_raw_fd())?
        }
    };
    Ok(StageName { name, identity: Identity::of(st) })
}

fn walk_staged(dir: &Found, root: &Root, path: &[u8]) -> io::Result<(OwnedFd, CString)> {
    let source = name_c(root.stage.name.as_bytes())?;
    let mut parent = open_at(dir.fd.as_raw_fd(), &source, libc::O_PATH | libc::O_DIRECTORY)?;
    if Identity::of(stat_of(parent.as_raw_fd())?) != root.stage.identity {
        return Err(io::Error::other("The upload’s temporary folder changed."));
    }
    let mut parts = path.split(|&b| b == b'/').skip(1).peekable();
    while let Some(part) = parts.next() {
        let name = name_c(part)?;
        if parts.peek().is_none() {
            return Ok((parent, name));
        }
        parent = open_at(parent.as_raw_fd(), &name, libc::O_PATH | libc::O_DIRECTORY)?;
    }
    Err(io::ErrorKind::InvalidInput.into())
}

/// A file's `size` bytes read into `file`: their SHA-256, as the app says it too.
fn receive(reader: &mut BufReader<UnixStream>, mut file: &File, size: u64) -> Result<String, Refusal> {
    let digest = super::super::files::receive_bytes(reader, &mut file, size).map_err(|why| Refusal::new("short", why))?;
    match frame(reader)? {
        wire::Ask::Digest { sha256 } if sha256 == digest => Ok(digest),
        _ => Err(Refusal::new("bad_digest", "A file’s SHA-256 did not match. Start the upload again.")),
    }
}

/// Entry `entry` of `root` staged: a file's bytes from `reader`, and the file, open still.
fn take_entry(dest: &Found, root: &mut Root, entry: &wire::Entry, reader: &mut BufReader<UnixStream>) -> Result<Option<File>, Refusal> {
    let Some(within) = entry.path.iter().position(|&b| b == b'/') else {
        if let wire::Kind::File { size, .. } = entry.kind {
            let name = name_c(root.stage.name.as_bytes())?;
            let held = open_at(dest.fd.as_raw_fd(), &name, libc::O_PATH)?;
            if Identity::of(stat_of(held.as_raw_fd())?) != root.stage.identity {
                return Err(io::Error::other("The upload’s temporary file changed.").into());
            }
            let file = OpenOptions::new().write(true).open(held_path(held.as_raw_fd()))?;
            return root.fill(b"", file, size, reader, || Ok(())).map(Some);
        }
        return Ok(None);
    };
    let (parent, name) = walk_staged(dest, root, &entry.path)?;
    let fd = parent.as_raw_fd();
    match entry.kind {
        wire::Kind::Folder => mkdir(fd, &name, 0o777)?,
        wire::Kind::File { size, executable } => {
            let partial = name_c(format!("{STAGE_PREFIX}{}", new_id()).as_bytes())?;
            let file = make_file(fd, &partial, executable)?;
            return root.fill(&entry.path[within..], file, size, reader, || rename(fd, &partial, &name, libc::RENAME_NOREPLACE)).map(Some);
        }
    }
    Ok(None)
}

fn numbered(name: &[u8], n: u32) -> Vec<u8> {
    if let Ok(name) = std::str::from_utf8(name) {
        return files::numbered(name, n).into_bytes();
    }
    let suffix = format!(" {n}");
    let max = wire::MAX_NAME - suffix.len();
    let extension = name.iter().rposition(|&b| b == b'.').filter(|&i| i > 0 && name.len() - i < max / 2).unwrap_or(name.len());
    let (stem, ext) = name.split_at(extension);
    [&stem[..stem.len().min(max - ext.len())], suffix.as_bytes(), ext].concat()
}

fn keep_both(dest: &OwnedFd, name: &[u8], used: &HashSet<Vec<u8>>, originals: &HashSet<&[u8]>) -> io::Result<CString> {
    for n in 2..=100_001 {
        let next = numbered(name, n);
        if used.contains(&next) || originals.contains(next.as_slice()) {
            continue;
        }
        let next = name_c(&next)?;
        if lookup(dest, &next)?.is_none() {
            return Ok(next);
        }
    }
    Err(io::Error::other("No numbered name is available. Rename the conflicting item and try again."))
}

/// An item given the next free name for `name` in `dest` (held), by `give`.
fn beside(dest: &OwnedFd, name: &[u8], give: impl Fn(&CStr) -> io::Result<()>) -> io::Result<()> {
    loop {
        let to = keep_both(dest, name, &HashSet::new(), &HashSet::new())?;
        match give(&to) {
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
            done => return done,
        }
    }
}

pub(super) fn room_for<'a>(engine: &'a ArmadaEngine, dest: &Found, size: u64) -> Result<super::super::files::Held<'a>, Refusal> {
    // SAFETY: the kernel fills this buffer using a descriptor we hold.
    let mut fs: libc::statvfs = unsafe { std::mem::zeroed() };
    if unsafe { libc::fstatvfs(dest.fd.as_raw_fd(), &mut fs) } != 0 {
        return Err(io::Error::last_os_error().into());
    }
    let free = fs.f_bavail.saturating_mul(fs.f_frsize);
    engine.files.hold(format!("home-upload:{}", dest.st.st_dev), wire::ROOM_KEPT, size, free).map_err(|_| {
        Refusal::new(
            "disk_full",
            format!(
                "This upload needs {}. The destination has {} free and keeps {} free. Free some space or wait for another upload to finish.",
                files::size_said(size),
                files::size_said(free),
                files::size_said(wire::ROOM_KEPT)
            ),
        )
    })
}

fn check_dest(home: &Home, dir: &str, dest: &Found) -> Result<(), Refusal> {
    match home.find(dir, true) {
        Ok(now) if Identity::of(now.st) == Identity::of(dest.st) => super::changes::not_in_trash(home, &now).map_err(|why| Refusal::new(why.code, why.words)),
        _ => Err(Refusal::new("upload_moved", "The destination folder changed. Open it and start the upload again.")),
    }
}

fn upload(engine: &ArmadaEngine, home: &Home, dir: &str, dest: &Found, reader: &mut BufReader<UnixStream>, out: &mut UnixStream) -> Result<(), Refusal> {
    let (entries, roots) = manifest(reader)?;
    let mut originals = HashSet::new();
    let mut conflicts = Vec::with_capacity(roots.len());
    for (root, &offset) in roots.iter().enumerate() {
        let entry = &entries[offset];
        let old = lookup(&dest.fd, &name_c(&entry.path)?)?;
        let duplicate = !originals.insert(entry.path.as_slice());
        let conflict = if duplicate || old.is_some() {
            let replace = old.filter(|st| !duplicate && st.st_mode & libc::S_IFMT == libc::S_IFREG && matches!(entry.kind, wire::Kind::File { .. })).map(Existing);
            say(out, &wire::Reply::Conflict { root, replaceable: replace.is_some() })?;
            Some(Conflict { replace })
        } else {
            None
        };
        conflicts.push(conflict);
    }
    say(out, &wire::Reply::EndConflicts)?;
    // A person may take longer than a transfer's stall limit to answer.
    // A closed stream still wakes this read.
    out.set_read_timeout(None)?;
    let decision = frame(reader);
    out.set_read_timeout(Some(super::super::files::STALL))?;
    let wire::Ask::Choice { choice } = decision? else {
        return Err(Refusal::new("upload_choice", "The host expected a choice for the upload. Start the upload again."));
    };
    if choice == wire::Choice::Stop {
        return Ok(());
    }
    let mut used = HashSet::new();
    let mut chosen = Vec::with_capacity(roots.len());
    for (&offset, conflict) in roots.iter().zip(conflicts) {
        let entry = &entries[offset];
        let selected = match (conflict, choice) {
            (None, _) => Some((name_c(&entry.path)?, None)),
            (Some(_), wire::Choice::KeepBoth) => Some((keep_both(&dest.fd, &entry.path, &used, &originals)?, None)),
            (Some(Conflict { replace: Some(old) }), wire::Choice::Replace) => Some((name_c(&entry.path)?, Some(old))),
            _ => None,
        };
        if let Some((name, _)) = &selected {
            used.insert(name.to_bytes().to_vec());
        }
        chosen.push(selected);
    }
    let bytes = entries
        .iter()
        .filter_map(|entry| match entry.kind {
            wire::Kind::File { size, .. } if chosen[entry.root].is_some() => Some(size),
            _ => None,
        })
        .sum();
    check_dest(home, dir, dest)?;
    let uploads_any = chosen.iter().any(Option::is_some);
    let _room = uploads_any.then(|| room_for(engine, dest, bytes)).transpose()?;
    let record = uploads_any.then(|| Recovery::start(engine, dest)).transpose()?;
    let mut batch = Batch { home, dir, dest, roots: Vec::with_capacity(roots.len()), record, out: None, places: None, taken: Vec::new(), committed: false };
    batch.make_out()?;
    for (root, (selected, &offset)) in chosen.into_iter().zip(&roots).enumerate() {
        let item = selected
            .map(|(final_name, replace)| {
                let stage = stage(dest, &entries[offset].kind)?;
                Ok::<Root, io::Error>(Root { final_name, replace, stage, made: Tree::default(), files: HashMap::new(), published: false })
            })
            .transpose()?;
        batch.roots.push(item);
        if let Some(item) = &batch.roots[root] {
            if let Some(record) = &mut batch.record {
                record.add(&item.stage)?;
            }
            say(out, &wire::Reply::Take { root, name: item.final_name.to_bytes().to_vec() })?;
        }
    }
    if let Some(record) = &batch.record {
        record.through()?;
    }
    // (The disk held before a byte of a file is written, by a folder made on it.)
    let disk = batch.out.as_ref().map(|(_, out)| disk_of(out, c".")).transpose()?;
    say(out, &wire::Reply::Ready)?;
    let mut files = Written::default();
    for entry in &entries {
        if let Some(root) = &mut batch.roots[entry.root]
            && let Some(file) = take_entry(dest, root, entry, reader)?
        {
            files.add(file);
        }
    }
    say(out, &wire::Reply::Prepared)?;
    let mut taken = String::new();
    reader.take(64).read_line(&mut taken)?;
    if taken.strip_suffix('\n') != Some(files::TAKEN) {
        return Ok(());
    }
    check_dest(home, dir, dest)?;
    // (Its files are on the disk before anyone sees them, its names after.)
    let mut written = |files: Written, names: &[&CStr], also: &[&OwnedFd]| disk.as_ref().map_or(Ok(()), |disk| written(disk, files, &dest.fd, names, also, out));
    let staged = batch.roots.iter().flatten().map(|root| name_c(root.stage.name.as_bytes())).collect::<io::Result<Vec<_>>>()?;
    written(files, &staged.iter().map(CString::as_c_str).collect::<Vec<_>>(), &[])?;
    let replaced = batch.publish()?;
    batch.commit(replaced, |names, also| written(Written::default(), names, also))?;
    drop(batch);
    say(out, &wire::Reply::Committed)?;
    Ok(())
}

/// [`written_through`], a space said now and then while that takes long. The app gives
/// up on a host that says nothing for 90 seconds, and a reply after spaces reads the same.
fn written(disk: &OwnedFd, files: Written, dir: &OwnedFd, names: &[&CStr], also: &[&OwnedFd], out: &mut UnixStream) -> io::Result<()> {
    std::thread::scope(|scope| {
        let (tx, rx) = mpsc::channel();
        let sync = move || drop(tx.send(written_through(disk, files, dir, names, also)));
        // (With no thread to be had it isn't said to be written, and the upload is refused.)
        std::thread::Builder::new().name("home-upload-sync".into()).spawn_scoped(scope, sync)?;
        loop {
            match rx.recv_timeout(super::changes::STILL_AT_IT) {
                Ok(done) => return done,
                // (An app that has gone hears nothing: what it sent is kept all the same.)
                Err(mpsc::RecvTimeoutError::Timeout) => drop(out.write_all(b" ")),
                Err(mpsc::RecvTimeoutError::Disconnected) => return Err(io::ErrorKind::Other.into()),
            }
        }
    })
}

/// Whether file `name` of folder `dir` (held) reads as `sha256`: what an edit that kept its
/// length and its time can't hide from.
fn reads_as(dir: &OwnedFd, name: &CStr, sha256: &str) -> bool {
    let read = || -> io::Result<String> {
        let mut file = File::from(open_at(dir.as_raw_fd(), name, libc::O_RDONLY | libc::O_NONBLOCK | libc::O_NOCTTY)?);
        let mut digest = sha2::Sha256::new();
        let mut buf = vec![0u8; 256 * 1024];
        loop {
            match file.read(&mut buf) {
                Ok(0) => return Ok(files::digest_hex(&digest.finalize())),
                Ok(n) => digest.update(&buf[..n]),
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                Err(e) => return Err(e),
            }
        }
    };
    read().is_ok_and(|read| read == sha256)
}

/// What a batch replaces, on its way to the host's Trash: the place kept there for each
/// file, by its root, then its receipt.
#[derive(Default)]
struct Replaced {
    records: Vec<(usize, trash::Record)>,
    // A rename changes ctime. Compare the file with its stamp in
    // the Trash if the upload has to give it back.
    receipts: Vec<(usize, TrashReceipt, Was)>,
    /// The Trash, its folders staying as they are from the first place kept there until the batch
    /// stands or is taken back. (Let go of last: a record no item came for goes from the same folder.)
    trash: Option<trash::Kept>,
}

fn no_trash(why: super::changes::Refused) -> Refusal {
    Refusal::new("upload_trash", format!(/* words */ "Nothing was replaced, because the host’s Trash can’t be used. {}", why.words))
}

struct Batch<'a> {
    home: &'a Home,
    /// The folder it goes to, as asked: by a path from home.
    dir: &'a str,
    dest: &'a Found,
    roots: Vec<Option<Root>>,
    record: Option<Recovery>,
    /// Where what was published and can't stay is taken out into, to be removed.
    out: Option<(StageName, OwnedFd)>,
    /// The Trash, and every place kept there for what is replaced.
    places: Option<(Trash, Vec<trash::Place>)>,
    /// Those of them that another program took, each with the next kept in its stead: nothing of this
    /// batch is there.
    taken: Vec<trash::Place>,
    committed: bool,
}

impl Batch<'_> {
    /// `out` made and recorded, before anything is staged: by the time it is needed the disk
    /// may take nothing more.
    fn make_out(&mut self) -> io::Result<()> {
        if let Some(record) = &mut self.record {
            let stage = stage(self.dest, &wire::Kind::Folder)?;
            let noted = record.keep(&stage).and_then(|()| open_at(self.dest.fd.as_raw_fd(), &name_c(stage.name.as_bytes())?, libc::O_PATH | libc::O_DIRECTORY));
            let fd = noted.inspect_err(|_| drop(done_with(self.dest, &stage, record)))?;
            self.out = Some((stage, fd));
        }
        Ok(())
    }

    /// A place kept in the host's Trash for each file to be replaced, so the person can put
    /// it back, and what is about to happen written in the batch's record: all on the disk
    /// before anything has another name. Where the Trash can't take one, nothing is
    /// replaced.
    fn prepare(&mut self) -> Result<Replaced, Refusal> {
        let mut replaced = Replaced::default();
        if !self.roots.iter().flatten().any(|root| root.replace.is_some()) {
            return Ok(replaced);
        }
        let Some(trash) = Trash::open(self.home, true).map_err(no_trash)?.filter(|trash| trash.dev() == self.dest.st.st_dev) else {
            return Err(Refusal::new("upload_trash", /* words */ "Nothing was replaced, because this folder is on another disk than the host’s Trash. Choose Keep Both instead."));
        };
        let trash = &*replaced.trash.insert(trash.kept(&|| true).map_err(no_trash)?);
        let (mut lines, mut places) = (Vec::new(), Vec::new());
        for (at, root) in self.roots.iter().enumerate() {
            let Some((root, old)) = root.as_ref().and_then(|root| Some((root, root.replace.as_ref()?))) else { continue };
            let record = trash.record(self.home, &root.origin(self.dest), &old.0, 1, &AtomicBool::new(false)).map_err(no_trash)?;
            let Some(line) = root.exchange(&record.place()) else { continue };
            lines.push(line);
            places.push(record.place());
            replaced.records.push((at, record));
        }
        self.places = Some((Trash::clone(trash), places));
        let records: Vec<&trash::Record> = replaced.records.iter().map(|(_, record)| record).collect();
        trash::write_through(&records).map_err(no_trash)?;
        if let Some(record) = &mut self.record {
            for line in &lines {
                record.append(line, false)?;
            }
            record.through()?;
        }
        Ok(replaced)
    }

    /// Every item given its name, or none: what is replaced has the upload's own name for
    /// now, and goes to the Trash as the batch is committed. The folder is looked for right before
    /// each ([`check_dest`]): the files, and the records in the Trash, were written through to the disk
    /// till now, which can take long.
    fn publish(&mut self) -> Result<Replaced, Refusal> {
        for root in self.roots.iter_mut().flatten() {
            root.made = Tree::of(&self.dest.fd, &name_c(root.stage.name.as_bytes())?)?;
            if !root.files.iter().all(|(path, (written, _))| root.made.get(path) == Some(written)) {
                return Err(io::Error::other("A temporary upload item changed.").into());
            }
        }
        let replaced = self.prepare()?;
        if let Some(record) = &self.record {
            record.changed.set(true);
        }
        let fd = self.dest.fd.as_raw_fd();
        let mut gone = None;
        let result = (|| {
            for root in self.roots.iter_mut().flatten() {
                if let Err(why) = check_dest(self.home, self.dir, self.dest) {
                    gone = Some(why);
                    return Err(io::ErrorKind::NotFound.into());
                }
                let part = name_c(root.stage.name.as_bytes())?;
                if !same_at(&self.dest.fd, &part, root.stage.identity)? {
                    return Err(io::Error::other("A temporary upload item changed."));
                }
                let (folder, name) = (&self.dest.fd, &root.final_name);
                let mut give_name = |flags| root.made.named(hold(folder, &part), (folder, &part), (folder, name), || rename(fd, &part, name, flags));
                if let Some(old) = &root.replace {
                    if !lookup(&self.dest.fd, name)?.is_some_and(|st| old.unchanged(st)) {
                        return Err(io::Error::other("A file chosen for replacement changed. Start the upload again."));
                    }
                    give_name(libc::RENAME_EXCHANGE)?;
                    root.published = true;
                    if !same_at(&self.dest.fd, &part, Identity::of(old.0))? {
                        return Err(io::Error::other("A file chosen for replacement changed. Start the upload again."));
                    }
                } else {
                    give_name(libc::RENAME_NOREPLACE)?;
                    root.published = true;
                }
            }
            Ok(())
        })();
        if let Err(error) = result {
            self.rollback(&replaced)?;
            if let Some(why) = gone {
                return Err(why);
            }
            let error =
                if error.kind() == io::ErrorKind::AlreadyExists { "A name was taken during the upload. Start the upload again to choose what to do.".into() } else { super::ended(&error.to_string()) };
            return Err(Refusal::new("upload_publication", error));
        }
        Ok(replaced)
    }

    /// What was replaced moved to the Trash, and all of it on the disk (`written`, told the
    /// names given and the other folders changed): the batch then stands. Where that can't be, every item has its old name again, but for
    /// one somebody has changed.
    fn commit(&mut self, mut replaced: Replaced, written: impl FnOnce(&[&CStr], &[&OwnedFd]) -> io::Result<()>) -> Result<(), Refusal> {
        let kept = self.keep_replaced(&mut replaced).map_err(no_trash).and_then(|()| {
            let names: Vec<&CStr> = self.roots.iter().flatten().map(|root| root.final_name.as_c_str()).collect();
            let trash = replaced.trash.as_ref().map(|trash| trash.folders());
            written(&names, trash.as_ref().map_or(&[][..], |folders| &folders[..])).map_err(Refusal::from)
        });
        if let Err(why) = kept {
            self.rollback(&replaced)?;
            return Err(why);
        }
        if let Some(record) = &self.record {
            record.changed.set(false);
        }
        self.committed = true;
        Ok(())
    }

    /// What each root replaced (it has the upload's own name now) moved to the place kept
    /// for it in the Trash. Where that is taken by then the next one kept is written down as the
    /// first was, before it goes there.
    fn keep_replaced(&mut self, replaced: &mut Replaced) -> Result<(), super::changes::Refused> {
        let Some(trash) = &replaced.trash else { return Ok(()) };
        for (at, record) in replaced.records.drain(..) {
            let Some((root, old)) = self.roots[at].as_ref().and_then(|root| Some((root, root.replace.as_ref()?))) else { continue };
            let mut in_trash = None;
            let mut still = |dir: &OwnedFd, name: &CStr, moved: bool| {
                let Ok(st) = stat_at(dir.as_raw_fd(), name) else { return false };
                if moved {
                    in_trash = Some(was(&st));
                }
                ident_of(&st) == ident_of(&old.0)
            };
            let mut kept = record.place().record;
            let mut another = |record: &trash::Record| {
                if let Some(journal) = &self.record {
                    journal.append(&root.exchange(&record.place()).ok_or(io::ErrorKind::NotFound)?, true)?;
                }
                if let Some((_, places)) = &mut self.places {
                    self.taken.extend(places.extract_if(.., |place| place.record == kept));
                    places.push(record.place());
                    kept = record.place().record;
                }
                Ok(())
            };
            let receipt = trash.take_in(self.home, &self.dest.fd, OsStr::new(&root.stage.name), &root.origin(self.dest), record, &mut still, &mut another, &AtomicBool::new(false))?;
            let stamp = in_trash.ok_or_else(|| super::changes::Refused::changed(&receipt.origin))?;
            replaced.receipts.push((at, receipt, stamp));
        }
        Ok(())
    }

    /// Every item published taken away again, and what it replaced given its name. One
    /// somebody has changed since, or put something in, stays, what it replaced in the
    /// Trash or beside it.
    fn rollback(&mut self, replaced: &Replaced) -> Result<(), Refusal> {
        let dest = &self.dest.fd;
        let mut left = Vec::new();
        for (at, root) in self.roots.iter_mut().enumerate().rev().filter_map(|(at, root)| Some((at, root.as_mut().filter(|root| root.published)?))) {
            let part = name_c(root.stage.name.as_bytes())?;
            // (One in the Trash already comes back first.)
            let old_back = || match replaced.receipts.iter().find(|(of, ..)| *of == at) {
                Some((_, receipt, stamp)) => replaced.trash.as_ref().is_some_and(|trash| trash.give_back(receipt, *stamp, dest, &part)),
                None => true,
            };
            // (A file no program could be kept from writing to is read once more.)
            let (files, made) = (&root.files, &root.made);
            let mut may = |path: &[u8], (dir, name): (&OwnedFd, &CStr), held: bool| {
                let known = held && made.is_sure(path);
                (known || files.get(path).is_none_or(|(_, sha256)| reads_as(dir, name, sha256))).then_some(None)
            };
            // (As it was once it had its name, or none of it goes.)
            if made.still(dest, &root.final_name, false, &mut || true)
                && old_back()
                && let Some((_, out)) = &self.out
                && remove_known(out, (dest, &root.final_name), &mut Going { record: self.record.as_ref(), ..Going::of(made, &mut may) })
            {
                root.published = false;
                if root.replace.is_none() || rename(dest.as_raw_fd(), &part, &root.final_name, libc::RENAME_NOREPLACE).is_ok() {
                    continue;
                }
            }
            // (Whatever has the upload's hidden name is given one people see.)
            if !matches!(lookup(dest, &part), Ok(None))
                && let Err(error) = beside(dest, root.final_name.to_bytes(), |to| trash::rename(dest, &part, dest, to))
            {
                tracing::warn!(%error, name = root.stage.name, "a file an upload replaced has its hidden name still");
            }
            left.push(root.final_name.to_string_lossy());
        }
        if left.is_empty() {
            Ok(())
        } else {
            // The account changed these entries from outside Armada while
            // committing. Keep any saved original instead of guessing at it.
            Err(Refusal::new("upload_rollback", format!("The destination changed during the upload. Check these names on the host: {}.", left.join(", "))))
        }
    }
}

impl Drop for Batch<'_> {
    fn drop(&mut self) {
        let mut cleaned = true;
        for root in self.roots.iter().flatten() {
            cleaned &= if root.published { self.committed } else { remove_stage(self.dest, &root.stage).is_ok() };
        }
        if let (Some((stage, _)), Some(record)) = (&self.out, &self.record) {
            cleaned &= done_with(self.dest, stage, record).is_ok();
        }
        if !self.committed {
            // (What was replaced can have the upload's hidden name still, and a place kept for it
            // its record: this one alone says what they are.)
            let hidden = |root: &Root| !matches!(name_c(root.stage.name.as_bytes()).and_then(|part| lookup(&self.dest.fd, &part)), Ok(None));
            cleaned &= !self.roots.iter().flatten().any(|root| root.replace.is_some() && hidden(root));
        }
        // (Those kept for nothing go, from the disk too, before what says which they were does: where
        // the upload stands, those whose place was taken, and never one that has its item, which a
        // removal can have out of the Trash by now.)
        if let Some((trash, places)) = &self.places {
            let places = if self.committed { &[][..] } else { &places[..] };
            if !(places.is_empty() && self.taken.is_empty()) {
                cleaned &= trash.drop_records(places.iter().chain(&self.taken)).is_ok();
            }
        }
        if let Some(record) = &self.record {
            if cleaned { drop(fs::remove_file(&record.path)) } else { record.retire() }
        }
    }
}

/// A folder of the daemon's own in a folder of home, hidden from listings and recorded
/// with an upload's records, so a daemon's start clears what a stop left: where a copy
/// the daemon makes in home (a host's File Manager's Copy or Duplicate) is made whole
/// before it is given its name. What is left in it goes when it is dropped. One a person's
/// items are taken out of their folders into ([`Holder::taking`]) gives back what is left in
/// it instead, then or at the daemon's next start.
pub(super) struct Holder<'a> {
    dest: &'a Found,
    stage: StageName,
    record: Recovery,
    /// The holder, held (`O_PATH`): what is made in it is made through this.
    pub(super) fd: OwnedFd,
    /// What is in it is a person's: it isn't removed.
    keep: bool,
}

impl<'a> Holder<'a> {
    pub(super) fn make(engine: &ArmadaEngine, dest: &'a Found) -> io::Result<Holder<'a>> {
        Holder::made(engine, dest, false)
    }

    /// One in `dest`, to take items below that out into: what is in it is the person's.
    pub(super) fn taking(engine: &ArmadaEngine, dest: &'a Found) -> io::Result<Holder<'a>> {
        Holder::made(engine, dest, true)
    }

    fn made(engine: &ArmadaEngine, dest: &'a Found, taking: bool) -> io::Result<Holder<'a>> {
        let mut record = Recovery::start(engine, dest)?;
        let stage = match stage(dest, &wire::Kind::Folder) {
            Ok(stage) => stage,
            Err(e) => {
                let _ = fs::remove_file(&record.path);
                return Err(e);
            }
        };
        let held = (|| {
            if taking {
                record.keep(&stage)?
            } else {
                record.add(&stage)?
            }
            record.through()?;
            let fd = open_at(dest.fd.as_raw_fd(), &name_c(stage.name.as_bytes())?, libc::O_PATH | libc::O_DIRECTORY)?;
            if Identity::of(stat_of(fd.as_raw_fd())?) != stage.identity {
                return Err(io::Error::other("The copy’s temporary folder changed."));
            }
            Ok(fd)
        })();
        match held {
            Ok(fd) => Ok(Holder { dest, stage, record, fd, keep: taking }),
            Err(e) => {
                if remove_stage(dest, &stage).is_ok() {
                    let _ = fs::remove_file(&record.path);
                }
                Err(e)
            }
        }
    }

    /// `name`, `made` whole in the holder, given its place as `to` in the folder the holder
    /// is in, never over anything.
    pub(super) fn publish(&self, name: &CStr, to: &CStr, made: &mut Tree) -> io::Result<()> {
        made.named(hold(&self.fd, name), (&self.fd, name), (&self.dest.fd, to), || trash::rename(&self.fd, name, &self.dest.fd, to))
    }

    /// `name`, published but not to be kept, removed again while it is still what was `made`
    /// and `may` lets each thing in it go: whether none of it is left there. What somebody has
    /// changed stays where they see it.
    pub(super) fn take_back<'m>(&'m mut self, name: &CStr, made: &'m Tree, may: May<'m>) -> bool {
        if matches!(lookup(&self.dest.fd, name), Ok(None)) {
            return true;
        }
        if !made.still(&self.dest.fd, name, false, &mut || true) {
            return false;
        }
        // (What is in the holder from here on is given back, should the daemon end first.)
        if let Err(error) = self.record.keep(&self.stage).and_then(|()| self.record.through()) {
            tracing::warn!(%error, holder = self.stage.name, "a copy its disk didn’t keep can’t be taken back");
            return false;
        }
        self.keep = true;
        remove_known(&self.fd, (&self.dest.fd, name), &mut Going { record: Some(&self.record), ..Going::of(made, may) })
    }

    /// `name` of the folder the holder is in removed for good ([`remove_known`]) as far as it is
    /// what is in `tree` and `may` lets it go, until Stop: whether all of it went.
    pub(super) fn let_go<'m>(&'m self, name: &CStr, tree: &'m Tree, may: May<'m>, stop: &'m AtomicBool) -> bool {
        remove_known(&self.fd, (&self.dest.fd, name), &mut Going { record: Some(&self.record), stop: Some(stop), ..Going::of(tree, may) })
    }
}

/// The other of an item about to go for good (its copy, or what it is a copy of), as it was
/// found: while it stays that, nothing is lost with the item. No program writes to it till
/// this is dropped, where its disk can hold a file.
pub(super) struct Other<'a> {
    quiet: Option<Quiet>,
    there: Box<dyn Fn() -> bool + 'a>,
}

impl<'a> Other<'a> {
    /// `there`: whether it is where it was found, unchanged. (A file held keeps what is in it,
    /// not its place.)
    pub(super) fn new(quiet: Option<Quiet>, there: impl Fn() -> bool + 'a) -> Other<'a> {
        Other { quiet, there: Box::new(there) }
    }

    /// Whether it is where it was found, unchanged: its disk can take its time to say.
    fn is_there(&self) -> bool {
        (self.there)()
    }

    /// Whether no program has asked to write to it since, where it is held.
    fn unwritten(&self) -> bool {
        self.quiet.as_ref().is_none_or(Quiet::unbroken)
    }
}

/// Asked of what is in an item to be removed, once a holder alone has its name and just before
/// it goes for good: its path, the folder it is in there and its name, and whether nothing was
/// written to it since it was known, for it is held ([`Quiet`]). None keeps it. What is answered
/// is held till it has gone, and must stay.
pub(super) type May<'a> = &'a mut dyn FnMut(&[u8], (&OwnedFd, &CStr), bool) -> Option<Option<Other<'a>>>;

/// An item on its way out for good: what of it is known, and what must hold for that to go.
struct Going<'a> {
    tree: &'a Tree,
    may: May<'a>,
    /// Its name in the folder it leaves.
    root: Vec<u8>,
    /// Files one name of which has gone, each as that left it (which changes the change time
    /// its other names show; none where the file couldn't be held).
    gone: HashMap<kept::Id, Option<kept::Stamp>>,
    /// Where the folders emptied on the way are written down, and the modes of those opened up
    /// for that. With none, one its owner can't change stays.
    record: Option<&'a Recovery>,
    /// Asked before each item, and as it goes: what hasn't gone by then stays.
    stop: Option<&'a AtomicBool>,
}

impl<'a> Going<'a> {
    fn of(tree: &'a Tree, may: May<'a>) -> Going<'a> {
        Going { tree, may, root: Vec::new(), gone: HashMap::new(), record: None, stop: None }
    }

    /// Whether folder `own`, at `path` of the item, can be emptied: it is `id`, and one its
    /// owner can't change is opened up ([`Recovery::open_up`]).
    fn opened(&self, path: &[u8], id: kept::Id, own: &OwnFolder) -> bool {
        let open_up = || self.record.is_some_and(|record| record.open_up([&self.root, path].concat(), own).unwrap_or(false));
        own.stat().is_ok_and(|st| kept::id_of(&st) == id) && (own.mode() & 0o700 == 0o700 || open_up())
    }

    fn stopped(&self) -> bool {
        self.stop.is_some_and(|stop| stop.load(Ordering::Relaxed))
    }
}

/// Item `name` of folder `from` (held) removed for good, as far as it is `going`'s: whether all
/// of it went. Each thing in it is taken out of its folder into `out` (a holder what is in
/// which is the person's), under the path it had, and looked at once more there: nothing that
/// has its name by then, or was written to it, goes with it. What came or changed since, what
/// a program has open to write and what `may` keeps stay, with the folders they are in.
fn remove_known(out: &OwnedFd, (from, name): (&OwnedFd, &CStr), going: &mut Going) -> bool {
    going.root = name.to_bytes().to_vec();
    remove_at(out, from, name, b"", going)
}

fn remove_at(out: &OwnedFd, from: &OwnedFd, name: &CStr, path: &[u8], going: &mut Going) -> bool {
    if going.stopped() {
        return false;
    }
    let Some(known) = going.tree.get(path).copied() else { return false };
    let Ok(st) = stat_at(from.as_raw_fd(), name) else { return false };
    if kept::id_of(&st) != known.0 {
        return false;
    }
    if st.st_mode & libc::S_IFMT == libc::S_IFDIR {
        let Some(own) = own_folder(from, name).ok().filter(|own| !own.is_mount_root() && going.opened(path, known.0, own)) else { return false };
        let gone = own.list().is_ok_and(|sub| stat_of(sub.as_raw_fd()).is_ok_and(|st| kept::id_of(&st) == known.0) && empty_known(out, &sub, name, path, going))
            && taken_out(out, from, name, going.record, |st| {
                kept::id_of(st) == known.0
                    && (going.may)(path, (out, name), false).is_some_and(|other| other.as_ref().is_none_or(Other::is_there) && !going.stopped() && unlink(out, name, true).is_ok())
            });
        if !gone
            && let Some(record) = going.record
            && let Err(error) = record.shut(&[&going.root, path].concat(), &own, (from, name))
        {
            tracing::warn!(%error, "a folder in a host's home hasn’t its own mode again: the next start tries once more");
        }
        return gone;
    }
    // (That can wait for a program that writes to it, and Stop come meanwhile.)
    let Ok(quiet) = hold(from, name) else { return false };
    if going.stopped() {
        return false;
    }
    let Ok(st) = quiet.as_ref().map_or_else(|| stat_at(from.as_raw_fd(), name), Quiet::stat) else { return false };
    // (How another name of it left it isn't known: only reading it tells of an edit since.)
    let (same, to_read) = match going.gone.get(&known.0) {
        None => (was(&st) == known, false),
        Some(Some(left)) => (was(&st) == (known.0, *left), false),
        Some(None) => (same_but_name(&st, &known), true),
    };
    let gone = same
        && taken_out(out, from, name, going.record, |now| {
            same_but_name(now, &was(&st))
                && (going.may)(path, (out, name), quiet.is_some() && !to_read).is_some_and(|other| {
                    before(DiskCall::Remove, out, name).is_ok()
                        // (The other's disk can take its time: all that is quick comes after.)
                        && other.as_ref().is_none_or(Other::is_there)
                        && stat_at(out.as_raw_fd(), name).is_ok_and(|last| was(&last) == was(now))
                        && quiet.as_ref().is_none_or(Quiet::unbroken)
                        && other.as_ref().is_none_or(Other::unwritten)
                        && !going.stopped()
                        // (The other is held till this has gone.)
                        && before(DiskCall::Unlink, out, name).is_ok()
                        && unlink(out, name, false).is_ok()
                })
        });
    if gone {
        let left = quiet.and_then(|quiet| quiet.stat().ok().filter(|_| quiet.unbroken()));
        going.gone.insert(known.0, left.map(|st| stamp(&st)));
    }
    gone
}

/// What is in folder `sub` (held; `name` of the folder it is in) removed as [`remove_at`]
/// says, through a folder of that name in `out`: whether it is empty now.
fn empty_known(out: &OwnedFd, sub: &OwnedFd, name: &CStr, path: &[u8], going: &mut Going) -> bool {
    let Ok(names) = read_names_while(sub, &|| !going.stopped()) else { return false };
    if names.is_empty() {
        return true;
    }
    if going.record.is_some_and(|record| stat_of(sub.as_raw_fd()).and_then(|st| record.emptied([&going.root, path].concat(), Identity::of(st))).is_err()) {
        return false;
    }
    let Ok(inside) = mkdir(out.as_raw_fd(), name, 0o700).and_then(|()| open_at(out.as_raw_fd(), name, libc::O_PATH | libc::O_DIRECTORY)) else { return false };
    // (Each let go of, whatever stays of the others, until Stop.)
    let mut all = true;
    for name in names {
        if going.stopped() {
            all = false;
            break;
        }
        all &= CString::new(name.as_bytes()).is_ok_and(|child| remove_at(&inside, sub, &child, &[path, b"/", name.as_bytes()].concat(), going));
    }
    // (With something in it that couldn't go back it stays, for `bring_out`.)
    unlink(out, name, true).is_ok() && all
}

/// `name` taken from folder `from` into `out` (both held), and gone from there where `goes`,
/// told what it is there, says so. It has its name again where it doesn't, or stays in `out`
/// where another has that by now. `record`, which says what `out` is, is told which.
fn taken_out(out: &OwnedFd, from: &OwnedFd, name: &CStr, record: Option<&Recovery>, goes: impl FnOnce(&libc::stat) -> bool) -> bool {
    let taken = trash::rename(from, name, out, name).is_ok();
    let gone = taken && stat_at(out.as_raw_fd(), name).is_ok_and(|st| goes(&st));
    if let Some(record) = record {
        if gone { &record.went } else { &record.changed }.set(true);
    }
    if taken && !gone {
        let _ = trash::rename(out, name, from, name);
    }
    gone
}

impl Drop for Holder<'_> {
    fn drop(&mut self) {
        let done = if self.keep { done_with(self.dest, &self.stage, &self.record) } else { remove_stage(self.dest, &self.stage) };
        match done {
            Ok(()) => drop(fs::remove_file(&self.record.path)),
            Err(error) => tracing::warn!(%error, holder = self.stage.name, "a holder in a host's home is left for the next start"),
        }
    }
}

fn held_path(fd: i32) -> PathBuf {
    PathBuf::from(format!("/proc/self/fd/{fd}"))
}

fn remove_stage(dest: &Found, stage: &StageName) -> io::Result<()> {
    let name = name_c(stage.name.as_bytes())?;
    let Some(st) = lookup(&dest.fd, &name)?.filter(|st| staging_name(stage.name.as_bytes()) && Identity::of(*st) == stage.identity) else {
        return Ok(());
    };
    // (A copy of a read-only folder, stopped partway, is one too: it goes all the same.)
    trash::remove_tree(&dest.fd, &name, &trash::Removal::own(st.st_dev, &AtomicBool::new(false), &AtomicU64::new(0)))
}

/// The folders whose items were taken out of them into others of their names ([`remove_known`]):
/// which each was, by its path from the folder a record is of.
type Emptied = HashMap<Vec<u8>, Identity>;

/// The name of `stage` in folder `dest`, where that is there still.
fn stage_at(dest: &Found, stage: &StageName) -> io::Result<Option<CString>> {
    let name = name_c(stage.name.as_bytes())?;
    Ok((staging_name(stage.name.as_bytes()) && same_at(&dest.fd, &name, stage.identity)?).then_some(name))
}

/// What is in `stage` (one of `record`'s), the person's, given names in the folder it is in
/// ([`merge`]). The empty folder stays ([`remove_empty`]). Why not all of that is done, where it
/// isn't.
fn bring_out(dest: &Found, stage: &StageName, record: &Recovery) -> io::Result<()> {
    let Some(name) = stage_at(dest, stage)? else { return Ok(()) };
    let held = [name.to_bytes(), b"/"].concat();
    merge((&open_at(dest.fd.as_raw_fd(), &name, libc::O_PATH | libc::O_DIRECTORY)?, &held), (&dest.fd, b""), record)
}

/// `stage` removed, with nothing in it any more.
fn remove_empty(dest: &Found, stage: &StageName) -> io::Result<()> {
    stage_at(dest, stage)?.map_or(Ok(()), |name| unlink(&dest.fd, &name, true))
}

/// `stage` let go of for good: what is in it brought out ([`bring_out`]), all that was done with
/// `record` on the disk, and the empty folder gone. It stays, and `record` has to, while a folder
/// opened up hasn't its own mode again: the disk can have another number by the start that tries
/// once more, which then knows it by this. (Where all that was taken out has gone, that is written
/// through by itself: the whole disk waits for what every other program writes there.)
fn done_with(dest: &Found, stage: &StageName, record: &Recovery) -> io::Result<()> {
    let out = bring_out(dest, stage, record);
    let gone = || stage_at(dest, stage)?.map_or(Ok(()), |name| written_through(&disk_of(&dest.fd, c".")?, Written::default(), &dest.fd, &[&name], &[]));
    let on_disk = match (record.changed.get(), record.went.get()) {
        (true, _) => on_its_disk(dest),
        (false, true) => gone(),
        (false, false) => Ok(()),
    };
    record.changed.set(on_disk.is_err());
    let done = out.and(on_disk).and_then(|()| if record.unshut.borrow().is_empty() { remove_empty(dest, stage) } else { Err(io::Error::other("a folder opened up hasn’t its own mode again")) });
    done.inspect_err(|_| record.retire())
}

/// All that was given a name in folder `dest`, or its mode, on its disk.
fn on_its_disk(dest: &Found) -> io::Result<()> {
    disk_of(&dest.fd, c".").and_then(|disk| disk_written(&disk))
}

/// What is in folder `from` given names in folder `to` (both held, each with the way to it from
/// the folder `record` is of, its last “/” too): each its own, or the next free one. What was
/// taken out of a folder (`record` says which) goes back into that one, also where its owner
/// can't change it, which has its own mode again after; never into another that has its name
/// since. Each is tried, whatever becomes of the others: the first thing not done is why.
fn merge((from, held): (&OwnedFd, &[u8]), (to, path): (&OwnedFd, &[u8]), record: &Recovery) -> io::Result<()> {
    let mut done = Ok(());
    for item in read_names(from)? {
        let item = name_c(item.as_bytes())?;
        let held = [held, item.to_bytes()].concat();
        let give = |name: &CStr| record.rename((from, &item, &held), (to, name, &[path, name.to_bytes()].concat()));
        let named = match give(&item) {
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
                let (back, all) = back_into((from, &held), to, &item, &[path, item.to_bytes()].concat(), record);
                all.and(if back { Ok(()) } else { beside(to, item.to_bytes(), give) })
            }
            named => named,
        };
        done = done.and(named);
    }
    done
}

/// What is in folder `item` of `from` (at `held`) given names in the one it was taken out of, `item`
/// of `to` (both held; at `path`), where that is there still: whether all of it went back, and what
/// wasn't done (that folder can have another mode than its own then).
fn back_into((from, held): (&OwnedFd, &[u8]), to: &OwnedFd, item: &CStr, path: &[u8], record: &Recovery) -> (bool, io::Result<()>) {
    let (Ok(inside), Ok(own)) = (open_at(from.as_raw_fd(), item, libc::O_PATH | libc::O_DIRECTORY), own_folder(to, item)) else { return (false, Ok(())) };
    if !own.stat().is_ok_and(|st| record.emptied.borrow().get(path) == Some(&Identity::of(st))) {
        return (false, Ok(()));
    }
    let opened = if own.mode() & 0o700 == 0o700 { Ok(true) } else { record.open_up(path.to_vec(), &own) };
    // (One just given another mode is gone into with that, and keeps it.)
    let merged = opened.and_then(|_| merge((&inside, &[held, b"/"].concat()), (&own.list()?, &[path, b"/"].concat()), record));
    let shut = record.shut(path, &own, (to, item));
    // (With something in it still it isn't removed.)
    (unlink(from, item, true).is_ok(), merged.and(shut))
}

#[derive(Serialize, Deserialize)]
struct Recorded {
    /// The actual path from home, with every link resolved before staging.
    dest: Vec<u8>,
    identity: Identity,
}

/// A file about to be replaced, written before it is: enough to give it its name again.
/// (A daemon of an earlier release can't read the line, and leaves the whole record for
/// one that can.)
#[derive(Serialize, Deserialize)]
struct Exchange {
    /// The upload's name for the new file, which the old one has once they have changed
    /// names, and the new file, with its size, when it was written and its SHA-256: in its
    /// new place it is still the upload's while it has these.
    stage: StageName,
    made: [i64; 3],
    sha256: String,
    /// The name replaced, and the file that had it.
    name: Vec<u8>,
    old: Identity,
    /// The place kept in the Trash for it, and that place's record.
    slot: Vec<u8>,
    record: Ident,
}

/// A line of a batch's record after its first.
#[derive(Serialize, Deserialize)]
#[serde(untagged)]
enum Line {
    Exchange {
        exchange: Exchange,
    },
    /// A folder what is in which is the person's ([`bring_out`]).
    Kept {
        kept: StageName,
    },
    Opened {
        opened: Opened,
    },
    /// The folder at this path has its own mode again, on the disk, whatever a line before says.
    Closed {
        closed: Vec<u8>,
    },
    Emptied {
        emptied: EmptiedFolder,
    },
    Stage(StageName),
}

/// A folder of the person's what is in which is being taken out of it: its path from the folder
/// the record is of, and which it is.
#[derive(Serialize, Deserialize)]
struct EmptiedFolder {
    path: Vec<u8>,
    identity: Identity,
}

/// A folder of the person's that its owner couldn't change, opened up to be emptied or to be
/// moved: its path from the folder the record is of, the mode it was opened up to, and its own.
#[derive(Serialize, Deserialize)]
struct Opened {
    path: Vec<u8>,
    /// Where it was, in a folder what is in which is the person's, as it was opened up to go to
    /// `path`: it can be there still.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    held: Option<Vec<u8>>,
    identity: Identity,
    opened: u32,
    mode: u32,
}

impl Opened {
    /// Its own mode given back to it, where it is still at `path`: whether it was. Never through a
    /// link, and never to one that has another than it was opened up with: somebody has given
    /// it that since.
    fn shut(&self, path: &[u8], dest: &Found) -> io::Result<bool> {
        let mut dir = dest.fd.try_clone()?;
        let mut parts = path.split(|&b| b == b'/').map(name_c).collect::<io::Result<Vec<_>>>()?;
        let Some(name) = parts.pop() else { return Ok(false) };
        for part in parts {
            dir = match open_at(dir.as_raw_fd(), &part, libc::O_PATH | libc::O_DIRECTORY) {
                Err(e) if matches!(e.kind(), io::ErrorKind::NotFound | io::ErrorKind::NotADirectory) => return Ok(false),
                opened => opened?,
            };
        }
        if !same_at(&dir, &name, self.identity)? {
            return Ok(false);
        }
        // (The one held is it, whatever has the name by now.)
        let own = own_folder(&dir, &name)?;
        if Identity::of(own.stat()?) != self.identity {
            return Ok(false);
        }
        before(DiskCall::Shut, &dir, &name)?;
        own.shut_from(self.opened, self.mode)?;
        Ok(true)
    }
}

impl Exchange {
    /// The old file, where it still has the upload's name, given its own again: in the new
    /// one's place, or the next free name where another file has it by now or the new one
    /// was edited since. The new one goes only while it is what the upload made. What went to
    /// the Trash stays there, and so does its record: the others go apart from this
    /// ([`Trash::drop_records`]). `done` where any of that was.
    fn undo(&self, dest: &Found, done: &mut bool) -> io::Result<()> {
        let part = name_c(self.stage.name.as_bytes())?;
        if staging_name(self.stage.name.as_bytes()) {
            let (dir, name) = (&dest.fd, name_c(&self.name)?);
            let exchange = || before(DiskCall::Rename, dir, &part).and_then(|()| rename(dir.as_raw_fd(), &part, &name, libc::RENAME_EXCHANGE));
            // (The new one has the hidden name: the two never changed names, or did so back as an
            // earlier start undid this. Edited by then, it is the person's, and has its name again.)
            if same_at(dir, &part, self.stage.identity)? {
                let quiet = hold(dir, &part);
                if let Ok(quiet) = &quiet
                    && self.is_made(dir, &part, quiet.as_ref(), false)
                {
                    unlink(dir, &part, false)?;
                } else if same_at(dir, &name, self.old)? {
                    exchange()?;
                } else {
                    beside(dir, &self.name, |to| trash::rename(dir, &part, dir, to))?;
                }
                *done = true;
            }
            if same_at(dir, &part, self.old)? {
                let mut back = false;
                // (Held while it is read, and till it has gone: one a program has open to write is
                // changed.)
                if let Ok(quiet) = hold(dir, &name)
                    && self.is_made(dir, &name, quiet.as_ref(), false)
                {
                    exchange()?;
                    back = self.is_made(dir, &part, quiet.as_ref(), quiet.is_some());
                    // (Edited just then, it has its name again.)
                    if back { unlink(dir, &part, false)? } else { exchange()? }
                }
                if !back {
                    match rename(dir.as_raw_fd(), &part, &name, libc::RENAME_NOREPLACE) {
                        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => beside(dir, &self.name, |to| trash::rename(dir, &part, dir, to))?,
                        done => done?,
                    }
                }
                *done = true;
            }
        }
        Ok(())
    }

    /// The place kept in the Trash for the old file.
    fn place(&self) -> trash::Place {
        trash::Place { slot: OsStr::from_bytes(&self.slot).to_owned(), record: self.record, item: Ident { dev: self.old.dev, ino: self.old.ino } }
    }

    /// That neither of the two files has the upload's name after [`Self::undo`], or why that can't
    /// be said: one moved away as it was looked for can be back since.
    fn is_undone(&self, dest: &Found) -> io::Result<()> {
        let part = name_c(self.stage.name.as_bytes())?;
        let left = staging_name(self.stage.name.as_bytes()) && lookup(&dest.fd, &part)?.is_some_and(|st| [self.stage.identity, self.old].contains(&Identity::of(st)));
        if left { Err(io::Error::other("a file of an upload’s Replace has the upload’s hidden name again")) } else { Ok(()) }
    }

    /// Whether what has the name `name` in folder `dir` (held) is the new file as the upload
    /// made it, held (`quiet`) where its disk can: read for that, unless it was `read` since it
    /// was held.
    fn is_made(&self, dir: &OwnedFd, name: &CStr, quiet: Option<&Quiet>, read: bool) -> bool {
        let made = || lookup(dir, name).ok().flatten().filter(|st| Identity::of(*st) == self.stage.identity && stamp(st)[..3] == self.made).map(|st| was(&st));
        let first = made();
        first.is_some() && (read || reads_as(dir, name, &self.sha256)) && made() == first && quiet.is_none_or(Quiet::unbroken)
    }
}

struct Recovery {
    path: PathBuf,
    file: Locked,
    /// Where its whole lines end, where part of another is after them.
    torn: Cell<Option<u64>>,
    /// The disk of the folder it is of, as its first line has it and as it is now.
    disk: (u64, u64),
    /// What its [`Line::Emptied`] say.
    emptied: RefCell<Emptied>,
    /// The folders opened up that couldn't have their own mode again, by their paths: the record
    /// stays, to say which.
    unshut: RefCell<Vec<Vec<u8>>>,
    /// Those that have it again, whose lines say otherwise.
    closed: RefCell<Vec<Vec<u8>>>,
    /// Something that stays was given a name or its mode here, since that was last written to the
    /// disk: it is there before the record goes.
    changed: Cell<bool>,
    /// Something was taken out of its folder here and has gone.
    went: Cell<bool>,
    /// Its own name is on the disk.
    listed: Cell<bool>,
}

fn record_dir(engine: &ArmadaEngine) -> io::Result<PathBuf> {
    let path = engine.state_dir.join(RECOVERY_DIR);
    match fs::DirBuilder::new().mode(0o700).create(&path) {
        Ok(()) => {}
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists && fs::symlink_metadata(&path)?.is_dir() => {}
        Err(e) => return Err(e),
    }
    Ok(path)
}

impl Recovery {
    fn start(engine: &ArmadaEngine, dest: &Found) -> io::Result<Self> {
        let path = record_dir(engine)?.join(format!("{}.{RECORD}", new_id()));
        let file = OpenOptions::new().append(true).create_new(true).mode(0o600).open(&path)?;
        let record = Recorded { dest: dest.parts.iter().map(|s| s.as_bytes()).collect::<Vec<_>>().join(&b'/'), identity: Identity::of(dest.st) };
        let locked = Locked::new(file).and_then(|file| {
            // A sweep can take the lock before a newly created record's
            // writer. Never stage through a descriptor it already unlinked.
            if stat_of(file.as_raw_fd())?.st_nlink == 0 {
                return Err(io::ErrorKind::NotFound.into());
            }
            write_record(&mut &*file, &record).map(|()| file)
        });
        if locked.is_err() {
            let _ = fs::remove_file(&path);
        }
        Ok(Self::of(path, locked?, (dest.st.st_dev, dest.st.st_dev)))
    }

    /// The one in `file`, with nothing done yet.
    fn of(path: PathBuf, file: Locked, disk: (u64, u64)) -> Self {
        Self {
            path,
            file,
            disk,
            torn: Cell::default(),
            emptied: RefCell::default(),
            unshut: RefCell::default(),
            closed: RefCell::default(),
            changed: Cell::default(),
            went: Cell::default(),
            listed: Cell::default(),
        }
    }

    /// All of it on the disk, its name in its folder and that one's too: nothing is done that only
    /// it says how to undo before.
    fn through(&self) -> io::Result<()> {
        self.file.sync_all()?;
        if !self.listed.get() {
            for dir in self.path.ancestors().skip(1).take(2) {
                let dir = File::open(dir)?;
                before(DiskCall::Sync, &dir, c"")?;
                dir.sync_all()?;
            }
            self.listed.set(true);
        }
        Ok(())
    }

    /// What is done and on the disk of what its lines say is left to do is said so, as it stays:
    /// done once more later it could be over the person's own change. (Where that can't be written
    /// it is.) So is a line that never was so.
    fn retire(&self) {
        if let Err(error) = self.take_back(None) {
            return tracing::warn!(%error, "a line of a record that isn’t so is in it still");
        }
        if self.changed.get() {
            return;
        }
        let (closed, unshut) = (self.closed.take(), self.unshut.borrow());
        let mut done = closed.into_iter().filter(|path| !unshut.contains(path)).peekable();
        if done.peek().is_some()
            && let Err(error) = done.try_for_each(|closed| self.append(&Line::Closed { closed }, false)).and_then(|()| self.file.sync_data())
        {
            tracing::warn!(%error, "a folder that has its own mode again is given it once more");
        }
    }

    /// `line` written after the others, all of it or none (part of one would be read as the
    /// next one's start), and on the disk now where it has to be (`through`). While part of an
    /// earlier one can't be taken back, no more is written.
    fn append(&self, line: &impl Serialize, through: bool) -> io::Result<()> {
        self.take_back(None)?;
        let whole = self.file.metadata()?.len();
        let written = before(DiskCall::Write, &*self.file, c"").and_then(|()| write_record(&mut &*self.file, line)).and_then(|()| if through { self.file.sync_data() } else { Ok(()) });
        written.inspect_err(|_| drop(self.take_back(Some(whole))))
    }

    /// What is after its first `whole` bytes taken out again, on the disk, or what an earlier failure
    /// to do that left. Where that can't be cut off it is crossed out: the next
    /// to read it can be the daemon started again.
    fn take_back(&self, whole: Option<u64>) -> io::Result<()> {
        let Some(whole) = whole.or(self.torn.get()) else { return Ok(()) };
        self.torn.set(Some(whole));
        match before(DiskCall::Cut, &*self.file, c"").and_then(|()| self.file.set_len(whole)) {
            Ok(()) => before(DiskCall::Sync, &*self.file, c"").and_then(|()| self.file.sync_data())?,
            Err(_) => self.cross_out(whole)?,
        }
        self.torn.set(None);
        Ok(())
    }

    /// Each line after its first `whole` bytes crossed out ([`says_nothing`]), on the disk: by one byte,
    /// so whatever ends this leaves each as it was or crossed out.
    fn cross_out(&self, whole: u64) -> io::Result<()> {
        // (Not through `file`, which writes at its end only.)
        let file = OpenOptions::new().read(true).write(true).open(held_path(self.file.as_raw_fd()))?;
        let mut left = vec![0; usize::try_from(file.metadata()?.len().saturating_sub(whole)).map_err(io::Error::other)?];
        file.read_exact_at(&mut left, whole)?;
        let mut at = whole;
        for line in left.split_inclusive(|&b| b == b'\n') {
            file.write_all_at(CROSSED, at)?;
            at += line.len() as u64;
        }
        // (Part of one ends as a line does, for the next to be one.)
        if left.last().is_some_and(|&b| b != b'\n') {
            file.write_all_at(b"\n", at - 1)?;
        }
        file.sync_data()
    }

    fn add(&mut self, stage: &StageName) -> io::Result<()> {
        self.append(stage, false)
    }

    fn keep(&mut self, stage: &StageName) -> io::Result<()> {
        self.append(&Line::Kept { kept: stage.clone() }, false)
    }

    /// What is in folder `path` (from the folder this is of) is about to be taken out of it.
    /// (Not written through: where the power goes first, what was taken out is put beside it.)
    fn emptied(&self, path: Vec<u8>, identity: Identity) -> io::Result<()> {
        self.append(&Line::Emptied { emptied: EmptiedFolder { path: path.clone(), identity } }, false)?;
        self.emptied.borrow_mut().insert(path, identity);
        Ok(())
    }

    /// Folder `own`, at `path` (from the folder this is of), one its owner can't change, opened up
    /// to be emptied ([`Self::widen`]).
    fn open_up(&self, path: Vec<u8>, own: &OwnFolder) -> io::Result<bool> {
        self.widen(path, None, own, 0o700).map(|noted| noted.is_some())
    }

    /// Folder `own`, at `path` (from the folder this is of) or, as it goes there, still at `held`,
    /// opened up by `bits` ([`OwnFolder::widen`]) once its own mode is written down, on the disk: how
    /// long this was before that, or none where it wasn't opened. One given another mode meanwhile
    /// keeps that, and nothing here says otherwise.
    fn widen(&self, path: Vec<u8>, held: Option<Vec<u8>>, own: &OwnFolder, bits: u32) -> io::Result<Option<u64>> {
        self.take_back(None)?;
        let whole = self.file.metadata()?.len();
        self.opened(path, held, own, bits)?;
        let opened = own.widen(bits);
        if !matches!(opened, Ok(true)) {
            self.take_back(Some(whole))?;
        }
        opened.map(|opened| opened.then_some(whole))
    }

    /// The modes of folder `own`, at `path` or `held`, its own and what `bits` open it up to, written
    /// down on the disk.
    fn opened(&self, path: Vec<u8>, held: Option<Vec<u8>>, own: &OwnFolder, bits: u32) -> io::Result<()> {
        let (dev, ino) = kept::id_of(&own.stat()?);
        let identity = Identity { dev: if dev == self.disk.1 { self.disk.0 } else { dev }, ino, kind: libc::S_IFDIR };
        self.append(&Line::Opened { opened: Opened { path, held, identity, opened: own.opens_to(bits)?, mode: own.mode() } }, true)
    }

    /// Folder `own`, at `path`, `name` of folder `dir` (held), given its own mode again where
    /// [`Self::open_up`] opened it, or why it couldn't be. One that leads to another that couldn't
    /// be stays open, for that one to be reached by.
    fn shut(&self, path: &[u8], own: &OwnFolder, (dir, name): (&OwnedFd, &CStr)) -> io::Result<()> {
        if self.leads_to_unshut(path) || !own.is_opened() {
            return Ok(());
        }
        self.changed.set(true);
        let shut = shut(own, dir, name);
        let of = if shut.is_ok() { &self.closed } else { &self.unshut };
        of.borrow_mut().push(path.to_vec());
        shut
    }

    /// Item `from` moved to `to` (each a name in a folder held, and its path from the folder this is
    /// of), as [`trash::rename`] does, a folder opened up for that only once its own mode is written
    /// down ([`Self::widen`]), which is so until it has that again. One that couldn't is there all the
    /// same, and has it from the next start. One that didn't move is given it once more at once.
    fn rename(&self, (from_dir, from, held): (&OwnedFd, &CStr, &[u8]), (to_dir, to, path): (&OwnedFd, &CStr, &[u8])) -> io::Result<()> {
        self.changed.set(true);
        let (noted, is_shut) = (Cell::new(None), Cell::new(false));
        let widen = |own: &OwnFolder| {
            noted.set(self.widen(path.to_vec(), Some(held.to_vec()), own, TO_MOVE)?);
            Ok(noted.get().is_some())
        };
        let shut_again = |own: &OwnFolder| {
            shut(own, from_dir, from)?;
            is_shut.set(true);
            // (Its owner can give it another from here on.)
            if let Some(Err(error)) = noted.get().map(|whole| mode_written(own, to_dir).and_then(|()| self.take_back(Some(whole)))) {
                tracing::warn!(%error, "a folder’s own mode is written down still, though it has that again");
                self.closed.borrow_mut().push(path.to_vec());
            }
            Ok(())
        };
        let unshut = match trash::moving((from_dir, from), || trash::renamed((from_dir, from), (to_dir, to)), widen, shut_again) {
            Ok(moved) => return moved,
            Err(unshut) => unshut,
        };
        let done = if unshut.moved.is_ok() { Err(unshut.error) } else { unshut.undone((to_dir.as_raw_fd(), to), || Err(io::ErrorKind::Other.into()), shut_again) };
        if !is_shut.get() {
            self.unshut.borrow_mut().push(path.to_vec());
        }
        done
    }

    /// Whether a folder in the one at `path` hasn't its own mode again.
    fn leads_to_unshut(&self, path: &[u8]) -> bool {
        self.unshut.borrow().iter().any(|unshut| unshut.strip_prefix(path).is_some_and(|below| below.starts_with(b"/")))
    }
}

/// The next whole line of a record: false at its end, or where a daemon ended as it wrote one.
fn next_line(from: &mut impl BufRead, line: &mut Vec<u8>) -> io::Result<bool> {
    line.clear();
    from.take(MAX_LINE + 1).read_until(b'\n', line)?;
    if line.len() as u64 > MAX_LINE { Err(io::ErrorKind::InvalidData.into()) } else { Ok(line.ends_with(b"\n")) }
}

/// Over the first byte of a line of a record that isn't so.
const CROSSED: &[u8] = b"x";

/// Whether a line of a record was crossed out ([`Recovery::cross_out`]).
fn says_nothing(line: &[u8]) -> bool {
    line.starts_with(CROSSED) || line == b"\n"
}

fn write_record(out: &mut impl Write, value: &impl Serialize) -> io::Result<()> {
    let mut line = serde_json::to_vec(value)?;
    line.push(b'\n');
    out.write_all(&line)
}

/// Visit the daemon's upload records on startup and before another upload.
/// The lock excludes every live batch, including one served by the previous
/// daemon during an upgrade. Never search the account's home for temp names.
pub(crate) fn recover(engine: &ArmadaEngine) {
    let Ok(home) = Home::open(&engine.home_dir) else { return };
    trash::recover(&home);
    let Ok(directory) = super::super::runs::HeldDir::open(&engine.state_dir.join(RECOVERY_DIR)) else { return };
    let Ok(records) = fs::read_dir(held_path(directory.0.as_raw_fd())) else { return };
    for entry in records.flatten() {
        let path = entry.path();
        if !path.extension().is_some_and(|kind| kind == RECORD || kind == OLD_RECORD) || !entry.file_type().is_ok_and(|kind| kind.is_file()) {
            continue;
        }
        if let Err(error) = recover_one(&home, &path) {
            tracing::warn!(%error, "couldn’t recover a File Manager upload");
        }
    }
}

fn recover_one(home: &Home, path: &Path) -> io::Result<()> {
    let file = OpenOptions::new().read(true).append(true).custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK).open(path)?;
    if !file.metadata()?.is_file() {
        return Ok(());
    }
    let Ok(file) = Locked::new(file) else { return Ok(()) };
    let mut from = BufReader::new(&*file);
    let mut line = Vec::new();
    if next_line(&mut from, &mut line)? {
        let record: Recorded = serde_json::from_slice(&line)?;
        // (Not there to look in now: a disk not mounted yet, a folder that can't be opened.
        // The record stays for a later pass: it alone says where a file hidden there goes.)
        let Some(dest) = home.find_bytes(&record.dest, false).ok().filter(|dest| dest.is_folder() && Identity::of(dest.st) == record.identity.on(&record, dest)) else { return Ok(()) };
        let (mut stages, mut kept, mut opened, mut emptied, mut whole) = (Vec::new(), Vec::new(), Vec::new(), Emptied::new(), line.len() as u64);
        let (mut put_back, mut met, mut exchanges) = (false, dest.st.st_dev == record.identity.dev, Vec::new());
        // (Each thing is tried, whatever becomes of the others. With one not done the record
        // stays, and all of it is tried again.)
        let mut all = Ok(());
        let mut on_disk = |mut stage: StageName, of: &mut Vec<StageName>| -> io::Result<()> {
            stage.identity = stage.identity.on(&record, &dest);
            let (name, identity) = (name_c(stage.name.as_bytes())?, stage.identity);
            of.push(stage);
            met |= same_at(&dest.fd, &name, identity)?;
            Ok(())
        };
        while next_line(&mut from, &mut line)? {
            whole += line.len() as u64;
            if says_nothing(&line) {
                continue;
            }
            // All complete records survive a daemon dying while
            // appending its last (still empty) temporary item.
            match serde_json::from_slice(&line)? {
                Line::Exchange { mut exchange } => {
                    exchange.old = exchange.old.on(&record, &dest);
                    exchange.stage.identity = exchange.stage.identity.on(&record, &dest);
                    if exchange.record.dev == record.identity.dev {
                        exchange.record.dev = dest.st.st_dev;
                    }
                    all = all.and(exchange.undo(&dest, &mut put_back));
                    exchanges.push(exchange);
                }
                Line::Kept { kept: stage } => all = all.and(on_disk(stage, &mut kept)),
                Line::Opened { opened: mut folder } => {
                    folder.identity = folder.identity.on(&record, &dest);
                    opened.push(folder);
                }
                Line::Closed { closed } => opened.retain(|folder: &Opened| folder.path != closed),
                Line::Emptied { emptied: folder } => drop(emptied.insert(folder.path, folder.identity.on(&record, &dest))),
                Line::Stage(stage) => all = all.and(on_disk(stage, &mut stages)),
            }
        }
        // (The places kept in the Trash, which can be on another disk: also where only their records are
        // left there, and once whatever has items out of it has ended.)
        if !exchanges.is_empty() {
            let trash = Trash::left(home, |name| name == "info").map_err(|why| io::Error::other(why.words));
            all = all.and(trash.and_then(|trash| trash.map_or(Ok(()), |trash| trash.drop_records(&exchanges.iter().map(Exchange::place).collect::<Vec<_>>()))));
        }
        // (Another disk's folder, which has none of it, or can't say: nothing in that is changed.)
        if !met && !put_back {
            return all;
        }
        // (Part of a line is where a daemon ended as it wrote one.)
        let torn = Cell::new((!line.is_empty()).then_some(whole));
        drop(from);
        let written = Recovery { torn, emptied: RefCell::new(emptied), changed: Cell::new(true), ..Recovery::of(path.to_owned(), file, (record.identity.dev, dest.st.st_dev)) };
        // (One opened up to be moved out of such a folder can be in it still: it goes on from there as
        // it was, and all in that folder waits where it can't.)
        let mut waits = Vec::new();
        for (folder, held) in opened.iter().filter_map(|folder| Some((folder, folder.held.as_ref()?))) {
            match folder.shut(held, &dest) {
                // (It has its own mode from here on, also where it can't be brought out now.)
                Ok(done) => written.closed.borrow_mut().extend(done.then(|| folder.path.clone())),
                Err(e) => {
                    waits.extend(held.split(|&b| b == b'/').next());
                    all = all.and(Err(e));
                }
            }
        }
        for stage in kept.iter().filter(|stage| !waits.contains(&stage.name.as_bytes())) {
            all = all.and(bring_out(&dest, stage, &written));
        }
        // (One made to be removed, and kept since, has given back what was in it. A Replace's was
        // removed as that was undone, where it was the upload's still: what has its name since is
        // one of two files, either of which can be the person's.)
        for stage in stages.iter().filter(|stage| !exchanges.iter().map(|exchange| &exchange.stage).chain(&kept).any(|other| other.name == stage.name)) {
            all = all.and(remove_stage(&dest, stage));
        }
        // (The deepest first: each is reached through those above it, opened up before it, which
        // stay so where it can't be shut.)
        for folder in opened.iter().rev() {
            if written.leads_to_unshut(&folder.path) {
                continue;
            }
            match folder.shut(&folder.path, &dest) {
                Ok(done) => {
                    put_back |= done;
                    written.closed.borrow_mut().extend(done.then(|| folder.path.clone()));
                }
                Err(e) => {
                    written.unshut.borrow_mut().push(folder.path.clone());
                    all = all.and(Err(e));
                }
            }
        }
        // (A file given its name again has it on the disk before the record goes, also where an
        // earlier start gave it that and couldn't have it written.)
        let on_disk = if put_back || !(kept.is_empty() && exchanges.is_empty()) { on_its_disk(&dest) } else { Ok(()) };
        written.changed.set(on_disk.is_err());
        all = all.and(on_disk);
        // (Looked for once that is done, which can take long.)
        for exchange in &exchanges {
            all = all.and(exchange.is_undone(&dest));
        }
        // (Last, as they tell this disk from another where there is more to do.)
        if all.is_ok() {
            all = kept.iter().try_for_each(|stage| remove_empty(&dest, stage));
        }
        all.inspect_err(|_| written.retire())?;
    }
    fs::remove_file(path)
}

#[cfg(test)]
pub(super) mod tests {
    use std::net::Shutdown;
    use std::os::unix::fs::{MetadataExt, symlink};
    use std::sync::Arc;
    use std::time::Duration;

    use olo_armada_proto::{
        Principal,
        files::{FileAsk, FileHeader},
    };
    use olo_files::trash::{Folders, hold_folders};
    use sha2::{Digest, Sha256};

    use super::super::{create_at, disk_calls};
    use super::*;
    use crate::engine::files::tests::{add, agent, names};

    const HANG_GUARD: Duration = Duration::from_secs(60);
    const INBOX: &str = "Inbox";

    struct Client {
        to: UnixStream,
        from: BufReader<UnixStream>,
    }

    impl Client {
        fn connect(engine: &Arc<ArmadaEngine>, principal: Principal, dir: &str) -> (Self, FileAnswer) {
            let (app, daemon) = UnixStream::pair().unwrap();
            app.set_read_timeout(Some(HANG_GUARD)).unwrap();
            app.set_write_timeout(Some(HANG_GUARD)).unwrap();
            let engine = engine.clone();
            std::thread::spawn(move || {
                let people = principal == Principal::Operator;
                crate::endpoints::serve_rpc(&engine, daemon, principal, people);
            });
            let mut to = app.try_clone().unwrap();
            let ask = FileHeader { ask: FileAsk::HomePut { dir: dir.into() }, user: None };
            writeln!(to, "{} {}", files::FILES_HEADER, serde_json::to_string(&ask).unwrap()).unwrap();
            let mut from = BufReader::new(app);
            let first = frame(&mut from).unwrap();
            (Self { to, from }, first)
        }

        fn start(engine: &Arc<ArmadaEngine>) -> Self {
            let (client, answer) = Self::connect(engine, Principal::Operator, INBOX);
            assert!(answer.ok, "{answer:?}");
            client
        }

        fn ask(&mut self, ask: wire::Ask) {
            serde_json::to_writer(&mut self.to, &ask).unwrap();
            self.to.write_all(b"\n").unwrap();
        }

        fn reply(&mut self) -> wire::Reply {
            frame(&mut self.from).unwrap()
        }

        fn manifest(&mut self, entries: Vec<wire::Entry>) -> Vec<(usize, bool)> {
            for entry in entries {
                self.ask(wire::Ask::Entry(entry));
            }
            self.ask(wire::Ask::EndManifest);
            let mut conflicts = Vec::new();
            loop {
                match self.reply() {
                    wire::Reply::Conflict { root, replaceable } => conflicts.push((root, replaceable)),
                    wire::Reply::EndConflicts => return conflicts,
                    other => panic!("expected conflicts, got {other:?}"),
                }
            }
        }

        fn choice(&mut self, choice: wire::Choice) {
            self.ask(wire::Ask::Choice { choice });
        }

        fn ready(&mut self) -> Vec<Vec<u8>> {
            let mut names = Vec::new();
            loop {
                match self.reply() {
                    wire::Reply::Take { name, .. } => names.push(name),
                    wire::Reply::Ready => return names,
                    other => panic!("expected ready, got {other:?}"),
                }
            }
        }

        fn file(&mut self, bytes: &[u8]) {
            self.to.write_all(bytes).unwrap();
            self.ask(wire::Ask::Digest { sha256: files::digest_hex(&Sha256::digest(bytes)) });
        }

        fn prepared(&mut self) {
            assert!(matches!(self.reply(), wire::Reply::Prepared));
        }

        fn taken(&mut self) {
            writeln!(self.to, "{}", files::TAKEN).unwrap();
        }

        fn eof(self) {
            let _ = self.close();
        }

        fn close(mut self) -> Vec<u8> {
            self.to.shutdown(Shutdown::Write).unwrap();
            let mut replied = Vec::new();
            self.from.read_to_end(&mut replied).unwrap();
            replied
        }
    }

    fn fixture() -> (Arc<ArmadaEngine>, crate::engine::tests::TestDir) {
        let dir = crate::engine::tests::short_test_dir("up");
        (engine_in(&dir), dir)
    }

    fn engine_in(dir: &Path) -> Arc<ArmadaEngine> {
        let run = dir.join("r");
        fs::DirBuilder::new().mode(0o700).recursive(true).create(&run).unwrap();
        fs::create_dir_all(dir.join("home").join(INBOX)).unwrap();
        let engine = ArmadaEngine::open_in(dir.join("state"), dir.join("d.sock"), dir.join("home"), "dana".into(), run).unwrap();
        engine.db.upsert_tree(&serde_json::from_value(serde_json::json!({ "tree_id": "t", "name": "Work", "root_cwd": "/srv/t" })).unwrap()).unwrap();
        engine
    }

    /// File `path` written to in place, and its time put back.
    pub(in super::super) fn edit_in_place(path: &Path, text: &str) {
        let mut file = OpenOptions::new().write(true).open(path).unwrap();
        let modified = file.metadata().unwrap().modified().unwrap();
        file.write_all(text.as_bytes()).unwrap();
        file.set_modified(modified).unwrap();
    }

    /// How many files under `dir` this process has open to write to.
    pub(in super::super) fn being_written(dir: &Path) -> usize {
        let written = |entry: &fs::DirEntry| {
            let number = entry.file_name();
            let info = fs::read_to_string(Path::new("/proc/self/fdinfo").join(&number)).unwrap_or_default();
            let flags = info.lines().find_map(|line| i32::from_str_radix(line.strip_prefix("flags:")?.trim(), 8).ok());
            fs::read_link(entry.path()).is_ok_and(|to| to.starts_with(dir)) && flags.is_some_and(|flags| flags & libc::O_ACCMODE != libc::O_RDONLY)
        };
        fs::read_dir("/proc/self/fd").unwrap().flatten().filter(written).count()
    }

    /// Hold a program between fork and exec, with the daemon's files still open.
    pub(in super::super) fn being_started() -> (impl Drop + Send, std::thread::JoinHandle<io::Result<std::process::ExitStatus>>) {
        use std::os::unix::process::CommandExt as _;
        struct Hold(UnixStream);
        impl Drop for Hold {
            fn drop(&mut self) {
                // The child inherited this end too. Closing our copy alone would leave it waiting.
                let _ = self.0.shutdown(Shutdown::Write);
            }
        }
        let (ready, gate) = UnixStream::pair().unwrap();
        ready.set_read_timeout(Some(HANG_GUARD)).unwrap();
        gate.set_read_timeout(Some(HANG_GUARD)).unwrap();
        let mut hold = Hold(ready);
        let starting = std::thread::spawn(move || {
            let mut program = olo_armada_proto::fds::command("/bin/true");
            // SAFETY: the child uses only read and write on the captured socket and a stack byte.
            unsafe {
                program.pre_exec(move || {
                    let fd = gate.as_raw_fd();
                    let mut byte = [1u8];
                    if libc::write(fd, byte.as_ptr().cast(), 1) != 1 || libc::read(fd, byte.as_mut_ptr().cast(), 1) != 0 {
                        return Err(io::Error::last_os_error());
                    }
                    Ok(())
                });
            }
            program.status()
        });
        hold.0.read_exact(&mut [0]).expect("the child reached the pre-exec hold");
        (hold, starting)
    }

    /// Tracker's Empty Trash of a Trash, in the midst of it: its turn, and what was in the Trash in a
    /// folder of its own.
    pub(in super::super) struct Emptying {
        _turn: kept::Locked,
        stage: PathBuf,
        /// The folders among that: listed, and open to have what is in them removed.
        open: Vec<File>,
    }

    impl Emptying {
        /// None while Tracker would wait.
        pub(in super::super) fn begins(trash: &Path) -> Option<Emptying> {
            let turn = kept::Locked::new(File::open(trash).unwrap()).ok()?;
            let _held = hold_folders(&File::open(trash).unwrap(), Folders::Change, &mut || Err(io::ErrorKind::WouldBlock.into())).ok()?;
            let stage = trash.join(".emptying");
            fs::create_dir(&stage).unwrap();
            for folder in ["files", "info"] {
                fs::rename(trash.join(folder), stage.join(folder)).unwrap();
                fs::create_dir(trash.join(folder)).unwrap();
            }
            let folders = fs::read_dir(stage.join("files")).unwrap().flatten().filter(|item| item.path().is_dir());
            Some(Emptying { _turn: turn, open: folders.map(|item| File::open(item.path()).unwrap()).collect(), stage })
        }

        /// What it took is removed: what is in the folders by what it has open, wherever they are.
        pub(in super::super) fn ends(self) {
            for folder in &self.open {
                let there = PathBuf::from(format!("/proc/self/fd/{}", folder.as_raw_fd()));
                fs::read_dir(there).unwrap().flatten().for_each(|item| fs::remove_file(item.path()).unwrap());
            }
            fs::remove_dir_all(&self.stage).unwrap();
        }
    }

    fn file(root: usize, path: impl AsRef<[u8]>, bytes: &[u8]) -> wire::Entry {
        wire::Entry { root, path: path.as_ref().to_vec(), kind: wire::Kind::File { size: bytes.len() as u64, executable: 0 } }
    }

    fn folder(root: usize, path: &[u8]) -> wire::Entry {
        wire::Entry { root, path: path.to_vec(), kind: wire::Kind::Folder }
    }

    #[test]
    fn upload_refuses_a_destination_through_a_link_out_of_home() {
        let (engine, dir) = fixture();
        let outside = dir.join("outside");
        fs::create_dir(&outside).unwrap();
        symlink(&outside, engine.home_dir.join("out")).unwrap();
        let (client, answer) = Client::connect(&engine, Principal::Operator, "out");
        assert_eq!(answer.code.as_deref(), Some("outside_home"));
        client.eof();
        assert!(names(&outside).is_empty());
    }

    #[test]
    fn upload_refuses_an_agents_socket() {
        let (engine, _dir) = fixture();
        add(&engine, "lead", None);
        let (client, answer) = Client::connect(&engine, agent(&engine, "lead"), INBOX);
        assert!(!answer.ok, "{answer:?}");
        assert!(answer.why().contains("is an agent"));
        client.eof();
        assert!(names(&engine.home_dir.join(INBOX)).is_empty());
    }

    #[test]
    fn upload_stages_only_after_a_choice_and_obeys_all_four_answers() {
        use wire::Choice::{KeepBoth, Replace, Skip, Stop};
        for choice in [None, Some(Stop), Some(Skip), Some(KeepBoth), Some(Replace)] {
            let (engine, _dir) = fixture();
            let home = &engine.home_dir.join(INBOX);
            fs::write(home.join("notes.txt"), b"original").unwrap();
            fs::create_dir(home.join("folder")).unwrap();
            fs::write(home.join("folder/kept.txt"), b"kept").unwrap();
            let mut host = Client::start(&engine);
            assert_eq!(host.manifest(vec![file(0, "notes.txt", b"new"), file(1, "folder", b"new"), file(2, "fresh", b"new")]), vec![(0, true), (1, false)]);
            assert_eq!(names(home), ["folder", "notes.txt"]);
            if let Some(choice) = choice {
                host.choice(choice);
                if choice != Stop {
                    let kept = host.ready();
                    let expected: &[&[u8]] = match choice {
                        Skip => &[b"fresh"],
                        KeepBoth => &[b"notes 2.txt", b"folder 2", b"fresh"],
                        Replace => &[b"notes.txt", b"fresh"],
                        Stop => unreachable!(),
                    };
                    assert_eq!(kept, expected);
                    for _ in kept {
                        host.file(b"new");
                    }
                    host.prepared();
                    assert_eq!(fs::read(home.join("notes.txt")).unwrap(), b"original");
                    host.taken();
                    assert!(matches!(host.reply(), wire::Reply::Committed));
                }
            }
            let replies = host.close();
            if choice == Some(Stop) {
                assert!(replies.is_empty(), "Stop is answered by closing the stream");
            }
            let expected = match choice {
                Some(KeepBoth) => vec!["folder", "folder 2", "fresh", "notes 2.txt", "notes.txt"],
                Some(Skip | Replace) => vec!["folder", "fresh", "notes.txt"],
                _ => vec!["folder", "notes.txt"],
            };
            assert_eq!(names(home), expected);
            assert_eq!(fs::read(home.join("folder/kept.txt")).unwrap(), b"kept");
            let expected: &[u8] = if choice == Some(Replace) { b"new" } else { b"original" };
            assert_eq!(fs::read(home.join("notes.txt")).unwrap(), expected);
            // (What Replace replaced is in the host's Trash, with the record of where it was.)
            let trash = engine.home_dir.join(".local/share/Trash");
            let kept = fs::read(trash.join("files/notes.txt")).ok();
            let record = fs::read_to_string(trash.join("info/notes.txt.trashinfo")).unwrap_or_default();
            if choice == Some(Replace) {
                assert_eq!(kept.as_deref(), Some(b"original".as_slice()), "the file replaced wasn’t kept in the Trash");
                assert!(record.contains(&format!("Path={}\n", home.join("notes.txt").display())), "{record}");
            } else {
                assert_eq!(kept, None);
            }
        }
        // (A Trash that can't be used: nothing is replaced, and why is said.)
        let (engine, _dir) = fixture();
        let home = &engine.home_dir.join(INBOX);
        fs::write(home.join("notes.txt"), b"original").unwrap();
        fs::create_dir_all(engine.home_dir.join(".local/share")).unwrap();
        symlink("Trash", engine.home_dir.join(".local/share/Trash")).unwrap();
        let mut host = Client::start(&engine);
        host.manifest(vec![file(0, "notes.txt", b"new")]);
        host.choice(Replace);
        host.ready();
        host.file(b"new");
        host.prepared();
        host.taken();
        let wire::Reply::Refused { error, .. } = host.reply() else { panic!("replaced with no Trash to keep it in") };
        assert_eq!(error, "Nothing was replaced, because the host’s Trash can’t be used. The Trash on this host can’t be opened: ~/.local/share/Trash leads through links that go round in a loop.");
        assert_eq!(fs::read(home.join("notes.txt")).unwrap(), b"original");
    }

    #[test]
    fn upload_stop_removes_the_whole_staged_batch() {
        let (engine, _dir) = fixture();
        let mut host = Client::start(&engine);
        assert!(host.manifest(vec![file(0, "first", b"one"), file(1, "second", b"two")]).is_empty());
        host.choice(wire::Choice::Skip);
        assert_eq!(host.ready().len(), 2);
        host.file(b"one");
        host.file(b"two");
        host.prepared();
        assert!(names(&engine.home_dir.join(INBOX)).iter().all(|name| staging_name(name.as_bytes())));
        host.eof();
        assert!(names(&engine.home_dir.join(INBOX)).is_empty());
    }

    #[test]
    fn upload_bad_digest_removes_files_staged_before_it_too() {
        let (engine, _dir) = fixture();
        let mut host = Client::start(&engine);
        assert!(host.manifest(vec![file(0, "first", b"one"), file(1, "second", b"two")]).is_empty());
        host.choice(wire::Choice::Skip);
        assert_eq!(host.ready().len(), 2);
        host.file(b"one");
        host.to.write_all(b"two").unwrap();
        host.ask(wire::Ask::Digest { sha256: files::digest_hex(&Sha256::digest(b"bad")) });
        assert!(matches!(host.reply(), wire::Reply::Refused { code, .. } if code == "bad_digest"));
        host.eof();
        assert!(names(&engine.home_dir.join(INBOX)).is_empty());
    }

    #[test]
    fn upload_publishes_a_whole_folder_with_empty_folders_and_raw_names() {
        let (engine, _dir) = fixture();
        let mut host = Client::start(&engine);
        let mut script = file(0, "tree/script", b"hi");
        script.kind = wire::Kind::File { size: 2, executable: 0o100 };
        assert!(host.manifest(vec![folder(0, b"tree"), folder(0, b"tree/empty"), script, file(0, b"tree/byte\xff", b"raw")]).is_empty());
        host.choice(wire::Choice::Skip);
        assert_eq!(host.ready(), [b"tree"]);
        host.file(b"hi");
        host.file(b"raw");
        host.prepared();
        let root = engine.home_dir.join(INBOX).join("tree");
        assert!(!root.exists());
        host.taken();
        assert!(matches!(host.reply(), wire::Reply::Committed));
        host.eof();
        assert_eq!(names(&engine.home_dir.join(INBOX)), ["tree"]);
        assert!(names(&root.join("empty")).is_empty());
        let script = root.join("script");
        assert_eq!(fs::read(&script).unwrap(), b"hi");
        assert_eq!(script.metadata().unwrap().mode() & 0o111, 0o100);
        let raw = root.join(OsStr::from_bytes(b"byte\xff"));
        assert_eq!(fs::read(&raw).unwrap(), b"raw");
        assert_eq!(raw.metadata().unwrap().mode() & 0o111, 0);
    }

    #[test]
    fn upload_rolls_back_the_first_replacement_if_the_second_root_cannot_publish() {
        let (engine, _dir) = fixture();
        let home = &engine.home_dir.join(INBOX);
        fs::write(home.join("a"), b"original").unwrap();
        let mut host = Client::start(&engine);
        assert_eq!(host.manifest(vec![file(0, "a", b"aa"), file(1, "b", b"bb")]), vec![(0, true)]);
        host.choice(wire::Choice::Replace);
        assert_eq!(host.ready(), [b"a", b"b"]);
        host.file(b"aa");
        host.file(b"bb");
        host.prepared();
        fs::write(home.join("b"), b"someone else").unwrap();
        host.taken();
        assert!(matches!(host.reply(), wire::Reply::Refused { code, .. } if code == "upload_publication"));
        host.eof();
        assert_eq!(names(home), ["a", "b"]);
        assert_eq!(fs::read(home.join("a")).unwrap(), b"original");
        assert_eq!(fs::read(home.join("b")).unwrap(), b"someone else");
    }

    /// A file whose replacement is taken away again has a name people see at the daemon's next start
    /// where the disk gives it none at once, another having its own by then. (Fault: what said where
    /// it was went as the upload ended, and it had the upload's hidden name for good.)
    #[test]
    fn upload_taken_back_brings_out_what_it_replaced_later() {
        let (engine, _dir) = fixture();
        let inbox = engine.home_dir.join(INBOX).canonicalize().unwrap();
        fs::write(inbox.join("a"), "original").unwrap();
        let mut host = Client::start(&engine);
        assert_eq!(host.manifest(vec![file(0, "a", b"aa"), file(1, "b", b"bb")]), vec![(0, true)]);
        host.choice(wire::Choice::Replace);
        host.ready();
        host.file(b"aa");
        host.file(b"bb");
        host.prepared();
        fs::write(inbox.join("b"), "someone else").unwrap();
        let taken = inbox.join("a");
        let watched = disk_calls::watch(&inbox, move |call, path| {
            if call == DiskCall::Unlink && path.ends_with("a") {
                fs::write(&taken, "another").unwrap();
            }
            let hidden = path.parent().is_some_and(|dir| dir.ends_with(INBOX)) && staging_name(path.file_name().unwrap().as_bytes());
            if call == DiskCall::Rename && hidden { Err(io::Error::from_raw_os_error(libc::EIO)) } else { Ok(()) }
        });
        host.taken();
        let said = host.reply();
        host.eof();
        drop(watched);
        assert!(matches!(&said, wire::Reply::Refused { code, .. } if code == "upload_rollback"), "{said:?}");
        recover(&engine);
        let there: Vec<_> = names(&inbox).into_iter().map(|name| fs::read_to_string(inbox.join(&name)).map(|text| format!("{name}: {text}")).unwrap()).collect();
        assert_eq!(there, ["a: another", "a 2: original", "b: someone else"], "{said:?}");
        assert_eq!((names(&engine.state_dir.join(RECOVERY_DIR)), names(&engine.home_dir.join(".local/share/Trash/info"))), (Vec::new(), Vec::new()));
    }

    /// An upload leaves no record in the Trash of a file that isn't there, where the place kept for
    /// what it replaced was taken by then and that had the next, whether the upload `stands` or is
    /// taken back: at once, or at a later start of the daemon where the disk doesn't let it go, or
    /// doesn't keep that it went. (Faults: only the first place kept was known, so the other's record
    /// stayed for good; and what says which records those are went before they had gone from the disk.)
    #[test]
    fn an_upload_leaves_no_place_in_the_trash_for_nothing() {
        let mut ends = Vec::new();
        for (stands, fails) in [(false, None), (false, Some(DiskCall::Unlink)), (false, Some(DiskCall::Sync)), (true, None), (true, Some(DiskCall::Unlink))] {
            let (engine, _dir) = fixture();
            let inbox = engine.home_dir.join(INBOX).canonicalize().unwrap();
            let trash = engine.home_dir.canonicalize().unwrap().join(".local/share/Trash");
            for name in ["a", "b"] {
                fs::write(inbox.join(name), "original").unwrap();
            }
            let mut host = Client::start(&engine);
            host.manifest(vec![file(0, "a", b"aa"), file(1, "b", b"bb")]);
            host.choice(wire::Choice::Replace);
            host.ready();
            host.file(b"aa");
            host.file(b"bb");
            host.prepared();
            let (taken, info, mut moved) = (trash.join("files/a"), trash.join("info"), 0);
            let watched = disk_calls::watch(&engine.home_dir, move |call, path| {
                // (To the Trash: first where `a`'s place is taken as it comes, then to the next, and
                // `b`'s not at all.)
                let to_trash = call == DiskCall::Rename && path.parent().is_some_and(|dir| dir.ends_with(INBOX)) && staging_name(path.file_name().unwrap().as_bytes());
                moved += usize::from(to_trash);
                if to_trash && moved == 1 {
                    fs::write(&taken, "another").unwrap();
                }
                let last = path.starts_with(&info) && moved >= if stands { 1 } else { 3 } && Some(call) == fails;
                if (to_trash && moved == 3 && !stands) || last { Err(io::Error::from_raw_os_error(libc::EIO)) } else { Ok(()) }
            });
            host.taken();
            let said = host.reply();
            host.eof();
            assert_eq!(matches!(&said, wire::Reply::Refused { .. }), !stands, "{said:?}");
            let records = || names(&engine.state_dir.join(RECOVERY_DIR)).len();
            let at_once = records();
            recover(&engine);
            let again = records();
            drop(watched);
            recover(&engine);
            let there = ["a", "b"].map(|name| fs::read_to_string(inbox.join(name)).unwrap_or_default());
            assert_eq!(there, if stands { ["aa", "bb"] } else { ["original"; 2] }, "{fails:?}: {said:?}");
            ends.push(((at_once, again, records()), names(&trash.join("files")), names(&trash.join("info"))));
        }
        let left = |left, stands| {
            let (files, info): (&[&str], &[&str]) = if stands { (&["a", "a 2", "b"], &["a 2.trashinfo", "b.trashinfo"]) } else { (&["a"], &[]) };
            ((left, left, 0), files.iter().map(|&name| name.to_owned()).collect::<Vec<_>>(), info.iter().map(|&name| name.to_owned()).collect::<Vec<_>>())
        };
        assert_eq!(ends, [left(0, false), left(1, false), left(1, false), left(0, true), left(1, true)]);
    }

    /// An upload that asks to replace `replaced` in the Inbox, all of it sent: what is left is to take it.
    fn replacing(engine: &Arc<ArmadaEngine>, replaced: &[&str]) -> Client {
        for name in replaced {
            fs::write(engine.home_dir.join(INBOX).join(name), "original").unwrap();
        }
        let mut host = Client::start(engine);
        host.manifest(replaced.iter().enumerate().map(|(at, name)| file(at, name, b"new")).collect());
        host.choice(wire::Choice::Replace);
        host.ready();
        replaced.iter().for_each(|_| host.file(b"new"));
        host.prepared();
        host
    }

    #[test]
    fn upload_rollback_leaves_a_changed_or_unverified_item_in_the_trash() {
        for edit in [true, false] {
            let (engine, _dir) = fixture();
            let mut host = replacing(&engine, &["notes"]);
            let home = engine.home_dir.canonicalize().unwrap();
            let trash = home.join(".local/share/Trash");
            let original = trash.join("files/notes");
            let record = trash.join("info/notes.trashinfo");
            let (old, receipt) = (original.clone(), record.clone());
            let mut failed = false;
            let watched = disk_calls::watch(&home, move |call, path| {
                if !failed && matches!(call, DiskCall::Sync | DiskCall::SyncDisk) && old.exists() {
                    failed = true;
                    if edit {
                        edit_in_place(&old, "modified");
                    }
                    return Err(io::Error::from_raw_os_error(libc::EIO));
                }
                if failed && !edit && call == DiskCall::Look && path == receipt {
                    return Err(io::Error::from_raw_os_error(libc::EIO));
                }
                Ok(())
            });
            host.taken();
            let said = host.reply();
            host.eof();
            drop(watched);
            assert!(matches!(&said, wire::Reply::Refused { code, .. } if code == "upload_rollback"), "{said:?}");
            recover(&engine);
            assert_eq!(fs::read(home.join(INBOX).join("notes")).unwrap(), b"new");
            assert_eq!(fs::read(original).unwrap(), if edit { b"modified" } else { b"original" });
            assert!(record.is_file());
        }
    }

    /// An upload isn't put in the host's Trash through a link to it, nor in one the folder it goes to
    /// has become while its files came: nothing there is replaced, and no file comes without a record.
    /// (Fault: only where the folder is was looked at, not what it is.)
    #[test]
    fn an_upload_never_goes_to_the_trash() {
        let (engine, _dir) = fixture();
        let trash = engine.home_dir.join(".local/share/Trash");
        fs::create_dir_all(trash.join("files")).unwrap();
        fs::create_dir(trash.join("info")).unwrap();
        fs::write(trash.join("files/a"), "trashed").unwrap();
        symlink(".local/share/Trash/files", engine.home_dir.join("Bin")).unwrap();
        let (_, answer) = Client::connect(&engine, Principal::Operator, "Bin");
        assert_eq!((answer.ok, answer.code.as_deref()), (false, Some("not_allowed")), "{answer:?}");

        fs::rename(&trash, engine.home_dir.join("Old")).unwrap();
        fs::create_dir_all(engine.home_dir.join("Data/Trash/files")).unwrap();
        let (mut host, answer) = Client::connect(&engine, Principal::Operator, "Data/Trash/files");
        assert!(answer.ok, "{answer:?}");
        host.manifest(vec![file(0, "a", b"new")]);
        host.choice(wire::Choice::Skip);
        host.ready();
        host.file(b"new");
        host.prepared();
        fs::remove_dir(engine.home_dir.join(".local/share")).unwrap();
        symlink("../Data", engine.home_dir.join(".local/share")).unwrap();
        host.taken();
        let replied = host.reply();
        assert!(matches!(&replied, wire::Reply::Refused { code, .. } if code == "not_allowed"), "{replied:?}");
        host.eof();
        assert_eq!((names(&engine.home_dir.join("Data/Trash/files")), fs::read_to_string(engine.home_dir.join("Old/files/a")).unwrap()), (Vec::<String>::new(), "trashed".to_owned()));
    }

    /// An upload whose folder is trashed as its files are written through to the disk, or as the records
    /// of what it replaces are, is refused: the folder has what it had, in the Trash, and nothing else is
    /// there. (Fault: the folder was looked for before that alone, so the files were put in the Trash,
    /// and were said to be on the host.)
    #[test]
    fn an_upload_ends_where_its_folder_is_trashed_as_it_is_written() {
        let mut ends = Vec::new();
        for written in [INBOX, "Trash/info"] {
            let (engine, _dir) = fixture();
            let home = engine.home_dir.canonicalize().unwrap();
            let trash = home.join(".local/share/Trash");
            for folder in ["files", "info"] {
                fs::create_dir_all(trash.join(folder)).unwrap();
            }
            let mut host = replacing(&engine, &["a"]);
            let (from, at) = (home.join(INBOX), trash.clone());
            let watched = disk_calls::watch(&home, move |call, path| {
                let is_it = path.ends_with(written) || path.parent().is_some_and(|dir| dir.ends_with(written));
                if matches!(call, DiskCall::Sync | DiskCall::SyncDisk) && is_it && from.exists() {
                    fs::write(at.join("info/Inbox.trashinfo"), "[Trash Info]\nPath=Inbox\nDeletionDate=2026-01-01T00:00:00\n").unwrap();
                    fs::rename(&from, at.join("files/Inbox")).unwrap();
                }
                Ok(())
            });
            host.taken();
            let said = host.reply();
            host.eof();
            drop(watched);
            let left = trash.join("files").join(INBOX);
            let refused = matches!(&said, wire::Reply::Refused { code, .. } if code == "upload_moved");
            ends.push((refused, [trash.join("files"), trash.join("info"), left.clone()].map(|dir| names(&dir).join(" ")), fs::read_to_string(left.join("a")).unwrap()));
        }
        assert_eq!(ends, [(); 2].map(|()| (true, [INBOX, "Inbox.trashinfo", "a"].map(str::to_owned), "original".to_owned())));
    }

    /// Whether `call` on `path` moves what an upload replaced to the Trash.
    fn is_to_trash(call: DiskCall, path: &Path) -> bool {
        call == DiskCall::Rename && path.parent().is_some_and(|dir| dir.ends_with(INBOX)) && staging_name(path.file_name().unwrap().as_bytes())
    }

    /// What an upload replaced goes to the Trash only once the name of its record there is on the disk,
    /// also where the place kept first was taken and it has the next; where the disk can't keep that,
    /// the file has its name again. (Fault: the names were written through after it had moved, so a
    /// power cut could leave it in the Trash with nothing to say where it came from.)
    #[test]
    fn what_an_upload_replaced_has_its_record_on_the_disk_first() {
        let mut ends = Vec::new();
        for fails in [usize::MAX, 1, 2] {
            let (engine, _dir) = fixture();
            let trash = engine.home_dir.join(".local/share/Trash");
            let mut host = replacing(&engine, &["a"]);
            let (taken, moves, mut synced) = (trash.join("files/a"), Arc::new(std::sync::Mutex::new(Vec::new())), 0);
            let seen = moves.clone();
            let watched = disk_calls::watch(&engine.home_dir, move |call, path| {
                let mut moves = seen.lock().unwrap();
                synced += usize::from(call == DiskCall::Sync && path.ends_with("Trash/info"));
                if is_to_trash(call, path) {
                    moves.push(synced);
                    if moves.len() == 1 {
                        fs::write(&taken, "another").unwrap();
                    }
                }
                if call == DiskCall::Sync && synced == fails { Err(io::Error::from_raw_os_error(libc::EIO)) } else { Ok(()) }
            });
            host.taken();
            let said = host.reply();
            host.eof();
            drop(watched);
            let moves = moves.lock().unwrap().clone();
            ends.push((moves, matches!(said, wire::Reply::Refused { .. }), fs::read_to_string(engine.home_dir.join(INBOX).join("a")).unwrap()));
        }
        assert_eq!(ends, [(vec![1, 2], false, "new".to_owned()), (vec![], true, "original".to_owned()), (vec![1], true, "original".to_owned())]);
    }

    /// What an upload replaced is in the Trash, with its record, also where Tracker is about to empty
    /// that as the record is written or as the files go there: Tracker waits for all of them. (Fault: it
    /// took the folders the upload had found, and removed what the upload then put in them, with the
    /// person told that they were in the Trash.)
    #[test]
    fn what_an_upload_replaced_is_not_emptied_as_it_comes_to_the_trash() {
        let (engine, _dir) = fixture();
        let trash = engine.home_dir.canonicalize().unwrap().join(".local/share/Trash");
        let mut host = replacing(&engine, &["a", "b"]);
        let emptying = Arc::new(std::sync::Mutex::new(None));
        let (begun, at, mut written, mut moved) = (emptying.clone(), trash.clone(), false, 0);
        let watched = disk_calls::watch(&engine.home_dir, move |call, path| {
            written |= call == DiskCall::Sync && path.ends_with("Trash/info");
            moved += usize::from(is_to_trash(call, path));
            let mut begun = begun.lock().unwrap();
            if written && moved <= 2 && begun.is_none() && !at.join("files/b").exists() {
                *begun = Emptying::begins(&at);
            }
            Ok(())
        });
        host.taken();
        assert!(matches!(host.reply(), wire::Reply::Committed));
        host.eof();
        drop(watched);
        if let Some(emptying) = emptying.lock().unwrap().take() {
            emptying.ends();
        }
        let texts = names(&trash.join("files")).iter().map(|name| fs::read_to_string(trash.join("files").join(name)).unwrap()).collect::<Vec<_>>();
        assert_eq!((texts, names(&trash.join("info"))), (vec!["original".to_owned(); 2], ["a.trashinfo", "b.trashinfo"].map(str::to_owned).to_vec()));
    }

    /// A file an upload replaced that a removal has out of the Trash as the upload ends has its record
    /// there still: only the place that was taken from another of its files is let go of, once the
    /// removal has ended. (Fault: every place it had kept was gone through, and the record of the one
    /// just taken out went: it came back with nothing to say where it came from.)
    #[test]
    fn an_upload_leaves_the_record_of_what_a_removal_has_out() {
        let (engine, _dir) = fixture();
        let trash = engine.home_dir.canonicalize().unwrap().join(".local/share/Trash");
        let mut host = replacing(&engine, &["a", "b"]);
        let (at, turn, mut moved) = (trash.clone(), Arc::new(std::sync::Mutex::new(None)), 0);
        let held = turn.clone();
        let watched = disk_calls::watch(&engine.home_dir, move |call, path| {
            if is_to_trash(call, path) {
                moved += 1;
                if moved == 1 {
                    fs::write(at.join("files/a"), "another").unwrap();
                }
            }
            // (Both are there, and the upload is about to stand.)
            if matches!(call, DiskCall::Sync | DiskCall::SyncDisk) && at.join("files/b").exists() {
                let turn = File::open(&at).unwrap();
                // SAFETY: a file of the test's own.
                assert_eq!(unsafe { libc::flock(turn.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) }, 0);
                *held.lock().unwrap() = Some(turn);
                fs::create_dir_all(at.join(".emptying/files")).unwrap();
                fs::rename(at.join("files/b"), at.join(".emptying/files/b")).unwrap();
            }
            Ok(())
        });
        host.taken();
        assert!(matches!(host.reply(), wire::Reply::Committed));
        host.eof();
        drop(watched);
        let records = names(&trash.join("info"));
        fs::rename(trash.join(".emptying/files/b"), trash.join("files/b")).unwrap();
        fs::remove_dir_all(trash.join(".emptying")).unwrap();
        let turn = turn.lock().unwrap().take().unwrap();
        // SAFETY: as above. (A program another test starts has a copy of it till it runs.)
        assert_eq!(unsafe { libc::flock(turn.as_raw_fd(), libc::LOCK_UN) }, 0);
        recover(&engine);
        assert!(records.contains(&"b.trashinfo".to_owned()), "{records:?}");
        assert_eq!((names(&trash.join("info")), names(&engine.state_dir.join(RECOVERY_DIR)).len()), (["a 2.trashinfo", "b.trashinfo"].map(str::to_owned).to_vec(), 0));
    }

    /// An upload changes nothing before what says how to undo it is on the disk, its name in its
    /// folder and that folder's own too: a disk that can't keep one of them has it refused. (Fault:
    /// only the text was written through, which after a power cut had no name to be found by.)
    #[test]
    fn an_upload_starts_only_with_its_record_on_the_disk() {
        for fails in ["state", RECOVERY_DIR] {
            let (engine, _dir) = fixture();
            let inbox = engine.home_dir.join(INBOX);
            fs::write(inbox.join("a"), "original").unwrap();
            let watched = disk_calls::watch(&engine.state_dir, move |call, path| if call == DiskCall::Sync && path.ends_with(fails) { Err(io::Error::from_raw_os_error(libc::EIO)) } else { Ok(()) });
            let mut host = Client::start(&engine);
            assert_eq!(host.manifest(vec![file(0, "a", b"aa")]), vec![(0, true)]);
            host.choice(wire::Choice::Replace);
            assert!(matches!(host.reply(), wire::Reply::Take { .. }));
            let said = host.reply();
            host.eof();
            drop(watched);
            assert!(matches!(&said, wire::Reply::Refused { .. }), "{fails}: {said:?}");
            assert_eq!((names(&inbox), fs::read_to_string(inbox.join("a")).unwrap()), (vec!["a".to_owned()], "original".to_owned()));
        }
    }

    /// The host's Trash refusing what Replace replaces once the upload is ready: the file
    /// stays, and the upload says it wasn't replaced. (Fault: it was removed for good.)
    #[test]
    fn upload_replaces_nothing_the_trash_cannot_keep() {
        // SAFETY: no arguments, no failure.
        if unsafe { libc::geteuid() } == 0 {
            return;
        }
        let (engine, _dir) = fixture();
        let home = &engine.home_dir.join(INBOX);
        let info = engine.home_dir.join(".local/share/Trash/info");
        fs::create_dir_all(engine.home_dir.join(".local/share/Trash/files")).unwrap();
        fs::create_dir(&info).unwrap();
        fs::set_permissions(&info, std::os::unix::fs::PermissionsExt::from_mode(0o500)).unwrap();
        fs::write(home.join("notes.txt"), b"original").unwrap();
        let mut host = Client::start(&engine);
        host.manifest(vec![file(0, "fresh", b"new"), file(1, "notes.txt", b"new")]);
        host.choice(wire::Choice::Replace);
        host.ready();
        host.file(b"new");
        host.file(b"new");
        host.prepared();
        host.taken();
        let said = host.reply();
        host.eof();
        fs::set_permissions(&info, std::os::unix::fs::PermissionsExt::from_mode(0o700)).unwrap();
        assert_eq!(fs::read(home.join("notes.txt")).unwrap(), b"original", "{said:?}");
        assert!(matches!(&said, wire::Reply::Refused { code, .. } if code == "upload_trash"), "{said:?}");
        assert_eq!(names(home), ["notes.txt"], "part of the upload was kept");
    }

    /// The daemon ended between a file's replacement and the old one's move to the Trash: at
    /// its next start the old file has its name again. (Fault: it stayed under the
    /// upload's hidden name, which no listing shows, and its record was thrown away.)
    #[test]
    fn upload_recovery_puts_back_a_file_replaced_but_not_yet_in_the_trash() {
        // (Also the last of tens of thousands, whose lines come to more than 64 MB: `most`.)
        let nobody = Identity { dev: 1, ino: 1, kind: libc::S_IFREG };
        let another = Exchange {
            stage: StageName { name: format!("{STAGE_PREFIX}{}", new_id()), identity: nobody },
            made: [0; 3],
            sha256: String::new(),
            name: vec![0xff; 255],
            old: nobody,
            slot: vec![0xff; 240],
            record: Ident { dev: 1, ino: 1 },
        };
        let mut most = serde_json::to_vec(&Line::Exchange { exchange: another }).unwrap();
        most.push(b'\n');
        let most = most.repeat((65 << 20) / most.len() + 1);
        for lines in [&b""[..], &most] {
            let (engine, _dir) = fixture();
            replaced_and_cut_short(&engine, lines);
            let inbox = &engine.home_dir.join(INBOX);
            let trash = engine.home_dir.join(".local/share/Trash");
            assert_eq!(names(&trash.join("info")), ["notes.txt.trashinfo"]);
            recover(&engine);
            assert_eq!(names(inbox), ["notes.txt"]);
            assert_eq!(fs::read(inbox.join("notes.txt")).unwrap(), b"original");
            assert!(names(&engine.state_dir.join(RECOVERY_DIR)).is_empty());
            assert_eq!((names(&trash.join("files")), names(&trash.join("info"))), (Vec::<String>::new(), Vec::new()), "a record of a file that isn’t in the Trash");
        }
    }

    /// The place kept in the Trash for a file that was replaced goes at the daemon's next start also
    /// where the Trash has lost the folder its items are in. (Fault: that was taken for no Trash at all,
    /// so the record stayed in it for good, and what said which it was went.)
    #[test]
    fn upload_recovery_clears_a_trash_without_its_files_folder() {
        let (engine, _dir) = fixture();
        replaced_and_cut_short(&engine, b"");
        let trash = engine.home_dir.join(".local/share/Trash");
        fs::remove_dir(trash.join("files")).unwrap();
        recover(&engine);
        assert_eq!(fs::read_to_string(engine.home_dir.join(INBOX).join("notes.txt")).unwrap(), "original");
        assert_eq!((names(&trash.join("info")), names(&engine.state_dir.join(RECOVERY_DIR)).len()), (Vec::new(), 0));
    }

    /// What the daemon wrote down of a file it replaced stays while the host's Trash can't be opened
    /// at its next start, for the place kept there to go at the one after. The file has its name again
    /// at the first all the same. (Fault: that was taken for a Trash that isn't there, and the record
    /// kept for the file stayed in it for good.)
    #[test]
    fn upload_recovery_waits_for_a_trash_it_cannot_open() {
        // SAFETY: no arguments, no failure.
        if unsafe { libc::geteuid() } == 0 {
            return;
        }
        let (engine, _dir) = fixture();
        replaced_and_cut_short(&engine, b"");
        let trash = engine.home_dir.join(".local/share/Trash");
        let set_mode = |mode| fs::set_permissions(&trash, std::os::unix::fs::PermissionsExt::from_mode(mode)).unwrap();
        set_mode(0);
        recover(&engine);
        set_mode(0o700);
        let left = || (names(&trash.join("info")).len(), names(&engine.state_dir.join(RECOVERY_DIR)).len());
        let first = (fs::read_to_string(engine.home_dir.join(INBOX).join("notes.txt")).unwrap(), left());
        recover(&engine);
        assert_eq!((first, left()), (("original".to_owned(), (1, 1)), (0, 0)));
    }

    /// An upload of a few files waits for its own to be on the disk, never for what every
    /// other program has written there; one of many has the disk written whole, its files
    /// first and then their names. A few are asked about by what they were written with, which
    /// alone hears of every write that failed. (Faults: beside a build, a file of four bytes
    /// took most of a minute; and a file closed before that could be said to be kept when it
    /// wasn't.)
    #[test]
    fn upload_waits_for_other_programs_writes_only_when_it_is_large() {
        let (engine, _dir) = fixture();
        let inbox = engine.home_dir.join(INBOX).canonicalize().unwrap();
        for (folder, count, expected) in [("few", 3, vec![(DiskCall::Sync, 3), (DiskCall::Sync, 0)]), ("many", 70, [(DiskCall::Sync, 0), (DiskCall::SyncDisk, 0)].repeat(2))] {
            let calls = Arc::new(std::sync::Mutex::new(Vec::new()));
            let (seen, written) = (calls.clone(), inbox.clone());
            let watched = disk_calls::watch(&inbox, move |call, _| {
                if matches!(call, DiskCall::Sync | DiskCall::SyncDisk) {
                    seen.lock().unwrap().push((call, being_written(&written)));
                }
                Ok(())
            });
            let mut host = Client::start(&engine);
            let paths: Vec<String> = (0..count).map(|n| format!("{folder}/{n}")).collect();
            host.manifest(std::iter::once(self::folder(0, folder.as_bytes())).chain(paths.iter().map(|path| file(0, path, b"text"))).collect());
            host.choice(wire::Choice::Skip);
            host.ready();
            for _ in &paths {
                host.file(b"text");
            }
            host.prepared();
            host.taken();
            assert!(matches!(host.reply(), wire::Reply::Committed), "{folder}");
            host.eof();
            drop(watched);
            assert_eq!(names(&inbox.join(folder)).len(), count);
            assert_eq!(*calls.lock().unwrap(), expected, "{folder}");
        }
    }

    /// What a person changes in an upload's folder, or adds to it, before the host's disk
    /// fails to keep it, stays, and so does a file edited so that its length and its time are
    /// the same; what nobody changed goes. Nobody sees any before the disk has its files.
    /// (Fault: the whole folder was deleted, the person's own changes with it.)
    #[test]
    fn upload_changed_before_its_disk_fails_is_kept() {
        let (engine, _dir) = fixture();
        let inbox = engine.home_dir.join(INBOX).canonicalize().unwrap();
        let trip = inbox.join("Trip");
        let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
        let (seen2, trip2) = (seen.clone(), trip.clone());
        let watched = disk_calls::watch(&inbox, move |call, _| {
            if call != DiskCall::Sync {
                return Ok(());
            }
            seen2.lock().unwrap().push(trip2.exists());
            if !trip2.exists() {
                return Ok(());
            }
            fs::write(trip2.join("mine.txt"), "mine").unwrap();
            fs::write(trip2.join("plan.txt"), "a better plan").unwrap();
            edit_in_place(&trip2.with_file_name("note.txt"), "MINE");
            Err(io::Error::from_raw_os_error(libc::EIO))
        });
        let mut host = Client::start(&engine);
        host.manifest(vec![folder(0, b"Trip"), file(0, "Trip/plan.txt", b"plan"), file(1, "note.txt", b"note"), file(2, "same.txt", b"same")]);
        host.choice(wire::Choice::Skip);
        host.ready();
        for bytes in [b"plan", b"note", b"same"] {
            host.file(bytes);
        }
        host.prepared();
        host.taken();
        let said = host.reply();
        host.eof();
        drop(watched);
        assert_eq!(names(&inbox), ["Trip", "note.txt"], "{said:?}");
        assert_eq!(fs::read_to_string(inbox.join("note.txt")).unwrap(), "MINE");
        assert_eq!(fs::read_to_string(trip.join("mine.txt")).unwrap(), "mine");
        assert_eq!(fs::read_to_string(trip.join("plan.txt")).unwrap(), "a better plan");
        assert!(matches!(&said, wire::Reply::Refused { code, error } if code == "upload_rollback" && error.contains("Trip")), "{said:?}");
        assert_eq!(seen.lock().unwrap().as_slice(), [false, true], "the folder was in its place before the disk had its files");
    }

    /// A file somebody puts into an upload's folder as it is taken away again, through the
    /// folder as they had it open, stays, and the folder with it: whether that is as the folder
    /// empties or once all of it has gone, when the folder is there to put nothing in. (Fault:
    /// the whole folder was removed once it had been looked at, the person's file too.)
    #[test]
    fn upload_taken_back_keeps_what_comes_into_its_folder() {
        for as_it_empties in [true, false] {
            let (engine, _dir) = fixture();
            let inbox = engine.home_dir.join(INBOX).canonicalize().unwrap();
            let trip = inbox.join("Trip");
            let made = Arc::new(std::sync::Mutex::new(None));
            let (made2, trip2) = (made.clone(), trip.clone());
            let mut open = None;
            let watched = disk_calls::watch(&inbox, move |call, path| {
                if call == DiskCall::Sync && trip2.exists() {
                    open = Some(File::open(&trip2).unwrap());
                    return Err(io::Error::from_raw_os_error(libc::EIO));
                }
                let then = if as_it_empties { call == DiskCall::Remove && path.ends_with("plan.txt") } else { call == DiskCall::Rename && path.ends_with("Inbox/note.txt") };
                if let Some(open) = open.as_ref().filter(|_| then) {
                    *made2.lock().unwrap() = Some(create_at(open.as_raw_fd(), c"mine.txt", 0o600).is_ok());
                }
                Ok(())
            });
            let mut host = Client::start(&engine);
            // (Taken away from the last to the first.)
            host.manifest(vec![file(0, "note.txt", b"note"), folder(1, b"Trip"), file(1, "Trip/plan.txt", b"plan")]);
            host.choice(wire::Choice::Skip);
            host.ready();
            for bytes in [b"note", b"plan"] {
                host.file(bytes);
            }
            host.prepared();
            host.taken();
            let said = host.reply();
            host.eof();
            drop(watched);
            let made = made.lock().unwrap().unwrap_or_else(|| panic!("nobody put anything there: {said:?} {:?}", names(&inbox)));
            assert_eq!(trip.join("mine.txt").exists(), made, "{said:?} {:?}", names(&inbox));
            assert_eq!(names(&inbox), if made { vec!["Trip"] } else { Vec::new() }, "{said:?}");
            assert_eq!(made, as_it_empties);
        }
    }

    /// The daemon ended with a file replaced and its old one not yet in the Trash
    /// ([`Exchange`]): `notes.txt` is the upload's, the old one under the upload's name. Its
    /// record has `lines` before that one's.
    fn replaced_and_cut_short(engine: &ArmadaEngine, lines: &[u8]) {
        let inbox = engine.home_dir.join(INBOX);
        fs::write(inbox.join("notes.txt"), b"original").unwrap();
        let home = Home::open(&engine.home_dir).unwrap();
        let dest = home.find(INBOX, true).unwrap();
        let mut record = Recovery::start(engine, &dest).unwrap();
        (&*record.file).write_all(lines).unwrap();
        let part = stage(&dest, &wire::Kind::File { size: 3, executable: 0 }).unwrap();
        record.add(&part).unwrap();
        fs::write(inbox.join(&part.name), b"new").unwrap();
        let old = lookup(&dest.fd, c"notes.txt").unwrap().map(Existing);
        let written = was(&stat_at(dest.fd.as_raw_fd(), &name_c(part.name.as_bytes()).unwrap()).unwrap());
        let files = HashMap::from([(Vec::new(), (written, files::digest_hex(&Sha256::digest(b"new"))))]);
        let roots = vec![Some(Root { final_name: c"notes.txt".into(), replace: old, stage: part, made: Tree::default(), files, published: false })];
        let mut batch = Batch { home: &home, dir: INBOX, dest: &dest, roots, record: Some(record), out: None, places: None, taken: Vec::new(), committed: false };
        let replaced = batch.publish().unwrap();
        assert_eq!(fs::read(inbox.join("notes.txt")).unwrap(), b"new");
        // (Ended here: nothing more of it runs, and its hold on the record goes.)
        drop(batch.record.take());
        std::mem::forget((batch, replaced));
    }

    /// What an upload couldn't remove as it ended goes before the next one, though a program was
    /// being started then: that has all the daemon had open until it runs, the record too.
    /// (Fault: the record was still locked, so it was passed over and the file stayed.)
    #[test]
    fn upload_recovery_reads_a_record_a_program_being_started_has_open() {
        let (engine, _dir) = fixture();
        let dest = Home::open(&engine.home_dir).unwrap().find(INBOX, true).unwrap();
        let mut record = Recovery::start(&engine, &dest).unwrap();
        record.add(&stage(&dest, &wire::Kind::File { size: 3, executable: 0 }).unwrap()).unwrap();
        let (hold, starting) = being_started();
        drop(record);
        recover(&engine);
        let left = names(&engine.home_dir.join(INBOX));
        drop(hold);
        starting.join().unwrap().unwrap();
        assert_eq!(left, [""; 0]);
    }

    /// A file an upload put in place, edited before the daemon that ended partway starts
    /// again, stays, and the one it replaced comes back beside it: also where the edit left
    /// its length and its time as they were. (Fault: the old file took its name again and the
    /// edited one was deleted as the upload's leftover.)
    #[test]
    fn upload_recovery_keeps_a_file_edited_since_it_was_put_in_place() {
        for edited in ["new, edited", "NEW"] {
            let (engine, _dir) = fixture();
            replaced_and_cut_short(&engine, b"");
            let inbox = &engine.home_dir.join(INBOX);
            edit_in_place(&inbox.join("notes.txt"), edited);
            recover(&engine);
            assert_eq!(names(inbox), ["notes 2.txt", "notes.txt"]);
            assert_eq!(fs::read_to_string(inbox.join("notes.txt")).unwrap(), edited);
            assert_eq!(fs::read(inbox.join("notes 2.txt")).unwrap(), b"original");
            assert!(names(&engine.state_dir.join(RECOVERY_DIR)).is_empty());
        }
    }

    /// An edit made just as the daemon's start gives a replaced file its name back stays, at that
    /// start and those after it, where the disk fails to give the two their names again: beside
    /// what has its name by then. (Fault: it had the upload's hidden name, and the next start
    /// removed it as what the upload had left.)
    #[test]
    fn upload_recovery_keeps_an_edit_it_could_not_give_its_name_again() {
        let mut ends = Vec::new();
        for replaced in [false, true] {
            let (engine, _dir) = fixture();
            replaced_and_cut_short(&engine, b"");
            let inbox = engine.home_dir.join(INBOX).canonicalize().unwrap();
            let (note, mut renames) = (inbox.join("notes.txt"), 0);
            let watched = disk_calls::watch(&inbox, move |call, _| {
                renames += usize::from(call == DiskCall::Rename);
                match (call, renames) {
                    (DiskCall::Hold, _) => Err(io::ErrorKind::Unsupported.into()),
                    // (Read a moment ago, and still what the upload made.)
                    (DiskCall::Rename, 1) => {
                        edit_in_place(&note, "NEW");
                        Ok(())
                    }
                    (DiskCall::Rename, 2) => Err(io::Error::from_raw_os_error(libc::EIO)),
                    _ => Ok(()),
                }
            });
            recover(&engine);
            drop(watched);
            if replaced {
                fs::remove_file(inbox.join("notes.txt")).unwrap();
                fs::write(inbox.join("notes.txt"), "another").unwrap();
            }
            recover(&engine);
            recover(&engine);
            let there: Vec<_> = names(&inbox).into_iter().map(|name| fs::read_to_string(inbox.join(&name)).map(|text| format!("{name}: {text}")).unwrap()).collect();
            assert!(names(&engine.state_dir.join(RECOVERY_DIR)).is_empty());
            ends.push(there.join(", "));
        }
        assert_eq!(ends, ["notes 2.txt: original, notes.txt: NEW", "notes 2.txt: NEW, notes.txt: another"]);
    }

    /// The new file, edited as the daemon ended and moved away for a moment as its next start looks
    /// for it, or till all of that is written to the disk, isn't gone once that has: the start after
    /// gives it its name. (Faults: it had the upload's hidden name again and went by which file it is
    /// alone, as what an upload left does; and it was looked for before the disk had all, and had
    /// that name for good.)
    #[test]
    fn upload_recovery_keeps_a_file_moved_away_as_it_looks() {
        for as_it_is_written in [false, true] {
            let (engine, _dir) = fixture();
            replaced_and_cut_short(&engine, b"");
            let inbox = engine.home_dir.join(INBOX).canonicalize().unwrap();
            let hidden = inbox.join(names(&inbox).into_iter().find(|name| staging_name(name.as_bytes())).unwrap());
            // (The two haven't changed names yet.)
            let path = |path: &Path| CString::new(path.as_os_str().as_bytes()).unwrap();
            rename(libc::AT_FDCWD, &path(&hidden), &path(&inbox.join("notes.txt")), libc::RENAME_EXCHANGE).unwrap();
            edit_in_place(&hidden, "NEW");
            let (aside, mut looks) = (inbox.join("aside"), 0);
            let watched = disk_calls::watch(&inbox, move |call, path| {
                looks += usize::from(call == DiskCall::Look && path == hidden);
                let back = if as_it_is_written { call == DiskCall::SyncDisk } else { looks == 4 };
                // (Known by which file it is, and then looked for to be given its name.)
                if looks == 2 && hidden.exists() {
                    fs::rename(&hidden, &aside)
                } else if back && aside.exists() {
                    fs::rename(&aside, &hidden)
                } else {
                    Ok(())
                }
            });
            recover(&engine);
            drop(watched);
            recover(&engine);
            let there: Vec<_> = names(&inbox).into_iter().map(|name| fs::read_to_string(inbox.join(&name)).map(|text| format!("{name}: {text}")).unwrap()).collect();
            assert_eq!(there, ["notes 2.txt: original", "notes.txt: NEW"], "back as all is written: {as_it_is_written}");
            assert!(names(&engine.state_dir.join(RECOVERY_DIR)).is_empty());
        }
    }

    /// A person's file being taken out of its folder as the daemon ends has its name again at
    /// the next start, or the next free one where another has that by then: on the disk, before
    /// what says so goes. (Faults: what was left in the daemon's hidden folder went with it, as a
    /// copy half made does; and the record went with nothing written through.)
    #[test]
    fn an_item_taken_out_as_the_daemon_ends_comes_back() {
        let (engine, _dir) = fixture();
        let inbox = &engine.home_dir.join(INBOX);
        let home = Home::open(&engine.home_dir).unwrap();
        let dest = home.find(INBOX, true).unwrap();
        let holder = Holder::taking(&engine, &dest).unwrap();
        for name in ["free.txt", "taken.txt"] {
            fs::write(inbox.join(name), "mine").unwrap();
            fs::rename(inbox.join(name), inbox.join(&holder.stage.name).join(name)).unwrap();
        }
        fs::write(inbox.join("taken.txt"), "another").unwrap();
        ended(&holder);
        std::mem::forget(holder);
        let (syncs, records) = (Arc::new(AtomicU64::new(0)), engine.state_dir.join(RECOVERY_DIR));
        let written = syncs.clone();
        let watched = disk_calls::watch(inbox, move |call, _| {
            let fails = call == DiskCall::SyncDisk && written.fetch_add(1, Ordering::Relaxed) == 0;
            if fails { Err(io::Error::from_raw_os_error(libc::EIO)) } else { Ok(()) }
        });
        recover(&engine);
        assert_eq!((syncs.load(Ordering::Relaxed), names(&records).len()), (1, 1));
        recover(&engine);
        assert_eq!((syncs.load(Ordering::Relaxed), names(&records).len()), (2, 0));
        drop(watched);
        let read = |name: &str| fs::read_to_string(inbox.join(name)).unwrap_or_default();
        assert_eq!(names(inbox), ["free.txt", "taken 2.txt", "taken.txt"]);
        assert_eq!([read("free.txt"), read("taken 2.txt"), read("taken.txt")], ["mine", "mine", "another"]);
    }

    /// `holder` as the daemon leaves it when it ends now: its record is anyone's to read.
    fn ended(holder: &Holder) {
        // SAFETY: a descriptor of the record's.
        assert_eq!(unsafe { libc::flock(holder.record.file.as_raw_fd(), libc::LOCK_UN) }, 0);
    }

    /// The disk of the Inbox has another number than what the daemon wrote down of it says, as
    /// after it is mounted again.
    fn mounted_again(engine: &ArmadaEngine) {
        let (dev, records) = (fs::metadata(engine.home_dir.join(INBOX)).unwrap().dev(), engine.state_dir.join(RECOVERY_DIR));
        for record in names(&records) {
            let text = fs::read_to_string(records.join(&record)).unwrap();
            fs::write(records.join(record), text.replace(&format!("\"dev\":{dev}"), &format!("\"dev\":{}", dev + 1))).unwrap();
        }
    }

    /// An older daemon, run again after an upgrade, removes what each record it can read names
    /// (`.json`): a person's file that is out of its folder is named in none of those. It has its
    /// name again once this one runs, and so has one in a record from before those had a name of
    /// their own. (Fault: the file went with the hidden folder it was in.)
    #[test]
    fn an_older_daemon_leaves_a_file_taken_out() {
        for older_runs in [true, false] {
            let (engine, _dir) = fixture();
            let (inbox, records) = (engine.home_dir.join(INBOX), engine.state_dir.join(RECOVERY_DIR));
            let dest = Home::open(&engine.home_dir).unwrap().find(INBOX, true).unwrap();
            // (A copy's holder, what is in which is the person's since.)
            let mut holder = Holder::make(&engine, &dest).unwrap();
            holder.record.keep(&holder.stage).unwrap();
            let hidden = inbox.join(&holder.stage.name);
            fs::write(hidden.join("note"), "edited").unwrap();
            ended(&holder);
            std::mem::forget(holder);
            for record in names(&records) {
                let record = records.join(record);
                if !older_runs {
                    fs::rename(&record, record.with_extension("json")).unwrap();
                } else if record.extension().is_some_and(|kind| kind == "json") {
                    fs::remove_dir_all(&hidden).unwrap();
                    fs::remove_file(record).unwrap();
                }
            }
            recover(&engine);
            assert_eq!((names(&inbox), names(&records)), (vec!["note".to_owned()], Vec::new()), "an older daemon ran: {older_runs}");
        }
    }

    /// What a removal cut short had opened up has its own mode again at the next start, also
    /// where an item can't have its name again yet, or what it is in can't be looked at, for which
    /// the record stays; but not where somebody has given it another since, nor another folder
    /// that takes its place right then, nor where the disk may be another than the one it is of.
    /// (Faults: the item's failure ended it all; and a mode was given to whatever was there.)
    #[test]
    fn upload_recovery_gives_back_the_modes_it_can() {
        let mode = |path: &Path| fs::metadata(path).unwrap().mode() & 0o777;
        let set_mode = |path: &Path, mode| fs::set_permissions(path, std::os::unix::fs::PermissionsExt::from_mode(mode)).unwrap();
        let mut ends = Vec::new();
        for (then, swapped, unseen, again) in [(0o700, false, false, false), (0o700, false, true, false), (0o755, false, false, false), (0o700, true, false, false), (0o700, false, true, true)] {
            let (engine, _dir) = fixture();
            let inbox = engine.home_dir.join(INBOX).canonicalize().unwrap();
            let (locked, records) = (inbox.join("locked"), engine.state_dir.join(RECOVERY_DIR));
            fs::create_dir(&locked).unwrap();
            set_mode(&locked, 0o500);
            let dest = Home::open(&engine.home_dir).unwrap().find(INBOX, true).unwrap();
            let holder = Holder::taking(&engine, &dest).unwrap();
            assert!(holder.record.open_up(b"locked".to_vec(), &OwnFolder::open_at(dest.fd.as_raw_fd(), c"locked").unwrap()).unwrap());
            fs::write(inbox.join(&holder.stage.name).join("plan"), "plan").unwrap();
            set_mode(&locked, then);
            ended(&holder);
            std::mem::forget(holder);
            if again {
                mounted_again(&engine);
            }
            let at = locked.clone();
            let watched = disk_calls::watch(&inbox, move |call, path| {
                if call == DiskCall::Open && swapped {
                    fs::rename(&at, at.with_file_name("moved")).unwrap();
                    fs::create_dir(&at).unwrap();
                    fs::set_permissions(&at, std::os::unix::fs::PermissionsExt::from_mode(0o700)).unwrap();
                }
                if (call == DiskCall::Rename && path.ends_with("plan")) || (call == DiskCall::Look && unseen && staging_name(path.file_name().unwrap().as_bytes())) {
                    Err(io::Error::from_raw_os_error(libc::EIO))
                } else {
                    Ok(())
                }
            });
            recover(&engine);
            drop(watched);
            let once = (format!("{:o}", mode(&locked)), names(&records).len(), inbox.join("plan").exists());
            recover(&engine);
            ends.push((once, format!("{:o}", mode(&locked)), names(&records).len(), inbox.join("plan").exists()));
        }
        let modes = [("500", "500"), ("500", "500"), ("755", "755"), ("700", "700"), ("700", "500")];
        assert_eq!(ends, modes.map(|(once, then)| ((once.to_owned(), 1, false), then.to_owned(), 0, true)));
    }

    /// A line of a record that never was so, crossed out where the disk doesn't let it be cut off, keeps
    /// nothing else from being brought back, wherever the daemon ended as it did that. (Fault: another
    /// line was written over it from its start, so part of both was there, and nothing could be read
    /// of the record from then on.)
    #[test]
    fn upload_recovery_reads_past_a_line_partly_crossed_out() {
        // (After the first byte, halfway, before the last, and all.)
        for of_four in 0..4 {
            let (engine, _dir) = fixture();
            let inbox = engine.home_dir.join(INBOX).canonicalize().unwrap();
            let locked = inbox.join("locked");
            fs::create_dir(&locked).unwrap();
            let set_mode = |mode| fs::set_permissions(&locked, std::os::unix::fs::PermissionsExt::from_mode(mode)).unwrap();
            set_mode(0o500);
            let dest = Home::open(&engine.home_dir).unwrap().find(INBOX, true).unwrap();
            let holder = Holder::taking(&engine, &dest).unwrap();
            fs::write(inbox.join(&holder.stage.name).join("plan"), "plan").unwrap();
            let own = OwnFolder::open_at(dest.fd.as_raw_fd(), c"locked").unwrap();
            // (Its owner gives it another mode before it is opened up.)
            set_mode(0o700);
            let whole = Arc::new(std::sync::Mutex::new(Vec::new()));
            let was = whole.clone();
            let watched = disk_calls::watch(&engine.state_dir, move |call, record| {
                if call != DiskCall::Cut {
                    return Ok(());
                }
                *was.lock().unwrap() = fs::read(record).unwrap();
                Err(io::Error::from_raw_os_error(libc::EIO))
            });
            assert!(!matches!(holder.record.open_up(b"locked".to_vec(), &own), Ok(true)));
            drop(watched);
            let (was, now) = (whole.lock().unwrap().clone(), fs::read(&holder.record.path).unwrap());
            let from = (0..was.len()).find(|&at| was[at] != now[at]).unwrap();
            let done = from + [1, (was.len() - from) / 2, was.len() - from - 1, was.len() - from][of_four];
            fs::write(&holder.record.path, [&now[..done], &was[done..]].concat()).unwrap();
            ended(&holder);
            std::mem::forget(holder);
            recover(&engine);
            assert_eq!((names(&inbox), names(&engine.state_dir.join(RECOVERY_DIR)).len()), (["locked", "plan"].map(str::to_owned).to_vec(), 0), "{done} of {} bytes", was.len());
        }
    }

    /// A folder that a start gave its own mode again keeps the one its owner gives it after, though
    /// another couldn't have its own yet and all of it is gone through once more. (Fault: the first
    /// was given its own again each time.)
    #[test]
    fn upload_recovery_gives_a_mode_back_once() {
        let (engine, _dir) = fixture();
        let inbox = engine.home_dir.join(INBOX).canonicalize().unwrap();
        let set_mode = |name: &str, mode| fs::set_permissions(inbox.join(name), std::os::unix::fs::PermissionsExt::from_mode(mode)).unwrap();
        let dest = Home::open(&engine.home_dir).unwrap().find(INBOX, true).unwrap();
        let holder = Holder::taking(&engine, &dest).unwrap();
        for name in ["one", "two"] {
            fs::create_dir(inbox.join(name)).unwrap();
            set_mode(name, 0o500);
            assert!(holder.record.open_up(name.into(), &OwnFolder::open_at(dest.fd.as_raw_fd(), &name_c(name.as_bytes()).unwrap()).unwrap()).unwrap());
        }
        ended(&holder);
        std::mem::forget(holder);
        let watched = disk_calls::watch(&inbox, |call, path| if call == DiskCall::Shut && path.ends_with("two") { Err(io::Error::from_raw_os_error(libc::EIO)) } else { Ok(()) });
        recover(&engine);
        drop(watched);
        set_mode("one", 0o700);
        recover(&engine);
        let modes = ["one", "two"].map(|name| format!("{:o}", fs::metadata(inbox.join(name)).unwrap().mode() & 0o777));
        assert_eq!((modes, names(&engine.state_dir.join(RECOVERY_DIR)).len()), (["700", "500"].map(str::to_owned), 0));
    }

    /// A folder its owner can't change, taken out as the daemon ended, is back at the next start
    /// though the disk fails to give it its own mode after, and has that at the start after. (Fault:
    /// it was open to be changed from then on, and nothing said what it had.)
    #[test]
    fn a_folder_brought_out_has_its_own_mode() {
        let (engine, _dir) = fixture();
        let inbox = engine.home_dir.join(INBOX).canonicalize().unwrap();
        let dest = Home::open(&engine.home_dir).unwrap().find(INBOX, true).unwrap();
        let holder = Holder::taking(&engine, &dest).unwrap();
        let out = inbox.join(&holder.stage.name).join("locked");
        fs::create_dir(&out).unwrap();
        fs::set_permissions(&out, std::os::unix::fs::PermissionsExt::from_mode(0o500)).unwrap();
        ended(&holder);
        std::mem::forget(holder);
        let watched = disk_calls::watch(&inbox, |call, _| if call == DiskCall::Shut { Err(io::Error::from_raw_os_error(libc::EIO)) } else { Ok(()) });
        recover(&engine);
        drop(watched);
        recover(&engine);
        assert_eq!(names(&inbox), ["locked"]);
        assert_eq!((format!("{:o}", fs::metadata(inbox.join("locked")).unwrap().mode() & 0o777), names(&engine.state_dir.join(RECOVERY_DIR)).len()), ("500".to_owned(), 0));
    }

    /// Such a folder that has its own mode again but can't come out yet keeps the one its owner gives it
    /// till it does: where an earlier start had opened it up for that, and where this one did, though it
    /// had its own only at the second try. (Fault: nothing said that it had it, so the next start gave
    /// it that again.)
    #[test]
    fn a_folder_that_cannot_come_out_yet_keeps_the_mode_it_is_given() {
        let set_mode = |path: &Path, mode| fs::set_permissions(path, std::os::unix::fs::PermissionsExt::from_mode(mode)).unwrap();
        let mode = |path: &Path| fs::metadata(path).unwrap().mode() & 0o777;
        let mut ends = Vec::new();
        for opened in [true, false] {
            let (engine, _dir) = fixture();
            let inbox = engine.home_dir.join(INBOX).canonicalize().unwrap();
            let dest = Home::open(&engine.home_dir).unwrap().find(INBOX, true).unwrap();
            let holder = Holder::taking(&engine, &dest).unwrap();
            let out = inbox.join(&holder.stage.name).join("locked");
            fs::create_dir(&out).unwrap();
            set_mode(&out, 0o500);
            if opened {
                let held = format!("{}/locked", holder.stage.name).into_bytes();
                assert!(holder.record.widen(b"locked".to_vec(), Some(held), &OwnFolder::open(&out).unwrap(), TO_MOVE).unwrap().is_some());
            }
            ended(&holder);
            std::mem::forget(holder);
            let (at, mut first) = (inbox.clone(), true);
            let watched = disk_calls::watch(&inbox, move |call, path| {
                let fails = match call {
                    DiskCall::Rename => opened && path.ends_with("locked"),
                    DiskCall::Shut => !opened && std::mem::take(&mut first),
                    _ => false,
                };
                if fails { Err(io::Error::from_raw_os_error(libc::EIO)) } else { Ok(()) }
            });
            // (The folder it is to come to lets nobody write by the time its mode is written down.)
            let noted = disk_calls::watch(&engine.state_dir, move |call, _| {
                if call == DiskCall::Write && !opened {
                    fs::set_permissions(&at, std::os::unix::fs::PermissionsExt::from_mode(0o500)).unwrap();
                }
                Ok(())
            });
            recover(&engine);
            drop((watched, noted));
            set_mode(&inbox, 0o700);
            let once = mode(&out);
            set_mode(&out, 0o700);
            recover(&engine);
            ends.push((once, mode(&inbox.join("locked")), names(&engine.state_dir.join(RECOVERY_DIR)).len()));
        }
        assert_eq!(ends, [(0o500, 0o700, 0); 2]);
    }

    /// Such a folder has its own mode also where the daemon ended again as it came out, opened up for
    /// that, on either side of it, and waits where it can't be given that yet; and it isn't opened up
    /// where there is no room to write that down. (Fault: it was written down only once the folder was
    /// out and couldn't be shut, so a crash left it open for good.)
    #[test]
    fn a_folder_brought_out_has_its_own_mode_after_a_crash() {
        const CRASH_IN: &str = "OLO_TEST_BRINGING_OUT_ENDS_IN";
        const ROOM: &str = "OLO_TEST_BRINGING_OUT_HAS_ROOM";
        let set_mode = |path: &Path, mode| fs::set_permissions(path, std::os::unix::fs::PermissionsExt::from_mode(mode)).unwrap();
        if let Some(dir) = std::env::var_os(CRASH_IN) {
            let engine = engine_in(Path::new(&dir));
            let inbox = engine.home_dir.join(INBOX);
            let dest = Home::open(&engine.home_dir).unwrap().find(INBOX, true).unwrap();
            let holder = Holder::taking(&engine, &dest).unwrap();
            let out = inbox.join(&holder.stage.name).join("locked");
            fs::create_dir(&out).unwrap();
            set_mode(&out, 0o500);
            ended(&holder);
            std::mem::forget(holder);
            let _shut = disk_calls::watch(&inbox, |call, _| if call == DiskCall::Shut { std::process::exit(7) } else { Ok(()) });
            let full = std::env::var(ROOM).unwrap() == "none";
            let _full = disk_calls::watch(&engine.state_dir, move |call, _| if call == DiskCall::Write && full { Err(io::Error::from_raw_os_error(libc::ENOSPC)) } else { Ok(()) });
            recover(&engine);
            return;
        }
        let mut ends = Vec::new();
        // (`before`: it hadn't come out yet.)
        for (room, before) in [("some", false), ("some", true), ("none", false)] {
            let dir = crate::engine::tests::short_test_dir("up");
            let test = concat!(module_path!(), "::a_folder_brought_out_has_its_own_mode_after_a_crash").split_once("::").unwrap().1;
            let child = olo_armada_proto::fds::command(std::env::current_exe().unwrap()).args(["--exact", test]).env(CRASH_IN, &*dir).env(ROOM, room).output().unwrap();
            assert!(child.status.success() || child.status.code() == Some(7), "{child:?}");
            let engine = engine_in(&dir);
            let inbox = engine.home_dir.join(INBOX).canonicalize().unwrap();
            let hidden = names(&inbox).into_iter().find(|name| staging_name(name.as_bytes())).map(|name| inbox.join(name));
            let (came, mut waited) = (inbox.join("locked").exists(), true);
            if before {
                fs::rename(inbox.join("locked"), hidden.unwrap().join("locked")).unwrap();
                let watched = disk_calls::watch(&inbox, |call, _| if call == DiskCall::Shut { Err(io::Error::from_raw_os_error(libc::EIO)) } else { Ok(()) });
                recover(&engine);
                drop(watched);
                waited = !inbox.join("locked").exists();
            }
            recover(&engine);
            let mode = fs::metadata(inbox.join("locked")).unwrap().mode() & 0o777;
            ends.push((came, waited, format!("{mode:o}"), names(&inbox), names(&engine.state_dir.join(RECOVERY_DIR)).len()));
        }
        assert_eq!(ends, [(true, true), (true, true), (false, true)].map(|(came, waited)| (came, waited, "500".to_owned(), vec!["locked".to_owned()], 0)));
    }

    /// Such a folder that has come out with its own mode keeps the one its owner gives it after, though
    /// something else is left to do then, for which all of it is gone through once more, and there was
    /// no room to say what had been done. (Fault: what was written down of its mode for it to come out
    /// was given to it again.)
    #[test]
    fn a_folder_brought_out_keeps_the_mode_it_is_given_since() {
        let (engine, _dir) = fixture();
        let inbox = engine.home_dir.join(INBOX).canonicalize().unwrap();
        let set_mode = |path: &Path, mode| fs::set_permissions(path, std::os::unix::fs::PermissionsExt::from_mode(mode)).unwrap();
        let dest = Home::open(&engine.home_dir).unwrap().find(INBOX, true).unwrap();
        let holder = Holder::taking(&engine, &dest).unwrap();
        let hidden = inbox.join(&holder.stage.name);
        fs::create_dir(hidden.join("locked")).unwrap();
        set_mode(&hidden.join("locked"), 0o500);
        fs::write(hidden.join("plan"), "plan").unwrap();
        ended(&holder);
        std::mem::forget(holder);
        let watched = disk_calls::watch(&inbox, |call, path| if call == DiskCall::Rename && path.ends_with("plan") { Err(io::Error::from_raw_os_error(libc::EIO)) } else { Ok(()) });
        let mut lines = 0;
        let full = disk_calls::watch(&engine.state_dir, move |call, _| {
            lines += usize::from(call == DiskCall::Write);
            if call == DiskCall::Write && lines > 1 { Err(io::Error::from_raw_os_error(libc::ENOSPC)) } else { Ok(()) }
        });
        recover(&engine);
        drop((watched, full));
        let first = (names(&inbox).contains(&"locked".to_owned()), inbox.join("plan").exists());
        set_mode(&inbox.join("locked"), 0o700);
        recover(&engine);
        let mode = fs::metadata(inbox.join("locked")).unwrap().mode() & 0o777;
        assert_eq!((first, format!("{mode:o}"), names(&inbox)), ((true, false), "700".to_owned(), ["locked", "plan"].map(str::to_owned).to_vec()));
    }

    /// The mode a folder's owner gives it as its own is written down to be opened up is the one it
    /// keeps, though the disk doesn't let what was written be cut off, at the daemon's next start
    /// either. (Fault: that was known to the daemon alone, so the next start gave the folder the mode
    /// it had before.)
    #[test]
    fn upload_recovery_goes_by_no_mode_taken_back() {
        let (engine, _dir) = fixture();
        let inbox = engine.home_dir.join(INBOX).canonicalize().unwrap();
        let locked = inbox.join("locked");
        let set_mode = |path: &Path, mode| fs::set_permissions(path, std::os::unix::fs::PermissionsExt::from_mode(mode)).unwrap();
        fs::create_dir(&locked).unwrap();
        set_mode(&locked, 0o500);
        let dest = Home::open(&engine.home_dir).unwrap().find(INBOX, true).unwrap();
        let holder = Holder::taking(&engine, &dest).unwrap();
        fs::write(inbox.join(&holder.stage.name).join("plan"), "plan").unwrap();
        let (own, mut given) = (locked.clone(), false);
        let watched = disk_calls::watch(&engine.state_dir, move |call, _| {
            if call == DiskCall::Write && !std::mem::replace(&mut given, true) {
                set_mode(&own, 0o700);
            }
            if call == DiskCall::Cut { Err(io::Error::from_raw_os_error(libc::EIO)) } else { Ok(()) }
        });
        let opened = holder.record.open_up(b"locked".to_vec(), &OwnFolder::open_at(dest.fd.as_raw_fd(), c"locked").unwrap());
        assert!(!matches!(opened, Ok(true)), "{opened:?}");
        ended(&holder);
        std::mem::forget(holder);
        recover(&engine);
        drop(watched);
        assert_eq!((format!("{:o}", fs::metadata(&locked).unwrap().mode() & 0o777), names(&inbox)), ("700".to_owned(), ["locked", "plan"].map(str::to_owned).to_vec()));
        assert_eq!(names(&engine.state_dir.join(RECOVERY_DIR)).len(), 0);
    }

    /// What stays of a folder its owner can't change, whose items were being removed, is on the
    /// disk with that folder's own mode before what says so goes; where the disk fails then, that
    /// waits for the next start. Where all of it goes, no more than that is waited for. (Fault: it
    /// went with nothing written through, so a power cut could leave the folder open, or an item
    /// under a hidden name, with no word of either.)
    #[test]
    fn what_stays_of_a_folder_is_on_the_disk_before_its_record_goes() {
        let mut ends = Vec::new();
        for (goes, fails) in [(false, false), (false, true), (true, false)] {
            let (engine, _dir) = fixture();
            let (inbox, records) = (engine.home_dir.join(INBOX), engine.state_dir.join(RECOVERY_DIR));
            let trip = inbox.join("Trip");
            fs::create_dir(&trip).unwrap();
            fs::write(trip.join("note"), "mine").unwrap();
            fs::set_permissions(&trip, std::os::unix::fs::PermissionsExt::from_mode(0o500)).unwrap();
            let dest = Home::open(&engine.home_dir).unwrap().find(INBOX, true).unwrap();
            let tree = Tree::of(&dest.fd, c"Trip").unwrap();
            let holder = Holder::taking(&engine, &dest).unwrap();
            let written = Arc::new(std::sync::Mutex::new(Vec::new()));
            let (seen, said) = (written.clone(), records.clone());
            let watched = disk_calls::watch(&inbox, move |call, _| {
                if matches!(call, DiskCall::Sync | DiskCall::SyncDisk) {
                    let mode = fs::metadata(&trip).map(|st| format!("{:o}", st.mode() & 0o777)).unwrap_or_default();
                    seen.lock().unwrap().push((call == DiskCall::SyncDisk, mode, names(&said).len()));
                }
                if fails && call == DiskCall::SyncDisk { Err(io::Error::from_raw_os_error(libc::EIO)) } else { Ok(()) }
            });
            assert_eq!(remove_known(&holder.fd, (&dest.fd, c"Trip"), &mut Going { record: Some(&holder.record), ..Going::of(&tree, &mut |_, _, _| goes.then_some(None)) }), goes);
            drop(holder);
            drop(watched);
            ends.push((written.lock().unwrap().clone(), names(&records).len()));
            recover(&engine);
            assert_eq!((names(&inbox), names(&records)), (if goes { Vec::new() } else { vec!["Trip".to_owned()] }, Vec::new()));
        }
        let stays = || vec![(true, "500".to_owned(), 1)];
        assert_eq!(ends, [(stays(), 0), (stays(), 1), (vec![(false, String::new(), 1)], 0)]);
    }

    /// A file deep in a folder is back in it at the daemon's next start where the daemon ended
    /// with it taken out; and beside another that has the folder's name by then, which is left
    /// as it is. A folder its owner can't change by then has its own mode after, at the start
    /// after that where the disk fails to give it back, also one mounted again by then; and the one
    /// its owner gives it as it is about to be opened up. (Faults: it was put beside its own
    /// folder, under another name where its own was taken there; and into whatever folder had
    /// that name; and that one was `0700` for good, or its owner couldn't open it up for good.)
    #[test]
    fn a_file_taken_out_of_a_folder_comes_back_into_it() {
        let ends = [(false, false, false), (false, true, false), (false, true, true), (true, false, false)].map(|(replaced, locked, given)| taken_out_of_a_folder(replaced, locked, given));
        assert_eq!(ends, [None, Some("500"), Some("700"), None].map(|mode| (mode.map(str::to_owned), 0)));
    }

    /// One such start: the folder `replaced` by another, or `locked`, and `given` another mode by its
    /// owner as it is about to be opened up. The mode a locked one then has, and how many records
    /// are left.
    fn taken_out_of_a_folder(replaced: bool, locked: bool, given: bool) -> (Option<String>, usize) {
        let (engine, _dir) = fixture();
        let inbox = engine.home_dir.join(INBOX);
        fs::create_dir_all(inbox.join("Trip/Sub")).unwrap();
        for file in ["plan", "Trip/Sub/plan", "Trip/Sub/taken"] {
            fs::write(inbox.join(file), file).unwrap();
        }
        let dest = Home::open(&engine.home_dir).unwrap().find(INBOX, true).unwrap();
        let tree = Tree::of(&dest.fd, c"Trip").unwrap();
        let holder = Holder::taking(&engine, &dest).unwrap();
        // (None goes, and another has its name by then: it is still out as the daemon ends.)
        let mut may = |path: &[u8], _: (&OwnedFd, &CStr), _: bool| {
            fs::write(inbox.join("Trip").join(OsStr::from_bytes(&path[1..])), "another").unwrap();
            None
        };
        assert!(!remove_known(&holder.fd, (&dest.fd, c"Trip"), &mut Going { record: Some(&holder.record), ..Going::of(&tree, &mut may) }));
        fs::remove_file(inbox.join("Trip/Sub/plan")).unwrap();
        ended(&holder);
        std::mem::forget(holder);
        if replaced {
            fs::rename(inbox.join("Trip/Sub"), inbox.join("Trip/Mine")).unwrap();
            fs::create_dir(inbox.join("Trip/Sub")).unwrap();
        }
        let mode = locked.then(|| {
            let sub = inbox.join("Trip/Sub");
            let set_mode = |path: &Path, mode| fs::set_permissions(path, std::os::unix::fs::PermissionsExt::from_mode(mode)).unwrap();
            set_mode(&sub, 0o500);
            mounted_again(&engine);
            let (own, mut writes) = (sub.clone(), 0);
            let as_noted = disk_calls::watch(&engine.state_dir, move |call, _| {
                writes += usize::from(call == DiskCall::Write);
                if given && writes == 1 {
                    set_mode(&own, 0o700);
                }
                Ok(())
            });
            let watched = disk_calls::watch(&inbox, move |call, _| if call == DiskCall::Shut && !given { Err(io::Error::from_raw_os_error(libc::EIO)) } else { Ok(()) });
            recover(&engine);
            drop((as_noted, watched));
            recover(&engine);
            let mode = fs::metadata(&sub).unwrap().mode() & 0o777;
            set_mode(&sub, 0o700);
            format!("{mode:o}")
        });
        recover(&engine);
        if replaced {
            assert_eq!(names(&inbox.join("Trip")), ["Mine", "Sub", "Sub 2"]);
            assert_eq!((names(&inbox.join("Trip/Sub")), names(&inbox.join("Trip/Sub 2"))), (Vec::new(), ["plan", "taken"].map(str::to_owned).to_vec()));
            return (mode, names(&engine.state_dir.join(RECOVERY_DIR)).len());
        }
        let read = |file: &str| fs::read_to_string(inbox.join(file)).unwrap_or_default();
        assert_eq!((names(&inbox), names(&inbox.join("Trip/Sub"))), (vec!["Trip".to_owned(), "plan".to_owned()], ["plan", "taken", "taken 2"].map(str::to_owned).to_vec()));
        assert_eq!([read("plan"), read("Trip/Sub/plan"), read("Trip/Sub/taken 2")], ["plan", "Trip/Sub/plan", "Trip/Sub/taken"]);
        (mode, names(&engine.state_dir.join(RECOVERY_DIR)).len())
    }

    /// The record of what is taken out of its folders is read whole at the daemon's next start,
    /// though the disk had room for part of a line of it alone: what was written after that brings
    /// a file back. (Fault: the next line went on where that part ended, and nothing could be read
    /// of either, nor of the record from then on.)
    #[test]
    fn a_record_the_disk_had_no_room_for_brings_back_what_came_after() {
        let (engine, _dir) = fixture();
        let inbox = engine.home_dir.join(INBOX);
        for folder in ["one", "two"] {
            fs::create_dir_all(inbox.join("Trip").join(folder)).unwrap();
            fs::write(inbox.join("Trip").join(folder).join("note"), "mine").unwrap();
        }
        let dest = Home::open(&engine.home_dir).unwrap().find(INBOX, true).unwrap();
        let tree = Tree::of(&dest.fd, c"Trip").unwrap();
        let holder = Holder::taking(&engine, &dest).unwrap();
        let mut lines = 0;
        // (`Trip`'s own line is the first.)
        let watched = disk_calls::watch(&engine.state_dir, move |call, record| {
            lines += usize::from(call == DiskCall::Write);
            if call != DiskCall::Write || lines != 2 {
                return Ok(());
            }
            OpenOptions::new().append(true).open(record).unwrap().write_all(b"{\"emptied\":{\"pa").unwrap();
            Err(io::Error::from_raw_os_error(libc::ENOSPC))
        });
        let mut out = Vec::new();
        // (None goes, and another has its name by then: it is still out as the daemon ends.)
        let mut may = |path: &[u8], _: (&OwnedFd, &CStr), _: bool| {
            out.push(inbox.join("Trip").join(OsStr::from_bytes(&path[1..])));
            fs::write(out.last().unwrap(), "another").unwrap();
            None
        };
        assert!(!remove_known(&holder.fd, (&dest.fd, c"Trip"), &mut Going { record: Some(&holder.record), ..Going::of(&tree, &mut may) }));
        drop(watched);
        assert_eq!(out.len(), 1, "one folder's line had no room, and the other's had");
        fs::remove_file(&out[0]).unwrap();
        ended(&holder);
        std::mem::forget(holder);
        recover(&engine);
        assert_eq!(names(&inbox), ["Trip"]);
        assert_eq!(["one", "two"].map(|folder| fs::read_to_string(inbox.join("Trip").join(folder).join("note")).unwrap_or_default()), ["mine", "mine"]);
        assert!(names(&engine.state_dir.join(RECOVERY_DIR)).is_empty());
    }

    /// A copy taken back, for its disk couldn't keep it, has another file put at its name right
    /// then, and the daemon ends with that one taken out: it has its name again at the next
    /// start. (Fault: it went with what was left of the copy.)
    #[test]
    fn a_file_taken_out_in_a_copys_place_comes_back() {
        let (engine, _dir) = fixture();
        let inbox = engine.home_dir.join(INBOX).canonicalize().unwrap();
        let dest = Home::open(&engine.home_dir).unwrap().find(INBOX, true).unwrap();
        let mut holder = Holder::make(&engine, &dest).unwrap();
        fs::write(inbox.join(&holder.stage.name).join("note"), "copy").unwrap();
        let mut made = Tree::of(&holder.fd, c"note").unwrap();
        holder.publish(c"note", c"note", &mut made).unwrap();
        let note = inbox.join("note");
        // (It isn't the copy, so it goes back: which fails here, as if the daemon had ended.)
        let watched = disk_calls::watch(&inbox, move |call, path| {
            if call == DiskCall::Rename && path == note {
                fs::write(note.with_file_name("new"), "another").unwrap();
                fs::rename(note.with_file_name("new"), &note).unwrap();
            }
            if call == DiskCall::Rename && path != note { Err(io::ErrorKind::Other.into()) } else { Ok(()) }
        });
        assert!(!holder.take_back(c"note", &made, &mut |_, _, _| Some(None)));
        drop(watched);
        assert_eq!(names(&inbox), [holder.stage.name.clone()]);
        ended(&holder);
        std::mem::forget(holder);
        recover(&engine);
        assert_eq!(names(&inbox), ["note"]);
        assert_eq!(fs::read_to_string(inbox.join("note")).unwrap(), "another");
    }

    /// A folder the daemon can't open as it starts keeps its record: the file hidden in it, one
    /// an upload replaced or one taken out to go for good, has its name again once it can.
    /// (Fault: the record was removed, and with it the only word of where the file was.)
    #[test]
    fn upload_recovery_waits_for_a_folder_it_cannot_open() {
        // SAFETY: no arguments, no failure.
        if unsafe { libc::geteuid() } == 0 {
            return;
        }
        for replaced in [true, false] {
            let (engine, _dir) = fixture();
            let inbox = &engine.home_dir.join(INBOX);
            if replaced {
                replaced_and_cut_short(&engine, b"");
            } else {
                let dest = Home::open(&engine.home_dir).unwrap().find(INBOX, true).unwrap();
                let holder = Holder::taking(&engine, &dest).unwrap();
                fs::write(inbox.join(&holder.stage.name).join("notes.txt"), "original").unwrap();
                ended(&holder);
                std::mem::forget(holder);
            }
            let away = engine.home_dir.join("away");
            fs::set_permissions(inbox, std::os::unix::fs::PermissionsExt::from_mode(0o600)).unwrap();
            recover(&engine);
            fs::set_permissions(inbox, std::os::unix::fs::PermissionsExt::from_mode(0o700)).unwrap();
            // (Nor while another folder has its place: a disk not mounted yet.)
            fs::rename(inbox, &away).unwrap();
            fs::create_dir(inbox).unwrap();
            recover(&engine);
            fs::remove_dir(inbox).unwrap();
            recover(&engine);
            fs::rename(&away, inbox).unwrap();
            recover(&engine);
            assert_eq!((names(inbox), fs::read(inbox.join("notes.txt")).ok().as_deref()), (vec!["notes.txt".to_owned()], Some(b"original".as_slice())), "replaced {replaced}");
            assert!(names(&engine.state_dir.join(RECOVERY_DIR)).is_empty());
        }
    }

    #[test]
    fn upload_startup_cleans_only_recorded_names_that_are_still_the_same_files() {
        let (engine, dir) = fixture();
        let home = Home::open(&engine.home_dir).unwrap();
        let dest = home.find("", true).unwrap();
        let mut held = Recovery::start(&engine, &dest).unwrap();
        let first = stage(&dest, &wire::Kind::Folder).unwrap();
        held.add(&first).unwrap();
        let other = stage(&dest, &wire::Kind::File { size: 2, executable: 0 }).unwrap();
        held.add(&other).unwrap();
        held.file.sync_all().unwrap();
        fs::write(engine.home_dir.join(&first.name).join("staged"), b"data").unwrap();
        let record = held.path.clone();
        let reused = engine.home_dir.join(&other.name);
        fs::rename(&reused, engine.home_dir.join("held elsewhere")).unwrap();
        fs::write(&reused, b"someone else").unwrap();
        let unrecorded = stage(&dest, &wire::Kind::Folder).unwrap();
        recover(&engine);
        assert!(engine.home_dir.join(&first.name).exists(), "the live batch was still locked");
        drop(held);
        drop(engine);
        let restarted = ArmadaEngine::open_in(dir.join("state"), dir.join("d.sock"), dir.join("home"), "dana".into(), dir.join("r")).unwrap();
        crate::engine::files::sweep_at_start(&restarted);
        assert!(!restarted.home_dir.join(&first.name).exists());
        assert_eq!(fs::read(reused).unwrap(), b"someone else");
        assert!(restarted.home_dir.join(unrecorded.name).exists());
        assert!(!record.exists());
    }

    #[test]
    fn upload_refuses_an_over_depth_manifest_and_a_batch_that_exceeds_free_room() {
        let (engine, _dir) = fixture();
        let mut host = Client::start(&engine);
        let deep = vec!["a"; wire::MAX_DEPTH + 1].join("/");
        host.ask(wire::Ask::Entry(file(0, deep, b"")));
        assert!(matches!(host.reply(), wire::Reply::Refused { code, error } if code == "upload_limit" && error.contains("folder levels")));
        host.eof();

        let home = Home::open(&engine.home_dir).unwrap();
        let dest = home.find(INBOX, true).unwrap();
        let key = format!("home-upload:{}", dest.st.st_dev);
        let _reservation = engine.files.hold(key, 0, u64::MAX - wire::ROOM_KEPT, u64::MAX).unwrap();
        let mut host = Client::start(&engine);
        let entry = file(0, "too-large", b"x");
        assert!(host.manifest(vec![entry]).is_empty());
        host.choice(wire::Choice::Skip);
        assert!(matches!(host.reply(), wire::Reply::Refused { code, .. } if code == "disk_full"));
        host.eof();
        assert!(names(&engine.home_dir.join(INBOX)).is_empty());
    }
}
