//! RAR (read: RARLAB's own unpacker, built from its source, which reads
//! every RAR there is and makes none), a password asked for when one is
//! needed. Its entries go where `Sink` says, through the same checks.
//! The unpacker writes plain files only, each to a name the sink gave
//! it. It is told to pass over every link, hard link and copy of
//! another file, which it would resolve by its own rules, and the sink
//! makes those by the rules every other format has.
//!
//! The unpacker is reached through its C interface (`unrar_sys`), with
//! its two structures declared here as its `dll.hpp` packs them. The
//! `unrar` crate is kept for its error numbers and their wording.

use std::{
    collections::{HashMap, HashSet},
    ffi::{CString, c_char, c_int, c_uint},
    fs::{self, File},
    io,
    mem::offset_of,
    os::unix::ffi::OsStrExt,
    path::{Path, PathBuf},
    ptr,
    sync::atomic::{AtomicBool, Ordering},
};

use unrar::error::{Code, UnrarError, When};
use unrar_sys as sys;

use crate::{
    Control, Entry, EntryKind, Error, Result, safe_path,
    sink::{self, LINK_LIMIT, Sink},
    stopped_or,
};

fn rar_error(e: UnrarError) -> Error {
    match e.code {
        Code::MissingPassword => Error::Password(false),
        Code::BadPassword => Error::Password(true),
        Code::EOpen => Error::Bad("it can't be opened (a part of it missing?)".into()),
        _ => Error::Bad(e.to_string()),
    }
}

/// DOS's date and time (RAR's) as Unix time.
fn dos(t: u32) -> Option<i64> {
    let (date, time) = (t >> 16, t & 0xffff);
    let (y, m, d) = (1980 + (date >> 9) as i64, (date >> 5) & 0xf, date & 0x1f);
    if m == 0 || d == 0 {
        return None;
    }
    Some(crate::zipfmt::days_from_civil(y, m, d) * 86_400 + ((time >> 11) * 3600 + ((time >> 5) & 0x3f) * 60 + (time & 0x1f) * 2) as i64)
}

/// unrar's names for what an entry stands for (`FILE_SYSTEM_REDIRECT`
/// in its `headers.hpp`), and for the system that wrote it.
const SYMLINK: c_uint = 1;
const WINDOWS_SYMLINK: c_uint = 2;
const HARD_LINK: c_uint = 4;
const FILE_COPY: c_uint = 5;
const HOST_UNIX: c_uint = 3;

/// One of unrar's error numbers as ours.
fn failed(code: c_int, when: When) -> Error {
    rar_error(UnrarError::from(Code::from(code).unwrap_or(Code::Unknown), when))
}

/// A wide string of unrar's, up to its NUL.
fn text(wide: &[sys::WCHAR]) -> String {
    wide.iter().take_while(|c| **c != 0).map(|c| char::from_u32(*c as u32).unwrap_or(char::REPLACEMENT_CHARACTER)).collect()
}

/// `RARHeaderDataEx` as unrar's `dll.hpp` lays it out, packed to one
/// byte. `unrar_sys` declares its `HeaderDataEx` unpacked, which puts
/// every field after `file_attr` four bytes from where the unpacker
/// reads and writes it, so that one can't carry a redirection's name.
/// The fields nothing here reads are the bytes they take.
#[repr(C, packed)]
struct HeaderData {
    /// `ArcName`, `ArcNameW` and `FileName`.
    _names: [u8; 1024 + 4 * 1024 + 1024],
    filename_w: [sys::WCHAR; 1024],
    flags: c_uint,
    _pack_size: [c_uint; 2],
    unp_size: c_uint,
    unp_size_high: c_uint,
    host_os: c_uint,
    _file_crc: c_uint,
    file_time: c_uint,
    _unp_ver_and_method: [c_uint; 2],
    file_attr: c_uint,
    /// `CmtBuf`, a null pointer, and the three sizes after it.
    _comment: [u8; 8 + 3 * 4],
    /// `DictSize`, `HashType` and `Hash`.
    _hash: [u8; 4 + 4 + 32],
    redir_type: c_uint,
    redir_name: *mut sys::WCHAR,
    redir_name_size: c_uint,
    /// `DirTarget`, the three times, `ArcNameEx` and `FileNameEx` (null
    /// pointers) with their sizes, and `Reserved`.
    _rest: [u8; 4 + 6 * 4 + 2 * (8 + 4) + 982 * 4],
}

