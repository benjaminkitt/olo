//! Reading this user's journal on a worker thread: every file, oldest
//! first, sent on in batches as lines, then the file being written,
//! followed as it grows (woken by its changes, `olo_kit_base::watch`: journald
//! touches the file for readers after each write) and across journald
//! rotating it. Or a log file an app writes beside the journal, the
//! same way (`run_file`).

use std::{sync::Arc, time::Duration};

use crate::{
    journal::{self, Journal},
    model::{self, Builder, Built, Line},
};

pub enum Update {
    /// New lines, and more text for lines already sent (by index).
    Lines {
        new: Vec<Line>,
        more: Vec<(usize, String)>,
    },
    /// Everything there was has been read; new lines follow as written.
    Loaded,
    Failed(String),
}

const BATCH: usize = 4000;
/// How often to look anyway: without inotify, or for a write that
/// slipped by.
const POLL: Duration = Duration::from_millis(500);
const LOOK: Duration = Duration::from_secs(30);
/// At most one read of what's being written this often: a busy journal
/// is written to many times a second, each a frame of the window (90 a
/// second, a full screen of lines at 1× on a big display: 5 ms each),
/// where people read a line a tenth of a second late as well.
const PACE: Duration = Duration::from_millis(100);
/// The longest a log file's line not yet ended grows before a piece of
/// it, no longer than this, is given as a line of its own (journald cuts
/// its own at `LineMax`): what is kept of it stays bounded, and the
/// reader is asked whether to go on at least once a piece. A line ended
/// within one read is given whole. (The most `--print --follow` keeps of
/// a line its words keep back, too.)
pub(crate) const LONGEST: usize = 1 << 20;

/// Where a log file's text starts, for what continues a line: no line
/// of it continues one before line `line` (another file's, or its own
/// before it was cut short or written again). After a piece of a line
/// given at `LONGEST` (`cut`), the rest of that line, up to its line
/// break, doesn't continue it either, though a line after it may.
#[derive(Clone, Copy, Default)]
struct Start {
    line: usize,
    cut: bool,
}

/// How much of what was read last is kept, the bytes just before where
/// reading goes on, to tell a log file written again in place (truncated
/// and written to any length, between two looks or as it is read) from
/// one that grew ([`run_file`]).
const TAIL: usize = 64;

/// Waits till `PACE` has gone by since `last` read (writes come in bursts:
/// read together).
fn pace(last: Option<std::time::Instant>) {
    if let Some(t) = last {
        std::thread::sleep(PACE.saturating_sub(t.elapsed()));
    }
}

/// Waits for a change `woken` hears of, for `wait` at most; with nothing
/// to hear of them (no inotify, or its thread gone, which drops what
/// sends to `woken`), for `POLL`. (The wait came back at once, and the
/// reader looked every `PACE`.)
fn wait_for(woken: &std::sync::mpsc::Receiver<()>, wait: Duration) {
    if let Err(std::sync::mpsc::RecvTimeoutError::Disconnected) = woken.recv_timeout(wait) {
        std::thread::sleep(POLL);
    }
}

/// How long a follower waits for a change before it looks: `look` while
/// its watch covers `path`, else `poll`. Asked at each wait, as the
/// kernel can refuse a watch the path needs later (all in use, as a log
/// is rotated): the follower then waited 30 s for what it couldn't hear.
fn wait_for_more(watch: Option<&olo_kit_base::watch::Watch>, path: &std::path::Path, look: Duration, poll: Option<Duration>) -> Duration {
    if watch.is_some_and(|w| w.covers(path)) { look } else { poll.expect("a watch, the only thing to wake this follower") }
}

/// How a follower waits for more: for a change its watch tells of, and
/// a look every `look` at most when it hears of none
/// ([`Wake::default`]: `LOOK`). The watch is given the only sender, so
/// a watch gone disconnects it, and the follower looks every `poll`
/// (`POLL`); one with no watch at all does too, and one whose watch
/// doesn't cover what it follows ([`wait_for_more`]).
pub struct Wake {
    look: Duration,
    /// None: a watch is needed, and a follower without one panics.
    poll: Option<Duration>,
    tx: std::sync::mpsc::Sender<()>,
    rx: std::sync::mpsc::Receiver<()>,
}

impl Wake {
    /// Woken only by what the watch hears of, never by a look, and a
    /// follower that can't watch panics: a test of following, which
    /// passed on looks where the kernel gave no watch. Its sender wakes
    /// the follower to end.
    #[cfg(test)]
    pub fn heard_only() -> Wake {
        let (tx, rx) = std::sync::mpsc::channel();
        Wake { look: Duration::MAX, poll: None, tx, rx }
    }
}

impl Default for Wake {
    fn default() -> Wake {
        let (tx, rx) = std::sync::mpsc::channel();
        Wake { look: LOOK, poll: Some(POLL), tx, rx }
    }
}

/// How much of `bytes` can be given as text: all of it but a UTF-8
/// character begun at its end and not yet whole (at most 3 bytes, kept
/// for the rest of it). Bytes that can't begin or end a character are
/// given with the rest.
fn whole_chars(bytes: &[u8]) -> usize {
    let len = bytes.len();
    for back in 1..=len.min(4) {
        let b = bytes[len - back];
        if b & 0xC0 == 0x80 {
            continue;
        }
        let need = match b {
            0xC0..=0xDF => 2,
            0xE0..=0xEF => 3,
            0xF0..=0xF7 => 4,
            _ => 1,
        };
        return if need > back { len - back } else { len };
    }
    len
}

/// Whether the `tail.len()` bytes before `at` in `f` are `tail` still:
/// false where they differ, or where the file no longer reaches `at`.
fn holds(f: &std::fs::File, at: u64, tail: &[u8]) -> std::io::Result<bool> {
    use std::os::unix::fs::FileExt as _;
    let mut there = [0u8; TAIL];
    let there = &mut there[..tail.len()];
    match f.read_exact_at(there, at - tail.len() as u64) {
        Ok(()) => Ok(there == tail),
        Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => Ok(false),
        Err(e) => Err(e),
    }
}

/// Read the journal, giving `on` each update; with `follow`, keep going
/// as it is written. Stops when `on` returns false. `from`: nothing
/// older than this (microseconds since the epoch) is wanted, so a file
/// that ends before it isn't read. Followed, it waits as `wake` says.
pub fn run(follow: bool, from: Option<u64>, wake: Wake, on: &mut dyn FnMut(Update) -> bool) {
    // SAFETY: getuid has no preconditions.
    let uid = unsafe { libc::getuid() };
    let mut files = journal::user_files(uid);
    let Some(last) = files.last() else {
        on(Update::Failed(olo_kit::words::tr("There is no journal for this user to read (in /var/log/journal or /run/log/journal).").into()));
        return;
    };
    // During rotation only the archives may exist. Watch the name the
    // next journal will take, even in that gap.
    let active = last.with_file_name(format!("user-{uid}.journal"));
    if follow && *last != active {
        files.push(active);
    }
    run_files(&files, follow, from, wake, on)
}

