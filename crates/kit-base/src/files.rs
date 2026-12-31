//! Files as every app sees them: what kind a file is (by name, mode and,
//! for extension-less files, a sniff of its start), and sizes and times
//! formatted the Olo way.

use std::{ffi::OsStr, path::Path, time::SystemTime};

/// A file's name as a single-line label.
pub fn display_basename(name: &OsStr) -> String {
    let shown = name.to_string_lossy();
    if shown.contains(['\r', '\n']) { shown.replace("\r\n", " ").replace(['\r', '\n'], " ") } else { shown.into_owned() }
}

/// Drop the system number at the end of an error before putting the
/// reason into a translated sentence. The same words in a file name
/// inside the message stay as they are.
pub fn system_reason(message: &str) -> &str {
    if let Some((words, number)) = message.strip_suffix(')').and_then(|s| s.rsplit_once(" (os error "))
        && !words.is_empty()
        && number.parse::<i32>().is_ok()
    {
        words
    } else {
        message
    }
}

/// Where a save puts a file: a draft written beside its name, then put
/// under it by one of the roads the module describes.
pub mod entry;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Kind {
    Folder,
    Text,
    Image,
    Audio,
    Video,
    Archive,
    Pdf,
    Application,
    Executable,
    Document,
    /// Word processing (Word, Pages).
    WordDocument,
    /// Rich Text (.rtf).
    RichText,
    /// OpenDocument text (.odt).
    OpenDocumentText,
    Spreadsheet,
    Presentation,
    Font,
    /// A backup of Olo's settings (Preferences ▸ Backup).
    SettingsBackup,
    Drawing,
    Painting,
    Workbook,
    Recording,
    Comparison,
}

impl Kind {
    pub const ALL: [Self; 22] = [
        Self::Folder,
        Self::Text,
        Self::Image,
        Self::Audio,
        Self::Video,
        Self::Archive,
        Self::Pdf,
        Self::Application,
        Self::Executable,
        Self::Document,
        Self::WordDocument,
        Self::RichText,
        Self::OpenDocumentText,
        Self::Spreadsheet,
        Self::Presentation,
        Self::Font,
        Self::SettingsBackup,
        Self::Drawing,
        Self::Painting,
        Self::Workbook,
        Self::Recording,
        Self::Comparison,
    ];

    /// Documents previewed by their editors. Keep these separate from
    /// ordinary pictures and audio so Quick Look cannot edit the project.
    pub fn is_project(self) -> bool {
        matches!(self, Self::Drawing | Self::Painting | Self::Workbook | Self::Recording | Self::Comparison)
    }

    pub fn icon(self) -> &'static str {
        match self {
            Kind::Folder => "folder",
            Kind::Text => "text",
            Kind::Image => "image",
            Kind::Audio => "audio",
            Kind::Video => "video",
            Kind::Archive => "archive",
            Kind::Pdf => "pdf",
            Kind::Application => "application",
            Kind::Executable => "executable",
            Kind::Document => "document",
            Kind::WordDocument | Kind::RichText | Kind::OpenDocumentText => "word-document",
            Kind::Spreadsheet => "spreadsheet",
            Kind::Presentation => "presentation",
            Kind::Font => "font",
            Kind::SettingsBackup => "backup",
            Kind::Drawing => "ruler",
            Kind::Painting => "image",
            Kind::Workbook => "spreadsheet",
            Kind::Recording => "microphone",
            Kind::Comparison => "query",
        }
    }

    /// The noun shown in Kind columns. “Archive” also names a command.
    pub fn display_name(self) -> &'static str {
        if self == Self::Archive { crate::words::tr_keyed("File Archive", "Archive") } else { crate::words::tr(self.name()) }
    }

    pub fn name(self) -> &'static str {
        match self {
            Kind::Folder => "Folder",
            Kind::Text => "Text",
            Kind::Image => "Image",
            Kind::Audio => "Audio",
            Kind::Video => "Video",
            Kind::Archive => "Archive",
            Kind::Pdf => "PDF Document",
            Kind::Application => "Application",
            Kind::Executable => "Executable",
            Kind::Document => "Document",
            Kind::WordDocument => "Word Document",
            Kind::RichText => "Rich Text Document",
            Kind::OpenDocumentText => "OpenDocument Text",
            Kind::Spreadsheet => "Spreadsheet",
            Kind::Presentation => "Presentation",
            Kind::Font => "Font",
            Kind::SettingsBackup => "Olo Settings Backup",
            Kind::Drawing => "Drawing",
            Kind::Painting => "Painting",
            Kind::Workbook => "Workbook",
            Kind::Recording => "Audio Project",
            Kind::Comparison => "Saved Comparison",
        }
    }
}

/// Look up each name once during a sort, even in a folder of thousands of files.
pub fn kind_names() -> impl FnMut(Kind) -> &'static str {
    let mut names = [None; Kind::ALL.len()];
    move |kind: Kind| match names.get_mut(kind as usize) {
        Some(slot) => *slot.get_or_insert_with(|| kind.display_name()),
        None => kind.display_name(),
    }
}