const _: () = assert!(size_of::<HeaderData>() == 14_340 && offset_of!(HeaderData, redir_name) == 10_348);

/// `RAROpenArchiveDataEx`, packed the same way. `unrar_sys` pads its
/// `OpenArchiveDataEx` before `comment_buffer_w`, where the unpacker
/// has the first half of that pointer: bytes Rust never set, which the
/// unpacker would write an archive's comment through when they aren't
/// zero.
#[repr(C, packed)]
struct OpenData {
    archive_name: *const c_char,
    archive_name_w: *const sys::WCHAR,
    open_mode: c_uint,
    open_result: c_uint,
    /// `CmtBuf`, a null pointer, and the three sizes after it.
    _comment: [u8; 8 + 3 * 4],
    flags: c_uint,
    /// `Callback` and `UserData`: no callback.
    _callback: [u8; 8 + 8],
    _op_flags: c_uint,
    comment_buffer_w: *mut sys::WCHAR,
    _reserved: [c_uint; 25],
}

const _: () = assert!(size_of::<OpenData>() == 176 && offset_of!(OpenData, flags) == 44 && offset_of!(OpenData, comment_buffer_w) == 68);

unsafe extern "C" {
    /// unrar's own two, declared again for the structures above. Both
    /// write into what they are given.
    fn RAROpenArchiveEx(data: *mut OpenData) -> *const sys::Handle;
    fn RARReadHeaderEx(handle: *const sys::Handle, header: *mut HeaderData) -> c_int;
}

/// What an entry's header says of it.
struct Header {
    name: String,
    dir: bool,
    encrypted: bool,
    size: u64,
    mtime: Option<i64>,
    /// Its Unix permissions and type, when a Unix wrote it.
    mode: Option<u32>,
    /// What it stands for: 0 for an entry of its own.
    redirect: c_uint,
    /// The name it stands for, when the header has one that fits.
    target: Option<String>,
}

impl Header {
    /// A file of its own, with its bytes in the archive: no folder, and
    /// nothing that stands for another name. (A Unix link counts as one
    /// of those whatever else its header says: RAR 4 keeps a link's
    /// target in its data, where only the unpacker would read it.)
    fn plain(&self) -> bool {
        self.redirect == 0 && !self.dir && !self.link()
    }

    fn link(&self) -> bool {
        self.mode.is_some_and(|mode| mode & libc::S_IFMT == libc::S_IFLNK)
    }
}

/// Unrar calls UCM_PROCESSDATA before each native output write. Preserve
/// our reason for stopping, since unrar reports only a user break.
struct Output<'a> {
    sink: &'a mut Sink,
    cancel: &'a AtomicBool,
    result: std::thread::Result<Result<()>>,
}

extern "C" fn check_block(message: c_uint, context: sys::LPARAM, _data: sys::LPARAM, count: sys::LPARAM) -> c_int {
    if message != sys::UCM_PROCESSDATA || context == 0 {
        // No requests for a password or another volume inside the unpacker.
        return -1;
    }
    // SAFETY: Raw::write registers this pointer only during the synchronous
    // RARProcessFile call. Unrar serially reports each block before writing it.
    let output = unsafe { &mut *(context as *mut Output<'_>) };
    if !matches!(output.result, Ok(Ok(()))) {
        return -1;
    }
    output.result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        if output.cancel.load(Ordering::Relaxed) {
            return Err(Error::Cancelled);
        }
        let n = u64::try_from(count).map_err(|_| io::Error::from(io::ErrorKind::FileTooLarge))?;
        output.sink.before_write(n).map_err(Error::Io)
    }));
    if matches!(output.result, Ok(Ok(()))) { 0 } else { -1 }
}

/// An archive open through unrar's C interface. Closed when dropped.
struct Raw(*const sys::Handle);

impl Drop for Raw {
    fn drop(&mut self) {
        // SAFETY: the handle is the one `RAROpenArchiveEx` gave, never
        // null, and it is closed here and nowhere else.
        unsafe { sys::RARCloseArchive(self.0) };
    }
}