/// [`run`] of these files (oldest first, the one being written last),
/// following as `wake` says.
///
/// A file that can't be read is passed over when it's an older one (what
/// was read of it is kept); the one being written fails the read, with
/// what was read of it given first, and a look that found nothing more,
/// so `--print` writes the line it held back. (It was taken for the end:
/// a journal that had stopped being read showed as all there was.) So
/// does a file that can't be opened, the one being written or the one
/// that took its place, except while that one is still being made.
fn run_files(files: &[std::path::PathBuf], follow: bool, from: Option<u64>, wake: Wake, on: &mut dyn FnMut(Update) -> bool) {
    // Hold the active file through the initial read. It can rotate while
    // the reader spends several seconds on the archives.
    let last = files.len() - 1;
    let current = Journal::open(&files[last]);
    // Where each begins: a file ends before the next one's first entry,
    // so one whose next begins before `from` holds nothing wanted (one
    // that begins at `from` may have an entry of that microsecond before
    // it, which `from` takes in).
    let begins: Vec<u64> = match from {
        Some(_) => files[..last].iter().map(|p| Journal::open(p).map_or(0, |j| j.head_realtime())).chain([current.as_ref().map_or(0, |j| j.head_realtime())]).collect(),
        None => Vec::new(),
    };
    let wanted = |i: usize| match (from, begins.get(i + 1)) {
        (Some(from), Some(&next)) => next == 0 || next >= from,
        _ => true,
    };
    let mut builder = Builder::default();
    let mut entries = Vec::new();
    let mut active: Option<Journal> = None;
    let mut positions = std::collections::HashMap::new();
    // (What's read goes to the window at most every `PACE` while it
    // loads, the first batch at once: a frame each batch was every
    // vblank for the seconds a long journal takes, for a count going up.)
    let mut pending = Pending::new(&builder);
    let mut sent: Option<std::time::Instant> = None;
    let older = files[..last].iter().enumerate().filter(|(i, _)| wanted(*i)).map(|(i, path)| (i, Journal::open(path)));
    for (i, opened) in older.chain([(last, current)]) {
        let mut j = match opened {
            Ok(j) => j,
            Err(e) if follow && i == last && being_created(&e) => continue,
            Err(e) if i == last => {
                failed(pending, &e, on);
                return;
            }
            Err(_) => continue,
        };
        if let Some(position) = positions.remove(&j.id) {
            j.position = position;
        }
        loop {
            entries.clear();
            let read = j.read_new(BATCH, &mut entries);
            pending.add(&mut builder, &entries);
            match read {
                Err(e) if i == last => {
                    failed(pending, &e, on);
                    return;
                }
                Err(_) => break,
                Ok(()) if entries.is_empty() => break,
                Ok(()) => {}
            }
            if sent.is_none_or(|t| t.elapsed() >= PACE) {
                if !on(std::mem::replace(&mut pending, Pending::new(&builder)).update()) {
                    return;
                }
                sent = Some(std::time::Instant::now());
            }
        }
        if i == last {
            active = Some(j);
        } else if follow {
            positions.insert(j.id, j.position);
        }
    }
    if !pending.is_empty() && !on(pending.update()) {
        return;
    }
    if !on(Update::Loaded) || !follow {
        return;
    }
    let Wake { look, poll, tx, rx: woken } = wake;
    let watched = files[last].clone();
    let initial: std::collections::HashSet<_> = files[..last].iter().collect();
    let watch = olo_kit_base::watch::watch([watched.clone()], move |_| {
        let _ = tx.send(());
    });
    // (What was written before the watch began is read at once.)
    let mut first = true;
    let mut last_read: Option<std::time::Instant> = None;
    loop {
        if !std::mem::take(&mut first) {
            wait_for(&woken, wait_for_more(watch.as_ref(), &watched, look, poll));
            pace(last_read);
        }
        while woken.try_recv().is_ok() {}
        last_read = Some(std::time::Instant::now());
        if let Some(j) = &mut active
            && !read_more(j, true, &mut entries, &mut builder, on)
        {
            return;
        }
        if active.as_ref().is_none_or(Journal::replaced) {
            let next = Journal::open(&watched);
            // A last write may have landed between our read and the
            // rename. Keep this descriptor through the replacement open.
            if let Some(j) = &mut active
                && !read_more(j, true, &mut entries, &mut builder, on)
            {
                return;
            }
            for path in journal::archives(&watched) {
                if initial.contains(&path) {
                    continue;
                }
                let Ok(mut archive) = Journal::open(&path) else { continue };
                if positions.contains_key(&archive.id) || active.as_ref().is_some_and(|j| j.id == archive.id) || next.as_ref().is_ok_and(|j| j.id == archive.id) {
                    continue;
                }
                if !read_more(&mut archive, false, &mut entries, &mut builder, on) {
                    return;
                }
                positions.insert(archive.id, archive.position);
            }
            match next {
                Ok(mut new) => {
                    if let Some(old) = active.take() {
                        positions.insert(old.id, old.position);
                    }
                    if let Some(position) = positions.remove(&new.id) {
                        new.position = position;
                    }
                    active = Some(new);
                    first = true;
                }
                Err(e) if being_created(&e) => {}
                Err(e) => {
                    failed(Pending::new(&builder), &e, on);
                    return;
                }
            }
        }
        // Nothing new: check the receiver is still there.
        if !on(Update::Lines { new: Vec::new(), more: Vec::new() }) {
            return;
        }
    }
}

fn being_created(e: &std::io::Error) -> bool {
    matches!(e.kind(), std::io::ErrorKind::NotFound | std::io::ErrorKind::UnexpectedEof)
}

/// Keep entries read before an error. Only the active file failing
/// ends the follow, as during the initial load.
fn read_more(j: &mut Journal, active: bool, entries: &mut Vec<journal::Entry>, builder: &mut Builder, on: &mut dyn FnMut(Update) -> bool) -> bool {
    loop {
        entries.clear();
        let read = j.read_new(BATCH, entries);
        if !entries.is_empty() && !on(build(builder, entries)) {
            return false;
        }
        if let Err(e) = read {
            if active {
                failed(Pending::new(builder), &e, on);
            }
            return !active;
        }
        if entries.is_empty() {
            return true;
        }
    }
}