/// Pure name-and-mode file classifier (never touches local disk): safe for
/// remote `rex://` entries, archives, and UI-thread painting.
pub fn kind_for_name(name: &str, is_dir: bool, mode: u32) -> Kind {
    if is_dir {
        return Kind::Folder;
    }
    let ext = Path::new(name).extension().map(|e| e.to_string_lossy().to_lowercase()).unwrap_or_default();
    // Executable scripts run when opened, so show them as executables.
    if mode & 0o111 != 0 && matches!(ext.as_str(), "sh" | "py" | "pl" | "rb" | "lua" | "") {
        return Kind::Executable;
    }
    match ext.as_str() {
        "txt" | "md" | "rs" | "toml" | "json" | "yaml" | "yml" | "c" | "h" | "cpp" | "hpp" | "py" | "sh" | "js" | "ts" | "html" | "css" | "xml" | "conf" | "ini" | "log" | "csv" | "go" | "java"
        | "lua" | "rb" | "desktop" => Kind::Text,
        "png" | "jpg" | "jpeg" | "jxl" | "gif" | "webp" | "bmp" | "tif" | "tiff" | "svg" | "heic" | "heif" | "hif" | "avif" | "ico" => Kind::Image,
        "mp3" | "flac" | "ogg" | "oga" | "wav" | "m4a" | "aac" | "opus" | "aiff" | "aif" => Kind::Audio,
        "mp4" | "mkv" | "webm" | "mov" | "avi" | "m4v" => Kind::Video,
        "zip" | "tar" | "gz" | "xz" | "bz2" | "zst" | "7z" | "rar" | "tgz" | "tbz2" | "tbz" | "txz" | "tzst" | "iso" | "cpio" | "rpm" | "deb" => Kind::Archive,
        "pdf" => Kind::Pdf,
        "docx" | "doc" | "pages" => Kind::WordDocument,
        "rtf" => Kind::RichText,
        "odt" => Kind::OpenDocumentText,
        "xlsx" | "xlsm" | "xlsb" | "xls" | "ods" | "numbers" => Kind::Spreadsheet,
        "pptx" | "ppsx" | "potx" | "ppt" | "odp" | "key" => Kind::Presentation,
        "ttf" | "otf" | "ttc" | "otc" | "woff" | "woff2" => Kind::Font,
        "tsv" => Kind::Text,
        "appimage" => Kind::Application,
        "olo-backup" => Kind::SettingsBackup,
        "olodraw" => Kind::Drawing,
        "olopaint" => Kind::Painting,
        "olotables" => Kind::Workbook,
        "olorec" => Kind::Recording,
        "olocompare" => Kind::Comparison,
        _ if mode & 0o111 != 0 => Kind::Executable,
        _ => Kind::Document,
    }
}

pub fn kind_for(path: &Path, is_dir: bool, mode: u32) -> Kind {
    if is_dir {
        return Kind::Folder;
    }
    let name = path.file_name().map(|n| n.to_string_lossy()).unwrap_or_default();
    let kind = kind_for_name(&name, false, mode);
    // Skip content sniffing for special files (FIFOs, sockets, devices) when
    // `mode` carries file-type bits; `sniff_text` also opens `O_NONBLOCK` and
    // checks the opened descriptor before reading.
    let fmt = mode & 0o170000;
    let may_be_regular = fmt == 0 || fmt == 0o100000;
    if kind == Kind::Document && may_be_regular && path.extension().is_none() && sniff_text(path) { Kind::Text } else { kind }
}

/// Extension-less regular files that look like text (README, Makefile, …).
/// Opens nonblocking and verifies the opened handle is a regular file so an
/// extensionless FIFO or device in a folder never blocks directory listing.
fn sniff_text(path: &Path) -> bool {
    use std::io::Read;
    let mut opts = std::fs::OpenOptions::new();
    opts.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.custom_flags(libc::O_NONBLOCK);
    }
    let Ok(mut f) = opts.open(path) else { return false };
    let Ok(meta) = f.metadata() else { return false };
    if !meta.is_file() {
        return false;
    }
    let mut buf = [0u8; 512];
    let n = f.read(&mut buf).unwrap_or(0);
    n > 0 && std::str::from_utf8(&buf[..n]).is_ok() && !buf[..n].contains(&0)
}

/// Several files chosen, put in the order they're handed to a program:
/// by name as lists sort them ([`natural_cmp`]: "Shot 2" before "Shot
/// 10"), files of one name by when they were made, oldest first (when
/// last changed, where the file system doesn't say), then by where they
/// are. Whatever order they were clicked in: a row of screenshots added
/// to a message comes out in sequence (Ben, 2026-11-18).
pub fn in_handing_order(paths: &mut [std::path::PathBuf]) {
    let name = |p: &std::path::Path| p.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    let made = |p: &std::path::Path| std::fs::metadata(p).ok().and_then(|m| m.created().or_else(|_| m.modified()).ok());
    let mut keyed: Vec<(String, Option<std::time::SystemTime>, std::path::PathBuf)> = paths.iter().map(|p| (name(p), made(p), p.clone())).collect();
    keyed.sort_by(|a, b| natural_cmp(&a.0, &b.0).then_with(|| a.1.cmp(&b.1)).then_with(|| a.2.cmp(&b.2)));
    for (slot, (.., path)) in paths.iter_mut().zip(keyed) {
        *slot = path;
    }
}