impl Raw {
    /// The archive at `path`, to list (`RAR_OM_LIST`, where passing
    /// over an entry reads none of it) or to extract from. Only a plain
    /// file's output uses a callback. Unrar reports a missing password
    /// or volume through its error code.
    fn open(path: &Path, pw: Option<&str>, mode: c_uint) -> Result<Raw> {
        let name = CString::new(path.as_os_str().as_bytes()).map_err(io::Error::from)?;
        // (No RAR password holds a NUL.)
        let pw = pw.map(CString::new).transpose().map_err(|_| Error::Password(true))?;
        // (Every byte but the name and the mode zero, as the interface asks.)
        let mut data = OpenData {
            archive_name: name.as_ptr(),
            archive_name_w: ptr::null(),
            open_mode: mode,
            open_result: 0,
            _comment: [0; 20],
            flags: 0,
            _callback: [0; 16],
            _op_flags: 0,
            comment_buffer_w: ptr::null_mut(),
            _reserved: [0; 25],
        };
        // SAFETY: `data` has the unpacker's own layout (checked above)
        // and lives through the call, as does the NUL-ended name it
        // points to. The unpacker writes its answer into `data`.
        let handle = unsafe { RAROpenArchiveEx(&raw mut data) };
        // (Held before anything can return, so it is closed whatever follows.)
        let raw = (!handle.is_null()).then(|| Raw(handle));
        let (result, flags) = (data.open_result as c_int, data.flags);
        if result != sys::ERAR_SUCCESS {
            return Err(failed(result, When::Open));
        }
        let Some(raw) = raw else { return Err(failed(sys::ERAR_EOPEN, When::Open)) };
        if flags & sys::ROADF_VOLUME != 0 {
            return Err(Error::Unsupported("This RAR archive has more than one volume.".into()));
        }
        if let Some(pw) = &pw {
            // SAFETY: the handle is open, and the unpacker copies the
            // NUL-ended password before the call returns.
            unsafe { sys::RARSetPassword(raw.0, pw.as_ptr()) };
        }
        Ok(raw)
    }

    /// The next entry's header, or None at the archive's end.
    fn header(&mut self, cancel: &AtomicBool) -> Result<Option<Header>> {
        if cancel.load(Ordering::Relaxed) {
            return Err(Error::Cancelled);
        }
        // Room for the longest name a link can hold, one character more
        // to tell a longer one by, and the NUL.
        let mut target = [0 as sys::WCHAR; LINK_LIMIT + 2];
        // (All zero but the buffer, the reserved fields too, as the interface asks.)
        let mut h = HeaderData {
            _names: [0; 6144],
            filename_w: [0; 1024],
            flags: 0,
            _pack_size: [0; 2],
            unp_size: 0,
            unp_size_high: 0,
            host_os: 0,
            _file_crc: 0,
            file_time: 0,
            _unp_ver_and_method: [0; 2],
            file_attr: 0,
            _comment: [0; 20],
            _hash: [0; 40],
            redir_type: 0,
            redir_name: target.as_mut_ptr(),
            redir_name_size: target.len() as c_uint,
            _rest: [0; 3980],
        };
        // SAFETY: the handle is open. `h` has the unpacker's own layout
        // (checked above) and lives through the call, and the buffer it
        // points to is `target`, of the length given. The unpacker
        // writes into both, and `target` isn't reached through `h` after.
        match unsafe { RARReadHeaderEx(self.0, &raw mut h) } {
            sys::ERAR_SUCCESS => {}
            sys::ERAR_END_ARCHIVE => return Ok(None),
            code => return Err(failed(code, When::Read)),
        }
        // (Copied out: nothing may point into a packed structure.)
        let (name, named) = (h.filename_w, text(&target));
        Ok(Some(Header {
            name: text(&name),
            dir: h.flags & sys::RHDF_DIRECTORY != 0,
            encrypted: h.flags & sys::RHDF_ENCRYPTED != 0,
            size: u64::from(h.unp_size_high) << 32 | u64::from(h.unp_size),
            mtime: dos(h.file_time),
            mode: (h.host_os == HOST_UNIX).then_some(h.file_attr),
            redirect: h.redir_type,
            // (A name that fills the buffer was cut to fit: it is no name to use.)
            target: (h.redir_type != 0 && (1..=LINK_LIMIT).contains(&named.chars().count())).then_some(named),
        }))
    }