/// The journal being written couldn't be read or opened (`e`): what was
/// read before (`pending`), a look that found nothing more, then the
/// failure.
fn failed(pending: Pending, e: &std::io::Error, on: &mut dyn FnMut(Update) -> bool) {
    if (!pending.is_empty() && !on(pending.update())) || !on(Update::Lines { new: Vec::new(), more: Vec::new() }) {
        return;
    }
    on(Update::Failed(olo_kit::tr!("The journal couldn’t be read: {}", e)));
}

fn build(builder: &mut Builder, entries: &[journal::Entry]) -> Update {
    let mut p = Pending::new(builder);
    p.add(builder, entries);
    p.update()
}

/// Lines made and not yet sent: those from index `first` on, and more
/// text for lines sent before.
struct Pending {
    first: usize,
    new: Vec<Line>,
    more: Vec<(usize, String)>,
}

impl Pending {
    fn new(builder: &Builder) -> Pending {
        Pending { first: builder.count, new: Vec::new(), more: Vec::new() }
    }

    fn add(&mut self, builder: &mut Builder, entries: &[journal::Entry]) {
        self.new.reserve(entries.len());
        for e in entries {
            match builder.add(e) {
                Some(Built::New(l)) => self.new.push(l),
                // A continuation of a line not sent yet goes straight onto it.
                Some(Built::Continues { index, text }) if index >= self.first => {
                    let l = &mut self.new[index - self.first];
                    l.message.push('\n');
                    l.message.push_str(&text);
                }
                Some(Built::Continues { index, text }) => self.more.push((index, text)),
                None => {}
            }
        }
    }

    fn is_empty(&self) -> bool {
        self.new.is_empty() && self.more.is_empty()
    }

    fn update(self) -> Update {
        Update::Lines { new: self.new, more: self.more }
    }
}

/// Why a log file wasn't opened ([`open_log`]).
enum Unopened {
    /// Something other than a regular file is there (a FIFO, a device, a
    /// folder).
    NotAFile,
    Io(std::io::Error),
}

/// Opens the log file at `path` to read, without waiting: only a regular
/// file, with its device and inode. (Opened as it was, a FIFO there held
/// the reader until something wrote to it.)
fn open_log(path: &std::path::Path) -> Result<(std::fs::File, (u64, u64)), Unopened> {
    use std::os::unix::fs::{MetadataExt as _, OpenOptionsExt as _};
    let f = std::fs::OpenOptions::new().read(true).custom_flags(libc::O_NONBLOCK).open(path).map_err(Unopened::Io)?;
    let m = f.metadata().map_err(Unopened::Io)?;
    if !m.is_file() {
        return Err(Unopened::NotAFile);
    }
    Ok((f, (m.dev(), m.ino())))
}

/// Read the log file `path` (one an app writes beside the journal: an
/// Agent Screen's), giving `on` each update; with `follow`, keep going as
/// it grows: from the start again if it is cut short, as a screen started
/// again under the same name does, or written again in place (the bytes
/// before where it was read to changed), or if another file is renamed
/// into its place, as a log written whole is (what was written to the old
/// one first, its last line too if it wasn't ended); a new text's first
/// line never continues an old one's. A name that comes to hold what
/// can't be read (a FIFO, a link that can't be followed), or a read that
/// fails, ends it, once all of the old file's lines that were read are
/// given. Read once, its last line comes though it isn't ended. Only a
/// regular file is read. Its lines are its name's, said on one line;
/// those without a time of their own take the file's (as first read) or
/// the time they came. Followed, it waits as `wake` says.
pub fn run_file(path: &std::path::Path, follow: bool, wake: Wake, on: &mut dyn FnMut(Update) -> bool) {
    run_file_with(path, follow, wake, on, &mut || ());
}