/// Make one comparator for a list in the chosen language. A stable sort
/// preserves the order of equal names, including “2” and “02”.
#[cfg(feature = "collation")]
pub fn name_comparison(language: &str) -> impl Fn(&str, &str) -> std::cmp::Ordering {
    use icu_collator::{Collator, CollatorPreferences, preferences::CollationNumericOrdering};
    let mut prefs = language.parse::<icu_locale_core::Locale>().map(CollatorPreferences::from).unwrap_or_default();
    prefs.numeric_ordering = Some(CollationNumericOrdering::True);
    let collator = Collator::try_new(prefs, Default::default()).ok();
    move |a, b| match &collator {
        Some(c) => c.compare(a, b),
        None => natural_cmp(a, b),
    }
}

/// Names in the order people expect: ignoring case, and runs of digits
/// by their value ("file-2" before "file-10", "cpuhp/9" before
/// "cpuhp/10"), as Finder and modern file managers sort. Equal names
/// otherwise (leading zeros, case) fall back to plain order.
pub fn natural_cmp(a: &str, b: &str) -> std::cmp::Ordering {
    use std::cmp::Ordering;
    let (mut x, mut y) = (a.chars().peekable(), b.chars().peekable());
    loop {
        match (x.peek().copied(), y.peek().copied()) {
            (None, None) => return a.cmp(b),
            (None, Some(_)) => return Ordering::Less,
            (Some(_), None) => return Ordering::Greater,
            (Some(c), Some(d)) if c.is_ascii_digit() && d.is_ascii_digit() => {
                // Each run of digits as a number: without its leading
                // zeros, the longer is the bigger, else digit by digit.
                let run = |it: &mut std::iter::Peekable<std::str::Chars>| {
                    let mut digits = String::new();
                    while let Some(&c) = it.peek().filter(|c| c.is_ascii_digit()) {
                        digits.push(c);
                        it.next();
                    }
                    digits.trim_start_matches('0').to_owned()
                };
                let (m, n) = (run(&mut x), run(&mut y));
                let o = m.len().cmp(&n.len()).then_with(|| m.cmp(&n));
                if o != Ordering::Equal {
                    return o;
                }
            }
            (Some(c), Some(d)) => {
                let o = c.to_lowercase().cmp(d.to_lowercase());
                if o != Ordering::Equal {
                    return o;
                }
                x.next();
                y.next();
            }
        }
    }
}

/// What Chrome writes a download to until it is done (`NAME.crdownload`,
/// renamed to `NAME` then): Tracker shows such a file as being written,
/// under the name it will have.
pub const DOWNLOADING: &str = ".crdownload";

/// The extended attribute a file being written carries with the size it
/// will be, in bytes (decimal digits): olo-chrome marks Chrome's
/// downloads so, and Tracker shows how far along they are.
pub const EXPECTED_SIZE: &str = "user.olo.expected_size";

/// The size `path` will be, if it is being written and says
/// ([`EXPECTED_SIZE`]).
pub fn expected_size(path: &Path) -> Option<u64> {
    use std::os::unix::ffi::OsStrExt;
    let (path, name) = (std::ffi::CString::new(path.as_os_str().as_bytes()).ok()?, std::ffi::CString::new(EXPECTED_SIZE).ok()?);
    let mut buf = [0u8; 24];
    // SAFETY: two C strings and a buffer of the length given, alive for the call.
    let n = unsafe { libc::getxattr(path.as_ptr(), name.as_ptr(), buf.as_mut_ptr().cast(), buf.len()) };
    std::str::from_utf8(buf.get(..usize::try_from(n).ok()?)?).ok()?.trim().parse().ok()
}

/// A file marked with [`EXPECTED_SIZE`]: its device and inode, which
/// stay with it through a rename.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Marked {
    dev: u64,
    ino: u64,
}

/// `path` itself, never a link's file, opened to read its attributes:
/// a plain file (not a pipe that would wait for a writer), and which
/// one it is.
fn plain_file(path: &Path) -> Option<(std::fs::File, Marked)> {
    use std::os::unix::fs::{MetadataExt as _, OpenOptionsExt as _};
    let file = std::fs::File::options().read(true).custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK).open(path).ok()?;
    let meta = file.metadata().ok().filter(std::fs::Metadata::is_file)?;
    Some((file, Marked { dev: meta.dev(), ino: meta.ino() }))
}

/// Mark the file at `path` (not one a link there leads to), being
/// written, with the size it will be ([`EXPECTED_SIZE`]): which file it
/// marked, once it has.
pub fn set_expected_size(path: &Path, size: u64) -> Option<Marked> {
    use std::os::fd::AsRawFd as _;
    let (file, marked) = plain_file(path)?;
    let (name, value) = (std::ffi::CString::new(EXPECTED_SIZE).ok()?, size.to_string());
    // SAFETY: an open descriptor, a C string and a buffer of the length given, alive for the call.
    let set = unsafe { libc::fsetxattr(file.as_raw_fd(), name.as_ptr(), value.as_ptr().cast(), value.len(), 0) } == 0;
    set.then_some(marked)
}