    fn skip(&mut self) -> Result<()> {
        // SAFETY: the handle is open. RAR_SKIP uses neither destination.
        match unsafe { sys::RARProcessFile(self.0, sys::RAR_SKIP, ptr::null(), ptr::null()) } {
            sys::ERAR_SUCCESS => Ok(()),
            code => Err(failed(code, When::Process)),
        }
    }

    /// Write a plain entry with unrar. Check the space before each block
    /// and the resulting file's type and link count before keeping it.
    fn write(&mut self, h: &Header, to: &Path, sink: &mut Sink, ctl: &Control) -> Result<()> {
        let path = CString::new(to.as_os_str().as_bytes()).map_err(io::Error::from)?;
        let mut output = Output { sink, cancel: ctl.cancel, result: Ok(Ok(())) };
        // SAFETY: the handle is open. The NUL-ended path and the exclusive
        // callback context stay live until RARProcessFile returns. Remove
        // the pointer before handling any error or resuming a panic.
        let code = unsafe {
            sys::RARSetCallback(self.0, Some(check_block), (&raw mut output) as sys::LPARAM);
            let code = sys::RARProcessFile(self.0, sys::RAR_EXTRACT, ptr::null(), path.as_ptr());
            sys::RARSetCallback(self.0, None, 0);
            code
        };
        match output.result {
            Ok(result) => result?,
            Err(panic) => std::panic::resume_unwind(panic),
        }
        match code {
            sys::ERAR_SUCCESS => {}
            // With readable headers, some RAR versions report a bad
            // password only when the encrypted entry fails its check.
            sys::ERAR_BAD_DATA if h.encrypted => return Err(Error::Password(true)),
            code => return Err(failed(code, When::Process)),
        }
        if !sink::seal(to)? {
            return Err(Error::Bad(format!("{} did not come out as a file of its own", h.name)));
        }
        if let Some(t) = h.mtime {
            sink::set_mtime(to, t);
        }
        ctl.advance(to.symlink_metadata()?.len())
    }
}

pub fn list(file: &File, pw: Option<&str>, cancel: &AtomicBool) -> Result<Vec<Entry>> {
    let path = crate::regular_file_path(file)?;
    let mut a = Raw::open(&path, pw, sys::RAR_OM_LIST)?;
    let mut out = Vec::new();
    while let Some(h) = a.header(cancel)? {
        a.skip()?;
        out.push(Entry { path: safe_path(&h.name), kind: if h.dir { EntryKind::Dir } else { EntryKind::File }, size: h.size, mode: None, mtime: h.mtime, encrypted: h.encrypted, name: h.name });
    }
    Ok(out)
}

/// What an extraction will need, read from the headers before anything
/// is written: the files that wanted copies and hard links stand for
/// and aren't wanted themselves, and how many bytes will be written.
fn needs(path: &Path, pw: Option<&str>, sink: &Sink, ctl: &Control) -> Result<(HashSet<PathBuf>, u64)> {
    let mut a = Raw::open(path, pw, sys::RAR_OM_LIST)?;
    let (mut sizes, mut stood_for, mut total) = (HashMap::new(), Vec::new(), 0u64);
    while let Some(h) = a.header(ctl.cancel)? {
        a.skip()?;
        let Some(name) = safe_path(&h.name) else { continue };
        let wanted = sink.map(name.clone()).is_some();
        if h.plain() {
            total = total.saturating_add(if wanted { h.size } else { 0 });
            sizes.entry(name).or_insert(h.size);
        } else if let (true, HARD_LINK | FILE_COPY, Some(target)) = (wanted, h.redirect, h.target.as_deref().and_then(safe_path)) {
            stood_for.push((target, h.redirect));
        }
    }
    let mut aside = HashSet::new();
    let mut linked = HashSet::new();
    for (target, redirect) in stood_for {
        ctl.check()?;
        let size = sizes.get(&target).copied().unwrap_or(0);
        let private = sink.map(target.clone()).is_none();
        // Its bytes are written once to keep aside, and once for each
        // entry that is a copy of it. (A hard link to a file that comes
        // out takes none.)
        if private && aside.insert(target.clone()) {
            total = total.saturating_add(size);
        }
        if redirect == FILE_COPY || private && linked.insert(target) {
            total = total.saturating_add(size);
        }
    }
    Ok((aside, total))
}