/// [`run_file`], with `seen` run once another file is seen at the name
/// followed, before it is opened (a test's way in).
fn run_file_with(path: &std::path::Path, follow: bool, wake: Wake, on: &mut dyn FnMut(Update) -> bool, seen: &mut dyn FnMut()) {
    use std::os::unix::fs::{FileExt as _, MetadataExt as _};
    // (On one line: a name can hold a line break, which `--print` wrote
    // as the start of a line of its own.)
    let program: Arc<str> = Arc::from(path.file_stem().map(|s| olo_kit::style::one_line(&s.to_string_lossy()).into_owned()).unwrap_or_default());
    let boot = model::current_boot().unwrap_or_default();
    let now = || std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_micros() as u64);
    let written = std::fs::metadata(path).and_then(|m| m.modified()).ok().and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok()).map_or_else(now, |d| d.as_micros() as u64);
    // (Said on one line: a name can hold a line break.)
    let shown = olo_kit::style::one_line(&path.display().to_string()).into_owned();
    let unopened = |e: Unopened| {
        Update::Failed(match e {
            Unopened::NotAFile => olo_kit::tr!("“{}” isn’t a file Logs can read.", shown),
            Unopened::Io(e) => olo_kit::tr!("“{}” couldn’t be read: {}", shown, e),
        })
    };
    let (mut f, mut id) = match open_log(path) {
        Ok(opened) => opened,
        Err(e) => {
            on(unopened(e));
            return;
        }
    };
    let (mut at, mut count) = (0u64, 0usize);
    let mut file_start = Start::default();
    // A line not yet ended.
    let mut partial: Vec<u8> = Vec::new();
    let mut buf = vec![0u8; 1 << 20];
    // The lines of `whole`, as an update.
    let lines = |whole: &[u8], count: &mut usize, file_start: Start, fallback: u64| {
        let (mut new, mut more): (Vec<Line>, Vec<(usize, String)>) = (Vec::new(), Vec::new());
        let first = *count;
        for (k, raw) in String::from_utf8_lossy(whole).lines().enumerate() {
            if raw.trim().is_empty() {
                continue;
            }
            // (After a cut, what comes before the first line break, the
            // rest of the line cut, though it be empty.)
            let fresh = *count <= file_start.line || (k == 0 && file_start.cut);
            if !fresh && model::continues_line(raw) {
                let text = model::strip_ansi(raw).trim_end().to_owned();
                match new.last_mut() {
                    Some(l) => {
                        l.message.push('\n');
                        l.message.push_str(&text);
                    }
                    None => more.push((first - 1, text)),
                }
                continue;
            }
            new.push(model::file_line(raw, &program, fallback, boot));
            *count += 1;
        }
        Update::Lines { new, more }
    };
    // The bytes just before `at` (`TAIL` at most), as read.
    let mut tail: Vec<u8> = Vec::with_capacity(TAIL);
    // Read what has been written since `at`, as lines: whether to go on
    // (false: the receiver has gone), or why it couldn't be read.
    let mut read =
        |f: &mut std::fs::File, at: &mut u64, count: &mut usize, file_start: &mut Start, partial: &mut Vec<u8>, fallback: u64, on: &mut dyn FnMut(Update) -> bool| -> std::io::Result<bool> {
            if *at == 0 {
                tail.clear();
            }
            let (mut again, mut restarted) = (false, false);
            loop {
                if std::mem::take(&mut again) {
                    // (Written again once more while it is read: the next
                    // look reads it, at the reader's pace.)
                    if std::mem::replace(&mut restarted, true) {
                        return Ok(true);
                    }
                    // From the start again, the old text's last line first
                    // if it wasn't ended.
                    if !partial.is_empty() && !on(lines(&std::mem::take(partial), count, *file_start, fallback)) {
                        return Ok(false);
                    }
                    *at = 0;
                    tail.clear();
                    *file_start = Start { line: *count, cut: false };
                }
                let n = match f.read_at(&mut buf, *at) {
                    Ok(n) => n,
                    Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                    Err(e) => return Err(e),
                };
                // Cut short or written again in place, to any length, since
                // the last look, as it was read, or as the lines read before
                // went to `on`: what was read may be the new text's, so the
                // file is read from its start.
                if *at > 0 && !holds(f, *at, &tail)? {
                    again = true;
                    continue;
                }
                if n == 0 {
                    return Ok(true);
                }
                *at += n as u64;
                let got = &buf[..n];
                tail.drain(..(tail.len() + n).saturating_sub(TAIL).min(tail.len()));
                tail.extend_from_slice(&got[n.saturating_sub(TAIL)..]);
                // (Only what was just read is looked through for a line's end.)
                let from = partial.len();
                partial.extend_from_slice(got);
                match partial[from..].iter().rposition(|b| *b == b'\n') {
                    Some(end) => {
                        let whole: Vec<u8> = partial.drain(..from + end + 1).collect();
                        if !on(lines(&whole, count, *file_start, fallback)) {
                            return Ok(false);
                        }
                        file_start.cut = false;
                    }
                    // A line not ended, given a piece of `LONGEST` at most at
                    // a time.
                    None => {
                        while partial.len() >= LONGEST {
                            let piece = whole_chars(&partial[..LONGEST]);
                            let whole: Vec<u8> = partial.drain(..piece).collect();
                            if !on(lines(&whole, count, *file_start, fallback)) {
                                return Ok(false);
                            }
                            file_start.cut = true;
                        }
                    }
                }
            }
        };
    // The end: the old text's last line if it wasn't ended, a look that
    // found nothing more (`--print` writes the line it held back), then
    // why.
    let end = |partial: &mut Vec<u8>, count: &mut usize, file_start: Start, why: Unopened, on: &mut dyn FnMut(Update) -> bool| {
        if (partial.is_empty() || on(lines(&std::mem::take(partial), count, file_start, now()))) && on(Update::Lines { new: Vec::new(), more: Vec::new() }) {
            on(unopened(why));
        }
    };
    // Whether to go on after a read: one that failed ends it, as a name
    // that can't be read does.
    let go = |read: std::io::Result<bool>, partial: &mut Vec<u8>, count: &mut usize, file_start: Start, on: &mut dyn FnMut(Update) -> bool| match read {
        Ok(go) => go,
        Err(e) => {
            end(partial, count, file_start, Unopened::Io(e), on);
            false
        }
    };
    let first_read = read(&mut f, &mut at, &mut count, &mut file_start, &mut partial, written, on);
    if !go(first_read, &mut partial, &mut count, file_start, on) {
        return;
    }
    if !follow {
        // Read once, its last line is all there is of it, ended or not.
        if partial.is_empty() || on(lines(&std::mem::take(&mut partial), &mut count, file_start, written)) {
            on(Update::Loaded);
        }
        return;
    }
    if !on(Update::Loaded) {
        return;
    }
    let Wake { look, poll, tx, rx: woken } = wake;
    let watch = olo_kit_base::watch::watch([path.to_path_buf()], move |_| {
        let _ = tx.send(());
    });
    // (What was written before the watch began is read at once.)
    let mut first = true;
    let mut last_read: Option<std::time::Instant> = None;
    loop {
        if !std::mem::take(&mut first) {
            wait_for(&woken, wait_for_more(watch.as_ref(), path, look, poll));
            pace(last_read);
        }
        while woken.try_recv().is_ok() {}
        last_read = Some(std::time::Instant::now());
        let looked = read(&mut f, &mut at, &mut count, &mut file_start, &mut partial, now(), on);
        if !go(looked, &mut partial, &mut count, file_start, on) {
            return;
        }
        // What's at its name now: another file, this one again, or nothing
        // (gone from its name, it's still this one's). Anything else ends
        // it, once this one is read to its end once more (`end`).
        let ended = match std::fs::metadata(path) {
            Ok(m) if (m.dev(), m.ino()) == id => None,
            Ok(_) => {
                seen();
                match open_log(path) {
                    // (Moved away and back: this one, read on.)
                    Ok((_, next_id)) if next_id == id => None,
                    Ok((next, next_id)) => {
                        // This one read to its end once more (what was
                        // written to it as the other took its name), its
                        // last line if it wasn't ended, then the other
                        // from its start, at once.
                        let drained = read(&mut f, &mut at, &mut count, &mut file_start, &mut partial, now(), on);
                        if !go(drained, &mut partial, &mut count, file_start, on) || (!partial.is_empty() && !on(lines(&std::mem::take(&mut partial), &mut count, file_start, now()))) {
                            return;
                        }
                        (f, id, at, file_start, first) = (next, next_id, 0, Start { line: count, cut: false }, true);
                        continue;
                    }
                    Err(Unopened::Io(e)) if e.kind() == std::io::ErrorKind::NotFound => None,
                    Err(e) => Some(e),
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
            Err(e) => Some(Unopened::Io(e)),
        };
        if let Some(e) = ended {
            let drained = read(&mut f, &mut at, &mut count, &mut file_start, &mut partial, now(), on);
            if go(drained, &mut partial, &mut count, file_start, on) {
                end(&mut partial, &mut count, file_start, e, on);
            }
            return;
        }
        // Nothing new: check the receiver is still there.
        if !on(Update::Lines { new: Vec::new(), more: Vec::new() }) {
            return;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Asked for what is recent, a journal's old files aren't read at all:
    /// `olo-logs --print --since 10m` read every file of a journal of
    /// gigabytes before its first line (a minute, where a script waited
    /// twenty seconds and took the log for silent: BUG-13). Everything from
    /// the time asked for on still comes, and with no time asked, all of it.
    #[test]
    fn files_that_end_before_what_is_asked_for_are_not_read() {
        let dir = tempfile::tempdir().unwrap();
        let s = 1_000_000u64;
        let mut files = Vec::new();
        for (name, times) in [("old", [100, 200]), ("middle", [300, 500]), ("written", [500, 600])] {
            let path = dir.path().join(format!("{name}.journal"));
            let said: Vec<String> = times.iter().map(|t| format!("{name} at {t}")).collect();
            let entries: Vec<(u64, Vec<(&str, &str)>)> = times.iter().zip(&said).map(|(t, m)| (t * s, vec![("MESSAGE", m.as_str()), ("_COMM", "olo-app-serv")])).collect();
            let entries: Vec<(u64, &[(&str, &str)])> = entries.iter().map(|(t, f)| (*t, f.as_slice())).collect();
            journal::tests::write_journal(&path, false, false, &entries);
            files.push(path);
        }
        let read = |from: Option<u64>| {
            let mut messages = Vec::new();
            run_files(&files, false, from, Wake::default(), &mut |u| {
                if let Update::Lines { new, .. } = u {
                    messages.extend(new.into_iter().map(|l| l.message));
                }
                true
            });
            messages
        };
        // (From 450 s: the file being written, and the one before it, which may reach that far;
        // from 500 s, the one before it too, whose last is of that microsecond.)
        let both = ["middle at 300", "middle at 500", "written at 500", "written at 600"];
        assert_eq!(read(Some(450 * s)), both);
        assert_eq!(read(Some(500 * s)), both, "a file whose next begins where the read does");
        assert_eq!(read(Some(700 * s)), ["written at 500", "written at 600"], "the file being written is always read");
        assert_eq!(read(None).len(), 6);
    }

    const HANG_GUARD: Duration = Duration::from_secs(75);

    /// How [`journal_of`] spoils the file it writes.
    #[derive(Clone, Copy)]
    enum Damage {
        Not,
        /// Its first entry array isn't one.
        Array,
        /// Its header, all there, isn't a journal's.
        Header,
    }

    /// A journal file of `said`, a second apart from `at` seconds.
    fn journal_of(path: &std::path::Path, at: u64, said: &[&str], damage: Damage) {
        let fields: Vec<Vec<(&str, &str)>> = said.iter().map(|m| vec![("MESSAGE", *m), ("_COMM", "olo-app-serv")]).collect();
        let entries: Vec<(u64, &[(&str, &str)])> = fields.iter().enumerate().map(|(i, f)| ((at + i as u64) * 1_000_000, f.as_slice())).collect();
        journal::tests::write_journal(path, false, false, &entries);
        let mut bytes = std::fs::read(path).unwrap();
        match damage {
            Damage::Not => return,
            Damage::Array => {
                let array = u64::from_le_bytes(bytes[176..184].try_into().unwrap()) as usize;
                bytes[array] = 0xEE;
            }
            Damage::Header => bytes[..8].copy_from_slice(b"NOTAJRNL"),
        }
        std::fs::write(path, bytes).unwrap();
    }

    /// What following the journal at `path` gives, on a thread of its
    /// own, doing `steps` one at a time, each at a look that found nothing
    /// more: each line's text, and why it failed, until it failed or
    /// `lines` have come. None: it went on past the hang guard (the reader
    /// is then woken to end, and waited for).
    fn journal_followed(path: &std::path::Path, steps: Vec<Box<dyn FnOnce() + Send>>, lines: usize) -> Option<(Vec<String>, Failed)> {
        use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
        let wake = Wake::heard_only();
        let poke = wake.tx.clone();
        let stop = std::sync::Arc::new(AtomicBool::new(false));
        let stopped = stop.clone();
        let (done, finished) = std::sync::mpsc::channel();
        let path = path.to_owned();
        std::thread::spawn(move || {
            let mut steps = steps.into_iter();
            let (mut said, mut failed, mut looked) = (Vec::new(), None, false);
            run_files(std::slice::from_ref(&path), true, None, wake, &mut |u| match u {
                _ if stopped.load(Relaxed) => false,
                Update::Lines { new, more } => {
                    looked = new.is_empty() && more.is_empty();
                    said.extend(new.into_iter().map(|l| l.message));
                    if looked && let Some(step) = steps.next() {
                        step();
                    }
                    said.len() < lines
                }
                Update::Failed(why) => {
                    failed = Some((why, looked));
                    false
                }
                Update::Loaded => true,
            });
            let _ = done.send((said, failed));
        });
        ended(&finished, &stop, &poke)
    }

    /// What the reader on another thread sent `finished`, within the hang
    /// guard; past it, the reader is told to `stop`, woken to see it, and
    /// waited for (as long again at most), so a test that failed ends.
    fn ended<T>(finished: &std::sync::mpsc::Receiver<T>, stop: &std::sync::atomic::AtomicBool, poke: &std::sync::mpsc::Sender<()>) -> Option<T> {
        let read = finished.recv_timeout(HANG_GUARD).ok();
        if read.is_none() {
            stop.store(true, std::sync::atomic::Ordering::Relaxed);
            let _ = poke.send(());
            let _ = finished.recv_timeout(HANG_GUARD);
        }
        read
    }

    /// A journal followed and replaced: by a file with entries already
    /// (as journald does), read at once; moved away and made again a bit
    /// at a time (no file, an empty one, then all of it), waited for; by
    /// a file that isn't a journal, a look that found nothing more, then
    /// the failure. The new file's entries waited for the next change, or
    /// the half minute of `LOOK` (here the reader waits only for what it
    /// hears of, so they never came), and a replacement that couldn't be
    /// opened was passed over for good.
    #[test]
    fn a_journal_replaced_is_read_or_waited_for_or_failed() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("user-1000.journal");
        let (good, bad) = (dir.path().join("good.journal"), dir.path().join("bad.journal"));
        let after = || ["before", "after one", "after two"].map(String::from).to_vec();
        journal_of(&path, 100, &["before"], Damage::Not);
        journal_of(&good, 200, &["after one", "after two"], Damage::Not);
        let whole = std::fs::read(&good).unwrap();
        let (from, to) = (good.clone(), path.clone());
        let read = journal_followed(&path, vec![Box::new(move || std::fs::rename(from, to).unwrap())], 3);
        assert_eq!(read, Some((after(), None)), "a file with entries put in its place");
        journal_of(&path, 100, &["before"], Damage::Not);
        let (away, empty, written) = (path.clone(), path.clone(), path.clone());
        let steps: Vec<Box<dyn FnOnce() + Send>> = vec![
            Box::new(move || std::fs::rename(&away, away.with_extension("journal~")).unwrap()),
            Box::new(move || std::fs::write(empty, b"").unwrap()),
            Box::new(move || std::fs::write(written, whole).unwrap()),
        ];
        assert_eq!(journal_followed(&path, steps, 3), Some((after(), None)), "made again a bit at a time");
        journal_of(&path, 100, &["before"], Damage::Not);
        journal_of(&bad, 200, &["after one"], Damage::Header);
        let (from, to) = (bad.clone(), path.clone());
        let read = journal_followed(&path, vec![Box::new(move || std::fs::rename(from, to).unwrap())], 3);
        let why = "The journal couldn’t be read: not a journal file".to_owned();
        assert_eq!(read, Some((vec!["before".to_owned()], Some((why, true)))), "a file that isn't a journal put in its place");
    }

    #[test]
    fn a_journal_fifo_needs_no_writer_to_refuse_it() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("user-1000.journal");
        fifo_at(&path);
        let (done, result) = std::sync::mpsc::channel();
        let fifo = path.clone();
        let reader = std::thread::spawn(move || {
            _ = done.send(Journal::open(&fifo).is_err());
        });
        let refused = result.recv_timeout(Duration::from_secs(5));
        if refused.is_err() {
            // Release an older reader stuck in open.
            let _writer = std::fs::OpenOptions::new().read(true).write(true).open(&path);
        }
        reader.join().unwrap();
        assert_eq!(refused, Ok(true));
    }

    #[test]
    fn a_journal_follows_two_rotations_and_resumes_a_returning_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("user-1000.journal");
        let old = dir.path().join("user-1000@first.journal");
        let earlier = dir.path().join("user-1000@earlier.journal");
        journal_of(&earlier, 50, &["earlier"], Damage::Not);
        journal_of(&path, 100, &["one", "two", "three"], Damage::Not);
        let mut messages = Vec::new();
        let mut wake = Wake::default();
        wake.look = Duration::from_millis(100);
        let until = std::time::Instant::now() + Duration::from_secs(5);
        run_files(&[earlier, path.clone()], true, None, wake, &mut |event| {
            match event {
                Update::Loaded => {}
                Update::Lines { new, .. } => {
                    for line in new {
                        if line.message == "earlier" {
                            // Both rotations happen while reading the first archive.
                            std::fs::rename(&path, &old).unwrap();
                            journal_of(&dir.path().join("user-1000@second.journal"), 200, &["middle"], Damage::Not);
                            journal_of(&path, 300, &["latest"], Damage::Not);
                        }
                        if line.message == "latest" {
                            std::fs::rename(&path, dir.path().join("user-1000@third.journal")).unwrap();
                            std::fs::rename(&old, &path).unwrap();
                            journal::tests::append(&path, false, 400_000_000, "again");
                        }
                        messages.push(line.message);
                    }
                }
                Update::Failed(why) => panic!("{why}"),
            }
            std::time::Instant::now() < until && messages.last().is_none_or(|line| line != "again")
        });
        assert_eq!(messages, ["earlier", "one", "two", "three", "middle", "latest", "again"]);
    }

    /// A journal file that can't be read: the one being written fails the
    /// read, after what was read before it and a look that found nothing
    /// more (so `--print` writes the line it held back); an older one is
    /// passed over. It was taken for the end, and the journal showed as
    /// all there was.
    #[test]
    fn a_journal_that_cant_be_read_fails_the_read() {
        let dir = tempfile::tempdir().unwrap();
        let read = |old: (&str, Damage), written: (&str, Damage)| {
            let files = [dir.path().join("old.journal"), dir.path().join("written.journal")];
            journal_of(&files[0], 100, &[old.0], old.1);
            journal_of(&files[1], 200, &[written.0], written.1);
            let (mut said, mut failed, mut idle): (Vec<String>, Failed, bool) = (Vec::new(), None, false);
            run_files(&files, false, None, Wake::default(), &mut |u| {
                match u {
                    Update::Lines { new, more } => {
                        idle = new.is_empty() && more.is_empty();
                        said.extend(new.into_iter().map(|l| l.message));
                    }
                    Update::Failed(why) => failed = Some((why, idle)),
                    Update::Loaded => idle = false,
                }
                true
            });
            (said, failed)
        };
        let failed = |why: &str| (vec!["kept".to_owned()], Some((format!("The journal couldn’t be read: {why}"), true)));
        assert_eq!(read(("kept", Damage::Not), ("lost", Damage::Array)), failed("an entry array that isn't one"), "the file being written");
        assert_eq!(read(("lost", Damage::Array), ("kept", Damage::Not)), (vec!["kept".to_owned()], None), "an older file");
        assert_eq!(read(("kept", Damage::Not), ("lost", Damage::Header)), failed("not a journal file"), "the file being written, not a journal's");
    }

    /// Why a followed log failed, and whether an update with no lines (a
    /// look that found nothing more, which lets `--print` write the line
    /// it held back) came right before.
    type Failed = Option<(String, bool)>;

    /// What reading `path` (following it) gives, on a thread of its own:
    /// each line's text, and why it failed, until `more` says that's all.
    /// `on_loaded` runs once it's read, and `seen` once another file is
    /// seen at its name. The reader looks only when it hears of a change,
    /// never on the clock, so a change it doesn't hear of fails the test.
    /// None: it went on past the hang guard (the reader is then woken to
    /// end, and waited for).
    fn followed(
        path: &std::path::Path,
        mut on_loaded: impl FnMut() + Send + 'static,
        mut seen: impl FnMut() + Send + 'static,
        more: impl Fn(&[String]) -> bool + Send + 'static,
    ) -> Option<(Vec<String>, Failed)> {
        use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
        let (done, finished) = std::sync::mpsc::channel();
        let path = path.to_owned();
        let stop = std::sync::Arc::new(AtomicBool::new(false));
        let stopped = stop.clone();
        let wake = Wake::heard_only();
        let poke = wake.tx.clone();
        std::thread::spawn(move || {
            let (mut said, mut failed, mut looked) = (Vec::new(), None, false);
            run_file_with(
                &path,
                true,
                wake,
                &mut |u| match u {
                    _ if stopped.load(Relaxed) => false,
                    Update::Lines { new, .. } => {
                        looked = new.is_empty();
                        said.extend(new.into_iter().map(|l| l.message));
                        more(&said)
                    }
                    Update::Loaded => {
                        on_loaded();
                        true
                    }
                    Update::Failed(why) => {
                        failed = Some((why, looked));
                        false
                    }
                },
                &mut seen,
            );
            let _ = done.send((said, failed));
        });
        ended(&finished, &stop, &poke)
    }

    /// A FIFO made at `path`.
    fn fifo_at(path: &std::path::Path) {
        use std::os::unix::ffi::OsStrExt as _;
        let name = std::ffi::CString::new(path.as_os_str().as_bytes()).unwrap();
        // SAFETY: a NUL-terminated path in the test's own folder.
        assert_eq!(unsafe { libc::mkfifo(name.as_ptr(), 0o600) }, 0);
    }

    /// `path` replaced by a link to itself, which can't be followed.
    fn loop_at(path: &std::path::Path) {
        let link = path.with_extension("loop");
        std::os::unix::fs::symlink(path, &link).unwrap();
        std::fs::rename(&link, path).unwrap();
    }

    /// A log path that isn't a regular file (a FIFO) is refused at once,
    /// its name said on one line. Opening it held the reader until
    /// something wrote to it.
    #[test]
    fn a_log_that_isnt_a_file_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("screen\nfifo.log");
        fifo_at(&path);
        let read = followed(&path, || {}, || {}, |_| true);
        if read.is_none() {
            // (A writer lets the reader's open go, so its thread ends.)
            use std::os::unix::fs::OpenOptionsExt as _;
            let _ = std::fs::OpenOptions::new().write(true).custom_flags(libc::O_NONBLOCK).open(&path);
        }
        let refused = |why: &str| why.contains("screen fifo.log") && !why.contains('\n');
        assert!(read.as_ref().is_some_and(|(said, failed)| said.is_empty() && failed.as_ref().is_some_and(|(why, _)| refused(why))), "{read:?}");
    }

    /// A log followed in an open window is followed across another file
    /// renamed into its place, as a log written whole is: the old file's
    /// last line, not yet ended, then the new one's, its first line its
    /// own though it reads as one continuing another (`#1 …`). The old
    /// file was read for ever, and nothing written to the new one came;
    /// then that first line was taken as the old file's.
    #[test]
    fn a_log_replaced_whole_is_followed() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("agent-olo-chrome.log");
        std::fs::write(&path, "one\n").unwrap();
        let (log, fresh) = (path.clone(), dir.path().join("fresh.log"));
        let read = followed(
            &path,
            move || {
                use std::io::Write as _;
                std::fs::OpenOptions::new().append(true).open(&log).unwrap().write_all(b"tail").unwrap();
                std::fs::write(&fresh, "#1 fresh\n").unwrap();
                std::fs::rename(&fresh, &log).unwrap();
            },
            || {},
            |said| !said.iter().any(|l| l == "#1 fresh"),
        );
        assert_eq!(read, Some((["one", "tail", "#1 fresh"].map(String::from).to_vec(), None)));
    }

    /// A followed log whose name stops naming a file it can read (a link
    /// that can't be followed) ends with every line: the old file's last
    /// one, not yet ended, then a look that found nothing more, then why.
    /// The old file was read for ever.
    #[test]
    fn a_log_whose_name_stops_naming_a_file_ends_with_every_line() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("agent-olo-chrome.log");
        std::fs::write(&path, "one\n").unwrap();
        let log = path.clone();
        let read = followed(
            &path,
            move || {
                use std::io::Write as _;
                std::fs::OpenOptions::new().append(true).open(&log).unwrap().write_all(b"last\npartial").unwrap();
                loop_at(&log);
            },
            || {},
            |_| true,
        );
        let ended = |failed: &Failed| failed.as_ref().is_some_and(|(_, looked)| *looked);
        assert!(read.as_ref().is_some_and(|(said, failed)| said == &["one", "last", "partial"] && ended(failed)), "{read:?}");
    }

    /// A log named by a link is followed across a rotation that leaves
    /// the link naming nothing for a while (logrotate's, of `app.log ->
    /// current`: the file renamed away, then made again): the old file's
    /// last line, not yet ended, then the new file's. A link to nothing
    /// is a name whose file is away, not one that can't be read.
    #[test]
    fn a_log_named_by_a_link_is_followed_across_a_rotation() {
        use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
        let dir = tempfile::tempdir().unwrap();
        let (path, current) = (dir.path().join("app.log"), dir.path().join("current"));
        std::fs::write(&current, "one\nlast").unwrap();
        std::os::unix::fs::symlink("current", &path).unwrap();
        let rotated = std::sync::Arc::new(AtomicBool::new(false));
        let (renamed, made) = (rotated.clone(), std::sync::Arc::new(AtomicBool::new(false)));
        let (away, again) = (current.clone(), current.clone());
        let read = followed(
            &path,
            move || {
                std::fs::rename(&away, away.with_file_name("current.1")).unwrap();
                renamed.store(true, Relaxed);
            },
            || {},
            move |said| {
                // (Made once the reader has looked at the link naming
                // nothing: at its first update after the rename.)
                if rotated.load(Relaxed) && !made.swap(true, Relaxed) {
                    std::fs::write(&again, "fresh\n").unwrap();
                }
                !said.iter().any(|l| l == "fresh")
            },
        );
        assert_eq!(read, Some((["one", "last", "fresh"].map(String::from).to_vec(), None)));
    }

    /// A log moved away and back before the file seen at its name is
    /// opened is read on, once: it was read again from its start.
    #[test]
    fn a_log_renamed_back_before_it_is_opened_is_read_once() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("agent-olo-chrome.log");
        std::fs::write(&path, "one\n").unwrap();
        let (aside, other) = (dir.path().join("aside.log"), dir.path().join("other.log"));
        let (log, back) = (path.clone(), path.clone());
        let read = followed(
            &path,
            move || {
                std::fs::rename(&log, &aside).unwrap();
                std::fs::write(&log, "other\n").unwrap();
            },
            move || {
                use std::io::Write as _;
                std::fs::rename(&back, &other).unwrap();
                std::fs::rename(back.with_file_name("aside.log"), &back).unwrap();
                std::fs::OpenOptions::new().append(true).open(&back).unwrap().write_all(b"two\n").unwrap();
            },
            |said| !said.iter().any(|l| l == "two"),
        );
        assert_eq!(read, Some((["one", "two"].map(String::from).to_vec(), None)));
    }

    /// A followed log written again in place, its file the same, is read
    /// again from its start: cut short (the old text's last line, not yet
    /// ended, first), or truncated and written as long as before, or
    /// longer, between two looks. The old last line was lost, and a text
    /// written again was missed, or read on from where the old one ended,
    /// its first lines lost.
    #[test]
    fn a_log_written_again_in_place_is_read_from_its_start() {
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering::Relaxed};
        let cases: [(&str, &str, &[&str]); 3] = [("one\ntail", "fresh\n", &["one", "tail", "fresh"]), ("one\n", "two\n", &["one", "two"]), ("one\n", "two\nthree\n", &["one", "two", "three"])];
        let mut wrong = Vec::new();
        for (old, new, want) in cases {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("agent-olo-chrome.log");
            std::fs::write(&path, old).unwrap();
            let (written, heard) = (Arc::new(AtomicBool::new(false)), AtomicUsize::new(0));
            let (log, again, wanted) = (path.clone(), written.clone(), want.len());
            let read = followed(
                &path,
                // (Written again before the reader's first look.)
                move || {
                    std::fs::write(&log, new).unwrap();
                    again.store(true, Relaxed);
                },
                || {},
                // (Up to a look that finds nothing more once it is.)
                move |said| {
                    let before = heard.swap(said.len(), Relaxed);
                    !(written.load(Relaxed) && before == said.len()) && said.len() < wanted
                },
            );
            if read != Some((want.iter().map(|l| l.to_string()).collect(), None)) {
                wrong.push(format!("{old:?} written again as {new:?}: {read:?}"));
            }
        }
        assert!(wrong.is_empty(), "{wrong:#?}");
    }

    /// A log written again in place while it is read, as the lines read
    /// before it go out, longer, as long or shorter, is read again from
    /// its start, the old text's last line, not yet ended, first. Written
    /// again at every read, its next text longer each time, the read still
    /// ends: one start again, the next at the next look. The rest of a
    /// longer text was joined to the old last line, its start lost, and
    /// one as long or shorter was missed; written again at every read,
    /// the read never ended.
    #[test]
    fn a_log_written_again_while_it_is_read_is_read_from_its_start() {
        // (Longer: as long as the old text, "one\ntail", up to its first "x".)
        let fresh: fn(usize) -> String = |k| format!("fresh{k}!!{}\n", "x".repeat(80 + k));
        let owned = |l: &[&str]| l.iter().map(|l| l.to_string()).collect::<Vec<_>>();
        // (Each, what it is written again as, the kth time, whether at
        // every read, and the lines it gives.)
        type Case = (&'static str, fn(usize) -> String, bool, Vec<String>);
        let cases: [Case; 4] = [
            ("longer", fresh, false, owned(&["one", "tail", fresh(0).trim_end()])),
            ("as long", |_| "two\nnext".into(), false, owned(&["one", "tail", "two", "next"])),
            ("shorter", |_| "x\n".into(), false, owned(&["one", "tail", "x"])),
            ("longer, at every read", fresh, true, owned(&["one", "tail", fresh(1).trim_end()])),
        ];
        let mut wrong = Vec::new();
        for (case, next, every, want) in cases {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("agent-olo-chrome.log");
            std::fs::write(&path, "one\ntail").unwrap();
            let (done, finished) = std::sync::mpsc::channel();
            let log = path.clone();
            std::thread::spawn(move || {
                let (mut given, mut k) = (Vec::new(), 0);
                run_file(&log, false, Wake::default(), &mut |u| {
                    if let Update::Lines { new, .. } = u {
                        given.extend(new.into_iter().map(|l| l.message));
                        if k == 0 || every {
                            // (A hundred times: a read that doesn't end.)
                            if k == 100 {
                                return false;
                            }
                            std::fs::write(&log, next(k)).unwrap();
                            k += 1;
                        }
                    }
                    true
                });
                let _ = done.send((given, k));
            });
            let read = finished.recv_timeout(std::time::Duration::from_secs(75)).ok();
            if !read.as_ref().is_some_and(|(given, k)| *given == want && *k < 100) {
                wrong.push(format!("{case}: {read:?}"));
            }
        }
        assert!(wrong.is_empty(), "{wrong:#?}");
    }

    /// A log's line that never ends (a program printing progress dots, or
    /// bytes that aren't text) is given in pieces of `LONGEST` at most, a
    /// character cut by a piece's end kept whole, the reader asked after
    /// each whether to go on; so too after a line, the pieces out of step
    /// with the reads. It was kept growing without bound and never given,
    /// and the reader couldn't be stopped while it was written; then a
    /// piece after a line came to twice `LONGEST`.
    #[test]
    fn a_line_that_never_ends_is_given_in_pieces() {
        let mut text = vec![b'.'; LONGEST - 1];
        // (A character of three bytes across the first piece's end.)
        text.extend("€".as_bytes());
        text.extend(vec![b'.'; 2 * LONGEST]);
        let mut after = b"a\n".to_vec();
        after.extend(vec![b'.'; 2 * LONGEST]);
        let mut wrong = Vec::new();
        // (Each, the lines before its first piece, and whether it is text.)
        for (case, bytes, before, is_text) in [("text", text, 0, true), ("bytes that aren't text", vec![0x80; 3 * LONGEST], 0, false), ("after a line", after, 1, true)] {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("dots.log");
            std::fs::write(&path, &bytes).unwrap();
            // (A character cut by its end is held back: 3 bytes at most.)
            let piece = |m: &String| (LONGEST - 3..=LONGEST).contains(&m.chars().count()) && !(is_text && m.contains('\u{FFFD}'));
            let mut given = Vec::new();
            // (Up to the first piece.)
            run_file(&path, false, Wake::default(), &mut |u| {
                if let Update::Lines { new, .. } = u {
                    given.extend(new.into_iter().map(|l| l.message));
                }
                !given.iter().any(|m| m.len() >= LONGEST - 3)
            });
            if !(given.len() == before + 1 && piece(&given[before])) {
                wrong.push(format!("{case}: given {:?}", given.iter().map(String::len).collect::<Vec<_>>()));
            }
        }
        assert!(wrong.is_empty(), "{wrong:#?}");
    }

    /// A line written to a log as another file takes its name, after the
    /// reader last looked, still comes before what follows: the new
    /// file's lines, or the end where what took the name can't be read (a
    /// FIFO), with the old file's last line, not yet ended. It was lost.
    #[test]
    fn a_line_written_to_a_log_as_it_is_replaced_isnt_lost() {
        for fifo in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("agent-olo-chrome.log");
            std::fs::write(&path, "one\n").unwrap();
            let fresh = dir.path().join("fresh.log");
            let writer = std::sync::Arc::new(std::sync::Mutex::new(None::<std::fs::File>));
            let (log, kept) = (path.clone(), writer.clone());
            let read = followed(
                &path,
                move || {
                    *kept.lock().unwrap() = Some(std::fs::OpenOptions::new().append(true).open(&log).unwrap());
                    if fifo {
                        fifo_at(&fresh);
                    } else {
                        std::fs::write(&fresh, "fresh\n").unwrap();
                    }
                    std::fs::rename(&fresh, &log).unwrap();
                },
                move || {
                    use std::io::Write as _;
                    if let Some(mut old) = writer.lock().unwrap().take() {
                        old.write_all(if fifo { b"late\npartial" } else { b"late\n" }).unwrap();
                    }
                },
                |said| !said.iter().any(|l| l == "fresh"),
            );
            let want: &[&str] = if fifo { &["one", "late", "partial"] } else { &["one", "late", "fresh"] };
            let ended = |failed: &Failed| if fifo { failed.as_ref().is_some_and(|(_, looked)| *looked) } else { failed.is_none() };
            assert!(read.as_ref().is_some_and(|(said, failed)| said == want && ended(failed)), "replaced by a FIFO {fifo}: {read:?}");
        }
    }
}