/// Take [`EXPECTED_SIZE`] off the file at `path`, written whole now,
/// when it is the one `marked` (renamed since, as a download is when it
/// is done): the mark is only for a file being written. Never off a
/// file a link there leads to, or another put in its place.
pub fn clear_expected_size(path: &Path, marked: Marked) {
    use std::os::fd::AsRawFd as _;
    let Some((file, found)) = plain_file(path) else { return };
    let Ok(name) = std::ffi::CString::new(EXPECTED_SIZE) else { return };
    if found == marked {
        // SAFETY: an open descriptor and a C string, alive for the call.
        unsafe { libc::fremovexattr(file.as_raw_fd(), name.as_ptr()) };
    }
}

/// Which file a name holds, as a save checks it: the file itself (its
/// device and inode), how long it is, and when it was last written. Not
/// when anything of it last changed: a second name given to the file
/// moves that time, and so does an attribute written alone.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Identity {
    pub dev: u64,
    pub ino: u64,
    pub size: u64,
    /// The time of last writing: seconds and nanoseconds since 1970.
    pub written: (i64, i64),
}

impl Identity {
    pub fn of(meta: &std::fs::Metadata) -> Identity {
        use std::os::unix::fs::MetadataExt as _;
        Identity { dev: meta.dev(), ino: meta.ino(), size: meta.size(), written: (meta.mtime(), meta.mtime_nsec()) }
    }

    /// The plain file at `path` itself (a link there not followed):
    /// None when nothing is there, or something that isn't a plain file.
    pub fn at(path: &Path) -> std::io::Result<Option<Identity>> {
        match std::fs::symlink_metadata(path) {
            Ok(meta) => Ok(meta.is_file().then(|| Identity::of(&meta))),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e),
        }
    }
}

/// Where a name chosen for a save leads: its entry, a name in a real
/// folder, or a link there to nothing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Entry {
    /// The folder's links followed, and a link at the name too: the
    /// folder and the name a save checks and writes.
    At(std::path::PathBuf),
    /// A link to a file that isn't there.
    Dangling,
}

/// `path`'s entry ([`Entry`]): what a save writes is the file a link
/// leads to, never the link, and the same file reached by two roads
/// (a linked folder, a link to it) is one entry.
pub fn entry(path: &Path) -> std::io::Result<Entry> {
    let Some(name) = path.file_name() else { return Err(std::io::ErrorKind::InvalidInput.into()) };
    match std::fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_symlink() => match std::fs::canonicalize(path) {
            Ok(real) => Ok(Entry::At(real)),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Entry::Dangling),
            Err(e) => Err(e),
        },
        Ok(_) | Err(_) => {
            let folder = path.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or(Path::new("."));
            Ok(Entry::At(std::fs::canonicalize(folder)?.join(name)))
        }
    }
}

/// The unit on a size in a window. The source decides how many bytes
/// it means. Files count 1024 bytes per KB, Kache counts 1000.
#[derive(Clone, Copy)]
pub enum SizeUnit {
    Kilobyte,
    Megabyte,
    Gigabyte,
    Terabyte,
}

impl SizeUnit {
    /// A figure and its unit, both in the window's language.
    pub fn format(self, amount: f64, places: usize) -> String {
        let figure = crate::numbers::fixed(amount, places);
        match self {
            Self::Kilobyte => crate::tr!("{} KB", figure),
            Self::Megabyte => crate::tr!("{} MB", figure),
            Self::Gigabyte => crate::tr!("{} GB", figure),
            Self::Terabyte => crate::tr!("{} TB", figure),
        }
    }
}

/// Both figures in a transfer use the total's unit, even when the
/// first is too small to reach it on its own.
pub fn format_progress(done: u64, total: u64) -> String {
    let Some((scale, unit)) = size_unit(total) else {
        return crate::tr!("{} of {}", crate::numbers::integer(done), byte_count(total));
    };
    let done = done as f64 / scale as f64;
    let total = total as f64 / scale as f64;
    crate::tr!("{} of {}", crate::numbers::fixed(done, usize::from(done < 10.0)), unit.format(total, usize::from(total < 10.0)))
}

fn size_unit(n: u64) -> Option<(u64, SizeUnit)> {
    use SizeUnit::*;
    // At 1023.5 of the smaller unit the displayed count rounds to
    // 1024. Promote it then. Bytes are exact, so keep all 1023 of them.
    [(1 << 40, Terabyte), (1 << 30, Gigabyte), (1 << 20, Megabyte), (1 << 10, Kilobyte)].into_iter().find(|&(scale, _)| n >= scale - scale / 2048)
}

/// An exact size, even when shown alongside a rounded one in Get Info.
pub fn byte_count(n: u64) -> String {
    crate::words::grouped_count(n, "1 byte", "{n} bytes")
}

pub fn format_size(n: u64) -> String {
    let Some((scale, unit)) = size_unit(n) else { return byte_count(n) };
    let v = n as f64 / scale as f64;
    unit.format(v, usize::from(v < 100.0))
}

/// A transfer rate in bytes per second. A small positive sample reads
/// as less than a kilobyte even when it is a fraction of one byte.
pub fn format_rate(bytes_per_second: f64) -> String {
    if bytes_per_second < 1024.0 { crate::tr!("{} KB/s", if bytes_per_second > 0.0 { "<1" } else { "0" }) } else { crate::tr!("{}/s", format_size(bytes_per_second as u64)) }
}