/// Where the unpacker wrote a plain file of the archive: under the name
/// the sink gave it, or in the stage's private folder.
enum Written {
    Out(PathBuf),
    Aside(PathBuf),
}

pub fn extract(file: &File, sink: &mut Sink, aside: &Path, pw: Option<&str>, ctl: &Control) -> Result<()> {
    let path = crate::regular_file_path(file)?;
    let (needed, total) = needs(&path, pw, sink, ctl)?;
    ctl.total(total);
    let mut a = Raw::open(&path, pw, sys::RAR_OM_EXTRACT)?;
    // The plain files written, by their path in the archive: the only
    // files a hard link or a copy can stand for. Those kept aside are
    // each under a number: no name from the archive is made there.
    let mut plain: HashMap<PathBuf, Written> = HashMap::new();
    let mut linked: HashMap<PathBuf, PathBuf> = HashMap::new();
    let mut aside_files = 0;
    while let Some(h) = a.header(ctl.cancel)? {
        let name = safe_path(&h.name);
        let Some(rel) = name.clone().and_then(|r| sink.map(r)) else {
            match name.filter(|name| h.plain() && needed.contains(name) && !plain.contains_key(name)) {
                // Not wanted, and what something wanted is a copy of.
                Some(name) => {
                    ctl.check()?;
                    if aside_files == 0 {
                        fs::create_dir(aside)?;
                    }
                    let to = aside.join(aside_files.to_string());
                    aside_files += 1;
                    a.write(&h, &to, sink, ctl)?;
                    plain.insert(name, Written::Aside(to));
                }
                None => a.skip()?,
            }
            continue;
        };
        ctl.item(&h.name)?;
        if h.plain() {
            let to = sink.file_path(&rel)?;
            a.write(&h, &to, sink, ctl)?;
            plain.extend(name.map(|name| (name, Written::Out(rel))));
            continue;
        }
        // Everything else is passed over in the unpacker and made here.
        a.skip()?;
        match (h.redirect, h.target.as_deref()) {
            (0, _) if h.dir && !h.link() => sink.dir(&rel, None, h.mtime)?,
            (SYMLINK, Some(target)) => sink.symlink(&rel, target),
            (WINDOWS_SYMLINK, Some(target)) => sink.symlink(&rel, target.replace('\\', "/")),
            // A hard link to, or a copy of, a plain file read before it
            // (where RAR puts it): one that came out, or one kept aside.
            // Never a copy or a link the sink made.
            (HARD_LINK | FILE_COPY, target) => {
                let from = match target.and_then(safe_path).and_then(|target| plain.get(&target)) {
                    Some(Written::Out(came_out)) => sink.written(came_out)?.map(|file| (file, Some(came_out))),
                    Some(Written::Aside(path)) => {
                        if h.redirect == HARD_LINK {
                            if let Some(first) = linked.get(path) {
                                sink.hardlink(&rel, first.clone());
                                continue;
                            }
                            linked.insert(path.clone(), rel.clone());
                        }
                        sink::open_plain(path)?.map(|file| (file, None))
                    }
                    None => None,
                };
                match from {
                    Some((_, Some(came_out))) if h.redirect == HARD_LINK => sink.hardlink(&rel, came_out.clone()),
                    // (Counted like any other file, so it can be stopped.)
                    Some((file, _)) => sink.file(&rel, &mut ctl.counted(file), h.mode, h.mtime).map_err(|e| stopped_or(e, ctl))?,
                    None => return Err(Error::Bad(format!("{} refers to {}, which isn't a file in it", h.name, target.unwrap_or("…")))),
                }
            }
            // (A junction, or a link with no target the header shows.)
            _ => {}
        }
    }
    Ok(())
}