/// Include this in a cached row that shows a file date. The clock
/// preference changes the text, the passage of time does not.
pub fn time_format() -> (&'static str, bool) {
    (crate::words::current().code, crate::clock::twenty_four_hour())
}

pub fn format_time(t: Option<SystemTime>) -> String {
    let Some(t) = t else { return String::new() };
    let Some((date, time)) = format_time_parts(t) else { return "—".to_owned() };
    crate::clock::with_time(&date, &time)
}

/// The date and clock of a file timestamp, for a view that needs two lines.
pub fn format_time_parts(t: SystemTime) -> Option<(String, String)> {
    let seconds = match t.duration_since(SystemTime::UNIX_EPOCH) {
        Ok(after) => after.as_secs() as i64,
        // One nanosecond before the epoch belongs to the last second of 1969.
        Err(before) => (-(before.duration().as_nanos() as i128)).div_euclid(1_000_000_000) as i64,
    };
    crate::clock::full_parts(seconds, crate::clock::twenty_four_hour())
}

#[cfg(test)]
mod tests {
    #[cfg(feature = "collation")]
    #[test]
    fn name_comparison_follows_the_language_and_keeps_numeric_ties_in_place() {
        let sorted = |language, mut names: [&'static str; 4]| {
            let compare = super::name_comparison(language);
            names.sort_by(|a, b| compare(a, b));
            names
        };
        let letters = ["Ö", "Z", "Ä", "Å"];
        assert_eq!([sorted("de", letters), sorted("sv", letters), sorted("ja", ["い", "ア", "う", "え"])], [["Å", "Ä", "Ö", "Z"], ["Z", "Å", "Ä", "Ö"], ["ア", "い", "う", "え"]]);
        assert_eq!(sorted("de", ["A10", "A2", "A02", "A1"]), ["A1", "A2", "A02", "A10"]);
    }

    #[test]
    fn files_before_1970_keep_the_right_day_and_minute() {
        use std::time::{Duration, UNIX_EPOCH};
        crate::test_language::in_language("de", || {
            let tick = Duration::from_nanos(1);
            let minute = Duration::from_secs(60);
            crate::clock::set_twenty_four_hour(false);
            for ago in [tick, minute] {
                assert_eq!(super::format_time(Some(UNIX_EPOCH - ago)), "31. Dez. 1969, 11:59 PM");
            }
            crate::clock::set_twenty_four_hour(true);
            assert_eq!(super::format_time(Some(UNIX_EPOCH - minute - tick)), "31. Dez. 1969, 23:58");
            assert_eq!(super::format_time(Some(UNIX_EPOCH - Duration::from_secs(315_619_200))), "1. Jan. 1960, 00:00");
            assert_eq!(super::format_time(Some(UNIX_EPOCH)), "1. Jan. 1970, 00:00");
        });
    }

    #[test]
    fn locale_figures_in_size_and_progress_columns() {
        use super::{format_progress, format_size};
        crate::test_language::in_language("de", || {
            assert_eq!(format_size(0), "0 Byte");
            assert_eq!(format_size(1024), "1,0 KB");
            assert_eq!(format_progress(1536, 10240), "1,5 von 10 KB");
            for (code, zero, one, two, five) in
                [("fr", "0 octet", "1 octet", "2 octets", "5 octets"), ("ru", "0 байт", "1 байт", "2 байта", "5 байт"), ("ja", "0バイト", "1バイト", "2バイト", "5バイト")]
            {
                crate::words::set(code);
                assert_eq!([0, 1, 2, 5].map(format_size), [zero, one, two, five]);
            }
            assert_eq!(format_progress(1, 2), "1 / 2バイト");
            crate::words::set("fr");
            assert_eq!(format_size(1_048_064), "1,0 Mo");
            assert_eq!(format_progress(1 << 29, 1 << 30), "0,5 sur 1,0 Go");
            crate::words::set("ru");
            assert_eq!(format_size(1 << 40), "1,0 ТБ");
            assert_eq!(format_progress(1536, 10240), "1,5 из 10 КБ");
            crate::words::set("en");
            assert_eq!(format_size(1023), "1,023 bytes");
            assert_eq!(format_size(1_048_063), "1,023 KB");
            assert_eq!(format_size(1_048_064), "1.0 MB");
            assert_eq!(format_size(1_048_500), "1.0 MB");
            assert_eq!(format_size((1 << 30) - 1), "1.0 GB");
            assert_eq!(format_progress(1 << 19, 1_048_500), "0.5 of 1.0 MB");
        });
    }

    #[test]
    fn progress_and_expected_sizes() {
        assert_eq!(super::format_progress(3 * 1024 * 1024 + 100_000, 10 * 1024 * 1024), "3.1 of 10 MB");
        assert_eq!(super::format_progress(512 * 1024 * 1024, 4 * 1024 * 1024 * 1024 + 300 * 1024 * 1024), "0.5 of 4.3 GB");
        assert_eq!(super::format_progress(10, 500), "10 of 500 bytes");
        let dir = crate::test_dir::new("kit-expected-");
        let p = dir.path().join("a.zip.crdownload");
        std::fs::write(&p, b"..").unwrap();
        assert_eq!(super::expected_size(&p), None);
        // (Where the file system takes user attributes.)
        if super::set_expected_size(&p, 123_456).is_some() {
            assert_eq!(super::expected_size(&p), Some(123_456));
        }
    }

    #[test]
    fn several_files_are_handed_over_in_order() {
        let dir = crate::test_dir::new("kit-order-");
        std::fs::create_dir_all(dir.path().join("b")).unwrap();
        // (Made in this order: the two "same.png" by when they were made.)
        let made = ["b/same.png", "Shot 10.png", "shot 2.png", "Shot 1.png", "same.png", "Zebra.txt", "apple.txt"];
        for name in made {
            std::fs::write(dir.path().join(name), name).unwrap();
            std::thread::sleep(std::time::Duration::from_millis(15));
        }
        // Clicked in no order at all.
        let mut chosen: Vec<std::path::PathBuf> = ["Zebra.txt", "same.png", "Shot 10.png", "b/same.png", "apple.txt", "Shot 1.png", "shot 2.png"].iter().map(|n| dir.path().join(n)).collect();
        super::in_handing_order(&mut chosen);
        let names: Vec<String> = chosen.iter().map(|p| p.strip_prefix(&dir).unwrap().to_string_lossy().into_owned()).collect();
        assert_eq!(names, ["apple.txt", "b/same.png", "same.png", "Shot 1.png", "shot 2.png", "Shot 10.png", "Zebra.txt"]);
        // (One that's gone keeps its place by its name.)
        std::fs::remove_file(dir.path().join("Shot 1.png")).unwrap();
        super::in_handing_order(&mut chosen);
        assert_eq!(chosen[3], dir.path().join("Shot 1.png"));
    }

    #[test]
    fn natural_order() {
        use std::cmp::Ordering::*;
        assert_eq!(super::natural_cmp("file-2", "file-10"), Less);
        assert_eq!(super::natural_cmp("cpuhp/10", "cpuhp/9"), Greater);
        assert_eq!(super::natural_cmp("Apple", "banana"), Less);
        assert_eq!(super::natural_cmp("a01", "a1"), Less);
        assert_eq!(super::natural_cmp("a", "a1"), Less);
        assert_eq!(super::natural_cmp("x", "x"), Equal);
    }

    #[test]
    fn file_uri_lists_skip_bad_entries_and_keep_exact_filename_bytes() {
        use std::{ffi::OsStr, os::unix::ffi::OsStrExt, path::PathBuf};

        let list = concat!(
            "# Files\r\n\r\nfile:///a%20b\r\n",
            "file:///bad%ZZ\r\nfile:///bad%2g\r\nfile:///bad%+1\r\nfile:///bad%\r\nfile:///bad%a\r\n",
            "file:///bad%00name\r\nfile:///bad\0name\r\nfile:///bad?query\r\nfile:///bad#fragment\r\n",
            "file://example.invalid/away\r\nfile://LOCALHOST./%ff%3F%23%25+%2500\r\n",
        );
        let raw = PathBuf::from(OsStr::from_bytes(b"/\xff?#%+%00"));
        assert_eq!(super::uri_list_paths(list), [PathBuf::from("/a b"), raw.clone()]);
        assert_eq!(super::uri_list_paths(&super::file_uri(&raw)), [raw]);
    }

    #[test]
    fn file_uri_lists_and_pasted_uris_keep_the_whole_name() {
        use std::path::PathBuf;

        let entries = [("FILE:///a", "/a"), ("file:/b", "/b"), ("FiLe://localhost/c%20 ", "/c  "), ("file:///d \t", "/d \t")];
        let list = entries.map(|(uri, _)| uri).join("\r\n");
        assert_eq!(super::uri_list_paths(&list), entries.map(|(_, path)| PathBuf::from(path)));
        for (uri, path) in entries {
            assert_eq!(super::written_path(&format!("{uri}\r\n")), Some((path.to_owned(), PathBuf::from(path))));
        }
    }

    #[test]
    fn copying_a_file_keeps_trailing_spaces_in_its_name() {
        let (paths, cut) = crate::clipboard::copied_files("x-special/gnome-copied-files", b"cut\nfile:///Draft \r\n").unwrap();
        assert!(cut);
        assert_eq!(paths, [std::path::PathBuf::from("/Draft ")]);
    }

    #[test]
    fn remote_file_uri_lists_require_escaped_names() {
        for root in ["rex://local", "armada://kim/~"] {
            let list = format!("{root}/%\n{root}/%+1\n{root}/%x0\n{root}/a%00\n{root}/a#b\n{root}/a?b\n{root}/a%3Fb%23c%25");
            assert_eq!(super::uri_list_paths(&list), [std::path::PathBuf::from(format!("{root}/a%3Fb%23c%25"))]);
            assert_eq!(super::uri_list_paths(&format!("{root}/draft \r\n")), [std::path::PathBuf::from(format!("{root}/draft%20"))]);
        }
    }

    #[test]
    fn remote_file_uri_lists_skip_invalid_utf8_in_hosts_and_paths() {
        for (scheme, root) in [("rex", "local"), ("armada", "kim/~")] {
            let valid = format!("{scheme}://{root}/%C3%A9%EF%BF%BD");
            let list = format!("{scheme}://bad%FF/a\n{scheme}://{root}/a%FF\n{scheme}://{root}/%C3x%A9\n{valid}\n{scheme}://{root}/é\u{fffd}");
            assert_eq!(super::uri_list_paths(&list), [std::path::PathBuf::from(&valid), std::path::PathBuf::from(valid)]);
        }
    }

    #[test]
    fn rex_uris_round_trip_through_uri_list_and_written_path() {
        let rp = crate::tracker::RexPath::new("dev-box", "/home/dev/my folder/notes.txt").to_path_buf();
        let uri = super::file_uri(&rp);
        assert_eq!(uri, "rex://dev-box/home/dev/my%20folder/notes.txt");
        let parsed = super::uri_list_paths(&format!("{uri}\r\nfile:///tmp/a%20b\r\n"));
        assert_eq!(parsed, vec![rp.clone(), std::path::PathBuf::from("/tmp/a b")]);
        let (shown, wp) = super::written_path("rex://dev-box/home/dev/src").unwrap();
        assert_eq!(shown, "rex://dev-box/home/dev/src");
        assert_eq!(wp, std::path::PathBuf::from("rex://dev-box/home/dev/src"));
    }
}

/// `file:///path` (or `rex://HOST/path` for a Rex host path), with what
/// URIs can't hold percent-encoded.
pub fn file_uri(path: &std::path::Path) -> String {
    use std::os::unix::ffi::OsStrExt;
    // (A host's item, of either scheme: its own URI, which a pane of the same host takes
    // back as the item.)
    if let Some(rex) = crate::tracker::RexPath::from_remote_path(path) {
        let scheme = rex.scheme.prefix();
        let mut out = format!("{}//", scheme.trim_end_matches('/'));
        let uri = rex.to_uri();
        let rest = uri.strip_prefix(scheme).unwrap_or("");
        for &b in rest.as_bytes() {
            if b.is_ascii_alphanumeric() || b"/-._~!$&'()*+,;=:@%".contains(&b) {
                out.push(b as char);
            } else {
                out.push_str(&format!("%{b:02X}"));
            }
        }
        return out;
    }
    let mut out = String::from("file://");
    for &b in path.as_os_str().as_bytes() {
        if b.is_ascii_alphanumeric() || b"/-._~!$&'()*+,;=:@".contains(&b) {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

/// RexPath trims typed input. Escape any trailing whitespace that
/// belongs to the name before handing it the URI.
fn remote_uri(uri: &str) -> std::borrow::Cow<'_, str> {
    use std::{borrow::Cow, fmt::Write as _};
    let head = uri.trim_end();
    if head.len() == uri.len() {
        return Cow::Borrowed(uri);
    }
    let mut escaped = head.to_owned();
    for b in uri[head.len()..].bytes() {
        write!(escaped, "%{b:02X}").unwrap();
    }
    Cow::Owned(escaped)
}

/// Paths in a `text/uri-list`, one URI per line. Skip comments and
/// malformed entries. A `file:` URI must name a file on this computer.
pub fn uri_list_paths(list: &str) -> Vec<std::path::PathBuf> {
    list.lines()
        .map(str::trim_start)
        .filter(|l| !l.is_empty() && !l.starts_with('#'))
        .filter_map(|l| {
            if l.starts_with(crate::tracker::REX_SCHEME) || l.starts_with(crate::tracker::ARMADA_SCHEME) {
                if l.contains(['?', '#', '\0', '\r']) {
                    return None;
                }
                // RexPath also accepts typed paths with literal percent signs.
                // Check the bytes first so lossy decoding cannot change a name.
                let mut decoded = Vec::new();
                for escape in l.split('%').skip(1) {
                    let [hi, lo, rest @ ..] = escape.as_bytes() else { return None };
                    if !hi.is_ascii_hexdigit() || !lo.is_ascii_hexdigit() || escape.starts_with("00") {
                        return None;
                    }
                    decoded.push(u8::from_str_radix(&escape[..2], 16).ok()?);
                    decoded.extend_from_slice(rest);
                }
                std::str::from_utf8(&decoded).ok()?;
                return crate::tracker::RexPath::parse_remote(&remote_uri(l)).map(|r| r.to_path_buf());
            }
            olo_xdg::open::file_uri_path(l)
        })
        .collect()
}

/// The path `text` names written whole, as it's copied or typed:
/// absolute, from home (`~`, `~/…`) or a `file:` URI, quoted or with
/// a trailing newline, as copied. With how it's to be shown: as written
/// (`~/…` kept), a URI's as its path. None for anything else (a word that
/// could be a name anywhere, more than a line).
pub fn written_path(text: &str) -> Option<(String, std::path::PathBuf)> {
    let t = text.trim_start().trim_end_matches(['\n', '\r']);
    if t.is_empty() || t.contains(['\n', '\r']) {
        return None;
    }
    let t = ['"', '\''].iter().find_map(|q| t.strip_prefix(*q).and_then(|t| t.trim_end().strip_suffix(*q))).unwrap_or(t);
    let home = || std::env::var_os("HOME").map(std::path::PathBuf::from).unwrap_or_else(|| "/".into());
    if let Some(p) = olo_xdg::open::file_uri_path(t) {
        return Some((p.to_string_lossy().into_owned(), p));
    }
    if t.starts_with(crate::tracker::REX_SCHEME) {
        if let Some(rp) = crate::tracker::RexPath::parse(&remote_uri(t)) {
            return Some((t.to_owned(), rp.to_path_buf()));
        }
        return Some((t.to_owned(), std::path::PathBuf::from(t)));
    }
    if t.starts_with('/') {
        Some((t.to_owned(), t.into()))
    } else if t == "~" {
        Some((t.to_owned(), home()))
    } else {
        t.strip_prefix("~/").map(|rest| (t.to_owned(), home().join(rest)))
    }
}

/// A link dragged from a browser (`text/x-moz-url`: its address, a new
/// line, its text; UTF-16 from Firefox, UTF-8 from Chrome): the address
/// and the text.
pub fn moz_url(data: &[u8]) -> Option<(String, String)> {
    let utf16 = data.len() >= 2 && data.len().is_multiple_of(2) && data.iter().skip(1).step_by(2).filter(|b| **b == 0).count() * 2 >= data.len() / 2;
    let text = if utf16 { String::from_utf16_lossy(&data.as_chunks::<2>().0.iter().map(|c| u16::from_le_bytes(*c)).collect::<Vec<_>>()) } else { String::from_utf8_lossy(data).into_owned() };
    let text = text.trim_matches(char::from(0));
    let mut lines = text.lines();
    let url = lines.next()?.trim().to_owned();
    let title = lines.next().unwrap_or("").trim().to_owned();
    (!url.is_empty()).then_some((url, title))
}

#[cfg(test)]
mod rex_and_kind_tests {
    use super::*;

    #[test]
    fn rex_clipboard_uri_does_not_double_decode_percent_names() {
        let literal_pct = crate::tracker::RexPath::new("dev-box", "/home/dev/café%20draft.txt").to_path_buf();
        let literal_space = crate::tracker::RexPath::new("dev-box", "/home/dev/café draft.txt").to_path_buf();
        let uri_pct = file_uri(&literal_pct);
        let uri_space = file_uri(&literal_space);
        assert_eq!(uri_pct, "rex://dev-box/home/dev/caf%C3%A9%2520draft.txt");
        assert_eq!(uri_space, "rex://dev-box/home/dev/caf%C3%A9%20draft.txt");
        assert_ne!(uri_pct, uri_space);
        assert_eq!(uri_list_paths(&uri_pct), vec![literal_pct.clone()]);
        assert_eq!(uri_list_paths(&uri_space), vec![literal_space.clone()]);
        assert_eq!(crate::tracker::RexPath::from_path(&uri_list_paths(&uri_pct)[0]).unwrap().path, "/home/dev/café%20draft.txt");
        assert_eq!(crate::tracker::RexPath::from_path(&uri_list_paths(&uri_space)[0]).unwrap().path, "/home/dev/café draft.txt");

        // Round-trip through clipboard::files + clipboard::copied_files.
        let clip = crate::clipboard::files(&[literal_pct.clone(), literal_space.clone()], true);
        let (mime, data) = clip.iter().find(|(m, _)| m == "x-special/gnome-copied-files").unwrap();
        let (paths, cut) = crate::clipboard::copied_files(mime, data).unwrap();
        assert!(cut);
        assert_eq!(paths, vec![literal_pct, literal_space]);
    }

    #[test]
    fn kind_for_name_classifies_without_touching_local_disk() {
        assert_eq!(kind_for_name("deploy.sh", false, 0o755), Kind::Executable);
        assert_eq!(kind_for_name("deploy.sh", false, 0o644), Kind::Text);
        // Extensionless non-executable file never sniffs CWD ("Cargo.toml" or "README").
        assert_eq!(kind_for_name("README", false, 0o644), Kind::Document);
        assert_eq!(kind_for_name("src", true, 0o755), Kind::Folder);
        // Each word processor's file by its own name in a Kind column.
        let named = |name| kind_for_name(name, false, 0o644).name();
        assert_eq!([named("Report.docx"), named("Report.RTF"), named("Report.odt")], ["Word Document", "Rich Text Document", "OpenDocument Text"]);
    }

    #[test]
    fn sniff_text_and_kind_for_never_block_on_extensionless_fifo() {
        let dir = crate::test_dir::new("fifo-");
        let fifo = dir.path().join("pipe");
        let c_path = std::ffi::CString::new(fifo.as_os_str().as_encoded_bytes()).unwrap();
        // SAFETY: valid NUL-terminated path for mkfifo.
        assert_eq!(unsafe { libc::mkfifo(c_path.as_ptr(), 0o600) }, 0);
        let probe = fifo.clone();
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let a = kind_for(&probe, false, 0o010600);
            let b = kind_for(&probe, false, 0o600);
            let _ = tx.send((a, b));
        });
        // (A sniff that blocks never answers: 30 s is only how long a thread may be kept
        // waiting for its turn on a busy computer.)
        let res = rx.recv_timeout(std::time::Duration::from_secs(30));
        if res.is_err() {
            // Unblock any hung reader before removing the scratch dir.
            let _ = std::fs::OpenOptions::new().write(true).open(&fifo);
        }
        assert_eq!(res.expect("kind_for hung on an extensionless FIFO"), (Kind::Document, Kind::Document));
    }
}
