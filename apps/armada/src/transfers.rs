//! Files from the person's desktop to the host, as the app brings them: a paste (files
//! copied in Tracker, a picture) or a drop on an agent's terminal puts each file in that
//! agent's own folder on the host (`olo_armada_proto::files`), on a worker, its progress
//! shown under the terminal with a way to stop it; then its path is typed in the terminal,
//! quoted for a shell, through its own paste. Where they go is chosen in one place
//! ([`ArmadaApp::terminal_files`]), for the terminal's lock to turn (ARMADA-HOST-4 B: a
//! locked agent's terminal gives them to the message bar's attachments instead).

use std::io::{BufRead as _, BufReader, Read, Write as _};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use olo_armada_proto::files::{self as f, FileAnswer, FileAsk, PastedFile};
use olo_armada_proto::{AgentView, Request, ResponseData, RpcReply};
use olo_kit::{Cx, Element, IntoElement as _, ParentElement as _, Styled as _, clipboard, div, px};
use olo_kit_base::files::format_size;
use olo_kit_base::{clipboard::FILES, metrics as m};

use crate::terminal_view::{PASTE_QUEUE_BYTES, Ticket};
use crate::transport::ArmadaConn;
use crate::{ArmadaApp, Msg};

/// What the clipboard holds, as a paste takes it.
#[derive(Clone, Debug)]
pub enum Clipboard {
    /// Files copied (in Tracker, a file manager): those that are files here.
    Files(Vec<PathBuf>),
    Text(String),
    /// Terminal text exceeded the clipboard read limit. Drop input queued behind it.
    TextTooLarge,
    /// A picture, of its own kind.
    Picture { mime: String, bytes: Vec<u8> },
    Nothing,
}

/// Whether the clipboard offers files or a picture (as last heard: nothing is read).
pub fn offers_files() -> bool {
    clipboard::types().iter().any(|t| FILES.contains(&t.as_str()) || t.starts_with("image/"))
}

/// What the clipboard holds as a file to attach (a pin's `attach` block), handed to `then`
/// when read: files copied, where they are files here; else a picture, though it has its
/// address as text too; never its words.
pub fn read_files_or_picture(then: impl FnOnce(Clipboard) + Send + 'static) {
    read_clipboard(|types| wanted(types, false), then, clipboard::paste_bounded_first);
}

type Choose = fn(&[String]) -> Vec<(String, usize)>;
type Decode = fn(String, clipboard::Transfer) -> Option<Clipboard>;
type ReadReply = Box<dyn FnOnce(Option<Clipboard>) + Send>;

fn read_clipboard(choose: Choose, then: impl FnOnce(Clipboard) + Send + 'static, mut read: impl FnMut(Choose, Decode, ReadReply)) {
    read(choose, clipboard_value, Box::new(move |got| then(got.unwrap_or(Clipboard::Nothing))));
}

// The list has room for 100 Linux paths of up to 4 KiB each, even if every byte needs URI escaping.
const FILE_LIST_MOST: usize = 2 << 20;
// CRLF takes twice the space of LF in the terminal's queue.
const TEXT_MOST: usize = 2 * PASTE_QUEUE_BYTES;

fn text_offer(types: &[String]) -> Option<(String, usize)> {
    let mime = clipboard::TEXT_TYPES.into_iter().find_map(|mime| types.iter().find(|t| t.as_str() == mime))?;
    Some((mime.clone(), TEXT_MOST))
}

/// Text-only terminals use the same limit and line endings as a paste
/// that also offers files. They never ask the owner to send a picture.
pub(crate) fn read_terminal_text(then: impl FnOnce(Clipboard) + Send + 'static) {
    read_clipboard(|types| text_offer(types).into_iter().collect(), then, clipboard::paste_bounded_first);
}

/// Local files take precedence, then terminal text, then a picture.
fn wanted(types: &[String], include_text: bool) -> Vec<(String, usize)> {
    let offered = |mime: &str| types.iter().find(|t| t.as_str() == mime);
    let mut wanted = Vec::new();
    if let Some(mime) = FILES.into_iter().find_map(offered) {
        wanted.push((mime.clone(), FILE_LIST_MOST));
    }
    if include_text {
        wanted.extend(text_offer(types));
    }
    if let Some(mime) = offered("image/png").or_else(|| types.iter().find(|t| t.starts_with("image/"))) {
        wanted.push((mime.clone(), clipboard::OFFERED_MOST));
    }
    wanted
}

fn clipboard_value(mime: String, data: clipboard::Transfer) -> Option<Clipboard> {
    let is_text = clipboard::TEXT_TYPES.contains(&mime.as_str());
    let bytes = match data {
        Ok(bytes) => bytes,
        Err(clipboard::ReadError::TooLarge) if is_text => return Some(Clipboard::TextTooLarge),
        Err(clipboard::ReadError::TooLarge) => return Some(Clipboard::Nothing),
        Err(clipboard::ReadError::Unavailable) => return None,
    };
    if FILES.contains(&mime.as_str()) {
        let (paths, _) = olo_kit_base::clipboard::copied_files(&mime, &bytes)?;
        let here: Vec<_> = paths.into_iter().filter(|p| std::fs::symlink_metadata(p).is_ok()).collect();
        (!here.is_empty()).then_some(Clipboard::Files(here))
    } else if is_text {
        let text = String::from_utf8(bytes).ok().filter(|t| !t.is_empty())?;
        Some(Clipboard::Text(text.replace("\r\n", "\n")))
    } else {
        (!bytes.is_empty()).then_some(Clipboard::Picture { mime, bytes })
    }
}

/// Where files pasted or dropped on the terminal go ([`ArmadaApp::terminal_files`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Dest {
    /// Put in the agent's folder on the host, their paths typed in the terminal.
    Terminal,
}

/// The agent a paste is for, as it was when pasted: its run too, so that what arrives
/// after another run began, or another agent was shown, is typed into none.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Target {
    /// The host's entry, as the app keys it.
    pub host: String,
    pub tree_id: String,
    pub handle: String,
    /// The agent's id, as another can have its name later: none where the host doesn't read
    /// it ([`ArmadaApp::id_for_files`]).
    pub agent_id: Option<String>,
    pub pty_id: Option<String>,
    pub into: Dest,
}

/// A file to put: one of this computer's, or a picture's bytes with the name given it
/// (held once, whoever holds them till they go: a pin's attach block holds a pasted one).
pub(crate) enum Source {
    Path(PathBuf),
    Bytes { name: String, bytes: Arc<[u8]> },
}

/// How far an upload is: the file going (the `index`th of `count`) and the bytes of all.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Progress {
    pub name: String,
    pub index: usize,
    pub count: usize,
    pub done: u64,
    pub total: u64,
}

impl Progress {
    pub(crate) fn upload_label(&self) -> String {
        if self.count > 1 {
            olo_kit::tr!("Uploading {} of {}: {}…", self.index, self.count, self.name)
        } else {
            olo_kit::tr!("Uploading {}…", self.name)
        }
    }
}

/// How an upload ended: the paths on the host of those that arrived, and why the rest
/// didn't (said once), or that the person stopped it; and the names of any of it left in
/// the agent's folder that were to be taken away and couldn't be.
#[derive(Clone, Debug, Default)]
pub struct Uploaded {
    pub paths: Vec<String>,
    pub failed: Option<String>,
    pub stopped: bool,
    pub left: Vec<String>,
    /// Files the host was told were taken and never confirmed kept: they may be there or not.
    unsure: Vec<String>,
}

/// An upload under way.
pub struct Upload {
    pub target: Target,
    pub stop: Arc<AtomicBool>,
    pub progress: Progress,
    /// Stop was pressed: said at once, while what arrived is taken away.
    pub stopping: bool,
}

#[derive(Clone, Debug)]
pub struct Offer {
    ticket: Ticket,
    target: Target,
    from: Option<std::sync::Weak<ArmadaConn>>,
    fork: bool,
    running: bool,
}

#[derive(Clone, Debug)]
pub enum FilesMsg {
    /// Files dropped on the terminal (their paths), or a paste there that the clipboard
    /// offers files or a picture to (none: it is read).
    Offered(Ticket, Option<Vec<PathBuf>>),
    /// What the clipboard held, pasted into `Dest`.
    Pasted(Box<Offer>, Clipboard),
    Progress(Progress),
    Done(Ticket, Target, Uploaded),
    Stop,
    /// The Agent menu's Remove Pasted Files…: what is there read, then asked about.
    RemovePasted,
    /// What was pasted into that agent, read as it was chosen on that host (its key); or why not.
    PastedRead(String, Result<PastedHere, String>),
    /// The alert's Remove: the files it named.
    RemovePastedConfirmed(PastedHere),
    /// How many went, or why not.
    PastedRemoved(PastedHere, Result<(), String>),
}

/// What people pasted into an agent's own folder, as read from its host when Remove Pasted
/// Files… was chosen: what its alert names, and all that its Remove takes, on that host
/// alone (the same tree and handle on another host are another agent).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PastedHere {
    /// The host it was read on ([`ArmadaApp::host_key`]'s).
    pub host: String,
    pub tree_id: String,
    pub handle: String,
    /// As [`Target::agent_id`].
    pub agent_id: Option<String>,
    pub files: Vec<PastedFile>,
}

/// "pasted-2026-12-07-221503.png": when (UTC, a name and not a time to read), with no
/// spaces (an agent reads a path with one as two words), its kind's ending.
pub(crate) fn picture_name(mime: &str) -> String {
    let ending = match mime {
        "image/jpeg" => "jpg",
        "image/svg+xml" => "svg",
        m => m.strip_prefix("image/").filter(|e| !e.is_empty() && e.chars().all(|c| c.is_ascii_alphanumeric())).unwrap_or("png"),
    };
    let secs = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs());
    let (days, rest) = (secs / 86_400, secs % 86_400);
    // (Days to a date: Howard Hinnant's civil_from_days.)
    let z = days as i64 + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    format!("pasted-{year:04}-{month:02}-{day:02}-{:02}{:02}{:02}.{ending}", rest / 3600, rest / 60 % 60, rest % 60)
}

/// How long a host may take nothing, or say nothing, before an upload is given up.
pub(crate) const HOST_SILENT: Duration = Duration::from_secs(90);
/// How soon Stop is heard while a host takes nothing.
pub(crate) const STOP_HEARD: Duration = Duration::from_millis(250);
/// How long taking files away may take, all of it: a host that says nothing is not waited
/// on past this (Stop is a minute's silence otherwise).
pub(crate) const TAKE_AWAY_WITHIN: Duration = Duration::from_secs(10);

/// The files an alert named (`here`, as read when it was asked for) taken away: those
/// alone, never what was pasted since; one already gone doesn't refuse the rest.
fn remove_named(conn: &Arc<ArmadaConn>, here: &PastedHere) -> Result<(), String> {
    let left = remove_files(conn, &here.tree_id, &here.handle, here.agent_id.clone(), here.files.iter().map(|p| p.name.clone()).collect()).map_err(|(_, why)| why)?;
    match left_said(&here.handle, &left) {
        Some(why) => Err(why),
        None => Ok(()),
    }
}

/// The files of `sources` put in `target`'s agent's folder on the host (up to 6 parallel
/// streams over QUIC, serial over SSH and local Unix, with returned `paths` preserving
/// input order), `progress` told as they go (at most ten times a second); stopped where
/// `stop` is set, and then what had arrived of them taken away too: a stopped paste leaves
/// nothing. (What couldn't be taken away in [`TAKE_AWAY_WITHIN`] is named in `left`.)
fn upload(conn: &Arc<ArmadaConn>, target: &Target, sources: Vec<Source>, stop: &AtomicBool, progress: &(dyn Fn(Progress) + Sync)) -> Uploaded {
    upload_with_progress_interval(conn, target, sources, stop, Duration::from_millis(100), progress)
}

fn upload_with_progress_interval(conn: &Arc<ArmadaConn>, target: &Target, sources: Vec<Source>, stop: &AtomicBool, progress_interval: Duration, progress: &(dyn Fn(Progress) + Sync)) -> Uploaded {
    let mut out = put_each_with_progress_interval(conn, target, sources, stop, progress_interval, progress);
    let name = |path: &String| std::path::Path::new(path).file_name().map(|n| n.to_string_lossy().into_owned());
    // (The one under way the host takes away itself; and where the paste failed, the one
    // whose end the host never said, which it may have kept.)
    let going: Vec<String> = if out.stopped { std::mem::take(&mut out.paths).iter().chain(out.unsure.iter()).filter_map(name).collect() } else { out.unsure.iter().filter_map(name).collect() };
    out.left = take_away(conn, &target.tree_id, &target.handle, target.agent_id.as_deref(), going);
    out
}

/// Files `files` (attached: this computer's, or a pasted picture's bytes) put in agent
/// `handle`'s own folder for what names them (the bar's message, a pin's press), as a paste
/// puts them (up to 6 parallel streams over QUIC, serial over SSH and local Unix, with
/// returned `paths` preserving input order), each read as it is now, `progress` told as
/// they go; what arrived of one that failed taken away. The paths on the host of those put.
/// (Nothing is typed: what goes with them names them.) `agent_id`: in that agent's alone,
/// refused where another has its name by now.
pub(crate) fn put_for_message(
    conn: &Arc<ArmadaConn>,
    tree_id: &str,
    handle: &str,
    agent_id: Option<&str>,
    files: Vec<crate::attachments::Attached>,
    stop: &AtomicBool,
    progress: &(dyn Fn(Progress) + Sync),
) -> Uploaded {
    let target = Target { host: String::new(), tree_id: tree_id.to_owned(), handle: handle.to_owned(), agent_id: agent_id.map(str::to_owned), pty_id: None, into: Dest::Terminal };
    let mut out = upload(conn, &target, files.into_iter().map(crate::attachments::Attached::into_source).collect(), stop, progress);
    // (A message's files are all or none: those put before one failed, taken away.)
    if out.failed.is_some() {
        let put: Vec<String> = std::mem::take(&mut out.paths).iter().filter_map(|p| std::path::Path::new(p).file_name().map(|n| n.to_string_lossy().into_owned())).collect();
        out.left.extend(take_away(conn, tree_id, handle, agent_id, put));
    }
    out
}

/// Files `names`, put in agent `agent_id`'s folder for what then didn't go, taken away again:
/// those that may still be there, for [`left_said`]. They are left where it has no id
/// ([`ArmadaApp::id_for_files`]): another agent can have its name by now, and files of those
/// names of its own.
#[must_use]
pub(crate) fn take_away(conn: &Arc<ArmadaConn>, tree_id: &str, handle: &str, agent_id: Option<&str>, names: Vec<String>) -> Vec<String> {
    if names.is_empty() {
        return names;
    }
    let Some(id) = agent_id else { return names };
    match remove_files(conn, tree_id, handle, Some(id.to_owned()), names.clone()) {
        Ok(there) => there,
        // (Gone with the agent's folder, as it left the project.)
        Err((Some(code), _)) if matches!(code.as_str(), "agent_left" | "no_agent") => Vec::new(),
        Err(_) => names,
    }
}

/// How many files [`left_said`] names before it says how many more.
const LEFT_NAMED: usize = 3;

fn remove_pasted_menu() -> String {
    olo_kit::words::menu_path(&["Agent", "Remove Pasted Files…"])
}

/// What is said beside why a message or a press wasn't sent, where files `names` of it may
/// still be in agent `handle`'s folder: which, and how to empty it (the menu takes all that was
/// pasted into the agent shown). None where there are none.
pub(crate) fn left_said(handle: &str, names: &[String]) -> Option<String> {
    let menu = remove_pasted_menu();
    let quoted: Vec<String> = names.iter().take(LEFT_NAMED).map(|name| olo_kit::tr!("“{}”", name).to_owned()).collect();
    match names {
        [] => None,
        [name] => Some(olo_kit::tr!("“{}” may still be in {}’s folder. To remove all files pasted there, open {} and choose {}.", name, handle, handle, menu)),
        _ => {
            let listed = match names.len() - quoted.len() {
                0 => quoted.join(", "),
                more => olo_kit::tr!("{} and {} more", quoted.join(", "), more),
            };
            Some(olo_kit::tr!("{} may still be in {}’s folder. To remove all files pasted there, open {} and choose {}.", listed, handle, handle, menu))
        }
    }
}

/// Why files weren't removed: the host's code, where it gave one, and why in words.
type NotRemoved = (Option<String>, String);

/// Files `names` of agent `handle`'s folder of pasted files removed (`agent_id`: from that
/// one's alone): those of them still there (one already gone doesn't refuse the rest), all
/// within [`TAKE_AWAY_WITHIN`], or why not (a host that says nothing is not waited on past it).
/// Those the host still lists after it: an older one says that a removal went well which failed.
fn remove_files(conn: &Arc<ArmadaConn>, tree_id: &str, handle: &str, agent_id: Option<String>, names: Vec<String>) -> Result<Vec<String>, NotRemoved> {
    let (said, heard) = std::sync::mpsc::channel();
    let (conn, tree_id, handle) = (conn.clone(), tree_id.to_owned(), handle.to_owned());
    let asked = std::thread::Builder::new().name("armada-take-away".into()).spawn(move || {
        let there = |names: Vec<String>, files: &[PastedFile]| names.into_iter().filter(|n| files.iter().any(|p| &p.name == n)).collect::<Vec<_>>();
        let remove = |names: Vec<String>| {
            let request = Request::PastedRemove { tree_id: tree_id.clone(), handle: handle.clone(), agent_id: agent_id.clone(), names: names.clone(), all: false };
            match conn.call_reply(request).map_err(|e| (None, e))? {
                reply if !reply.ok => Err((reply.error_code, reply.error.unwrap_or_default())),
                RpcReply { data: Some(ResponseData::Pasted { files, .. }), .. } => Ok(there(names, &files)),
                _ => Ok(Vec::new()),
            }
        };
        let done = match remove(names.clone()) {
            // (One of them already gone: those still there.)
            Err((Some(code), _)) if code == "no_file" => match conn.call(Request::PastedList { tree_id: tree_id.clone(), handle: handle.clone() }) {
                Ok(ResponseData::Pasted { files, .. }) => match there(names, &files) {
                    there if there.is_empty() => Ok(there),
                    there => remove(there),
                },
                Ok(_) => Err((None, olo_kit::tr!("the host’s answer wasn’t understood ({})", "pasted_list"))),
                Err(e) => Err((None, e)),
            },
            done => done,
        };
        let _ = said.send(done);
    });
    if let Err(e) = asked {
        return Err((None, e.to_string()));
    }
    heard.recv_timeout(TAKE_AWAY_WITHIN).unwrap_or_else(|_| Err((None, olo_kit::tr!("the host said nothing for {} seconds", TAKE_AWAY_WITHIN.as_secs()))))
}

/// Small files (`<= 64 KiB`) pipeline their payload immediately after the `Put` header,
/// eliminating 1 WAN RTT while still reading `first` `FileAnswer` before returning any
/// write error so server refusals are never masked by `EPIPE`/`ECONNRESET`.
const PIPELINE_MAX: u64 = 64 * 1024;
/// Buffer size for file upload byte streaming (256 KiB).
pub(crate) const COPY_BUF_BYTES: usize = 256 * 1024;

trait ReadSeek: std::io::Read + std::io::Seek + Send {}
impl<T: std::io::Read + std::io::Seek + Send> ReadSeek for T {}

struct PutFile {
    name: String,
    size: u64,
    bytes: Box<dyn ReadSeek>,
}

/// Cancellation signal distinguishing explicit user Stop from a peer-worker
/// error abort inside a parallel QUIC batch.
#[derive(Clone, Copy)]
pub(crate) struct Cancel<'a> {
    user: &'a AtomicBool,
    abort: Option<&'a AtomicBool>,
}

impl<'a> Cancel<'a> {
    pub(crate) fn user(stop: &'a AtomicBool) -> Self {
        Self { user: stop, abort: None }
    }

    pub(crate) fn with_abort(stop: &'a AtomicBool, abort: &'a AtomicBool) -> Self {
        Self { user: stop, abort: Some(abort) }
    }

    pub(crate) fn is_stopped(self) -> bool {
        self.user.load(Ordering::Relaxed)
    }

    pub(crate) fn is_cancelled(self) -> bool {
        self.is_stopped() || self.abort.is_some_and(|a| a.load(Ordering::Relaxed))
    }
}

/// Typed failure from reading a `FileAnswer` line on a file transfer stream,
/// keeping stream-ended/EOF distinct from other errors independent of locale.
pub(crate) enum AnswerError {
    Ended(String),
    Other(String),
}

impl AnswerError {
    pub(crate) fn into_message(self) -> String {
        match self {
            Self::Ended(m) | Self::Other(m) => m,
        }
    }
}

enum PutOutcome {
    Done(Option<String>),
    Stopped(Option<String>),
    /// Cancelled by a sibling worker's error (not user Stop); carries any path
    /// already confirmed `TAKEN` so the caller removes it cleanly.
    Aborted { unsure: Option<String> },
    /// Refused with `code == "full"` during parallel flight; rewind and retry
    /// serially once in-flight siblings release their daemon reservations.
    QuotaRetry(PutFile),
    Failed { why: String, unsure: Option<String> },
}

fn put_one(conn: &ArmadaConn, target: &Target, file: PutFile, cancel: Cancel<'_>, copy_buf: &mut [u8], allow_quota_retry: bool, mut on_delta: impl FnMut(u64)) -> PutOutcome {
    let cancelled = |path: Option<String>| if cancel.is_stopped() { PutOutcome::Stopped(path) } else { PutOutcome::Aborted { unsure: path } };
    if cancel.is_cancelled() {
        return cancelled(None);
    }
    let PutFile { name, size, mut bytes } = file;
    let failed = |why: String| olo_kit::tr!("Couldn’t upload “{}”: {}.", name, olo_kit_base::words::of_said(why.trim_end_matches('.')));
    let put = FileAsk::Put { tree_id: target.tree_id.clone(), handle: target.handle.clone(), agent_id: target.agent_id.clone(), name: name.clone(), size, confirms: true };
    let (stream, quic_cancel) = match conn.open_files_cancellable(put) {
        Ok(opened) => opened,
        Err(e) => return PutOutcome::Failed { why: failed(e), unsure: None },
    };
    // (Written and read a little at a time: a host that stops taking it, or answering,
    // paused or its network stalled, mustn't keep Stop from being heard.)
    let _ = stream.set_read_timeout(Some(STOP_HEARD));
    let _ = stream.set_write_timeout(Some(STOP_HEARD));
    let Ok(mut to_host) = stream.try_clone() else {
        quic_cancel.cancel();
        return PutOutcome::Failed { why: failed(olo_kit::tr!("the host couldn’t be reached").into()), unsure: None };
    };
    let mut answers = BufReader::with_capacity(16 * 1024, stream);
    // Declared AFTER `to_host` and `answers` so early returns drop `quic_guard` first and
    // reset the QUIC stream before closing the local socketpair signals EOF.
    let mut quic_guard = crate::transport::CancelOnDrop::arm(quic_cancel);
    let mut prev_sent = 0u64;
    let pipelined = size <= PIPELINE_MAX;
    let write_res = if pipelined {
        send_bytes_cancel(&mut bytes, &mut to_host, size, cancel, copy_buf, |_, sent| {
            let delta = sent.saturating_sub(prev_sent);
            if delta > 0 {
                prev_sent = sent;
                on_delta(delta);
            }
        })
    } else {
        Ok(true)
    };
    // Always read the server's first FileAnswer before acting on a pipelined write error so
    // an early refusal + socket close surfaces the exact server error instead of broken pipe.
    match answer_typed(&mut answers, cancel) {
        Ok(Some(first)) if first.ok => {}
        Ok(Some(first)) if allow_quota_retry && first.code.as_deref() == Some("full") => {
            return PutOutcome::QuotaRetry(PutFile { name, size, bytes });
        }
        Ok(Some(first)) => return PutOutcome::Failed { why: failed(first.why()), unsure: None },
        Ok(None) => return cancelled(None),
        Err(e) => {
            let why = match (write_res, e) {
                (Err(w), AnswerError::Ended(_)) => w,
                (_, e) => e.into_message(),
            };
            return PutOutcome::Failed { why: failed(why), unsure: None };
        }
    }
    if pipelined {
        match write_res {
            Ok(true) => {}
            Ok(false) => return cancelled(None),
            Err(why) => return PutOutcome::Failed { why: failed(why), unsure: None },
        }
    } else {
        match send_bytes_cancel(&mut bytes, &mut to_host, size, cancel, copy_buf, |_, sent| {
            let delta = sent.saturating_sub(prev_sent);
            if delta > 0 {
                prev_sent = sent;
                on_delta(delta);
            }
        }) {
            Ok(true) => {}
            Ok(false) => return cancelled(None),
            Err(why) => return PutOutcome::Failed { why: failed(why), unsure: None },
        }
    }
    match answer_typed(&mut answers, cancel) {
        // (The host keeps it once it hears we have its path, and says so: one stopped
        // before then is taken away there, as nothing of it would be told here.)
        Ok(Some(last)) if last.ok && last.confirm => {
            if cancel.is_cancelled() {
                return cancelled(None);
            }
            if to_host.write_all(format!("{}\n", f::TAKEN).as_bytes()).is_err() {
                return PutOutcome::Failed { why: failed(olo_kit::tr!("the connection ended").to_owned()), unsure: None };
            }
            match answer_typed(&mut answers, cancel) {
                Ok(Some(kept)) if kept.ok => {
                    quic_guard.disarm();
                    PutOutcome::Done(last.path)
                }
                // (Taken, so kept there: taken away with the rest of what arrived.)
                Ok(None) => cancelled(last.path),
                // (Said taken, and its end never said: it may be there, and is taken away.)
                Ok(Some(kept)) => PutOutcome::Failed { why: failed(kept.why()), unsure: last.path },
                Err(e) => PutOutcome::Failed { why: failed(e.into_message()), unsure: last.path },
            }
        }
        Ok(Some(last)) if last.ok => {
            quic_guard.disarm();
            PutOutcome::Done(last.path)
        }
        Ok(Some(last)) => PutOutcome::Failed { why: failed(last.why()), unsure: None },
        Ok(None) => cancelled(None),
        Err(e) => PutOutcome::Failed { why: failed(e.into_message()), unsure: None },
    }
}

fn put_each_with_progress_interval(
    conn: &ArmadaConn,
    target: &Target,
    sources: Vec<Source>,
    stop: &AtomicBool,
    progress_interval: Duration,
    progress: &(dyn Fn(Progress) + Sync),
) -> Uploaded {
    let mut out = Uploaded::default();
    // (Each opened first: a folder, or one not there, is said before anything goes.)
    let mut opened = Vec::new();
    for source in sources {
        match source {
            Source::Path(path) => {
                let name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| "file".into());
                // (Opened without waiting, then looked at: a pipe's open waits for a writer.)
                let file = match std::os::unix::fs::OpenOptionsExt::custom_flags(std::fs::OpenOptions::new().read(true), libc::O_NONBLOCK).open(&path) {
                    Ok(file) => file,
                    Err(e) => {
                        // (In words, never the system's: a file attached to a pin and gone
                        // at its press was "No such file or directory (os error 2)" on its
                        // block, 2026-12-09.)
                        out.failed = Some(match e.kind() {
                            std::io::ErrorKind::NotFound => olo_kit::tr!("Couldn’t upload “{}”: it’s no longer there.", name),
                            std::io::ErrorKind::PermissionDenied => olo_kit::tr!("Couldn’t upload “{}”: it can’t be read.", name),
                            _ => olo_kit::tr!("Couldn’t upload “{}”: {}.", name, e),
                        });
                        return out;
                    }
                };
                match file.metadata() {
                    Ok(meta) if meta.is_file() => opened.push((name, meta.len(), Box::new(file) as Box<dyn ReadSeek>)),
                    Ok(meta) if meta.is_dir() => {
                        out.failed = Some(olo_kit::tr!("“{}” is a folder: Olo Agent Armada pastes files. Paste the files in it, or an archive of it.", name));
                        return out;
                    }
                    _ => {
                        out.failed = Some(olo_kit::tr!("“{}” isn’t a file: nothing was uploaded.", name));
                        return out;
                    }
                }
            }
            Source::Bytes { name, bytes } => opened.push((name, bytes.len() as u64, Box::new(std::io::Cursor::new(bytes)) as Box<dyn ReadSeek>)),
        }
    }
    let total: u64 = opened.iter().map(|(_, size, _)| size).sum();
    let count = opened.len();
    let concurrency = conn.file_upload_concurrency().min(count.max(1));
    if concurrency <= 1 {
        let mut done = 0u64;
        let mut told = Instant::now();
        let mut copy_buf = vec![0u8; COPY_BUF_BYTES];
        for (index, (name, size, bytes)) in opened.into_iter().enumerate() {
            let tell = |done: u64| progress(Progress { name: name.clone(), index: index + 1, count, done, total });
            tell(done);
            let mut file_done = 0u64;
            let outcome = put_one(conn, target, PutFile { name: name.clone(), size, bytes }, Cancel::user(stop), &mut copy_buf, false, |delta| {
                file_done += delta;
                if told.elapsed() >= progress_interval {
                    told = Instant::now();
                    tell(done + file_done);
                }
            });
            done += size;
            match outcome {
                PutOutcome::Done(path) => out.paths.extend(path),
                PutOutcome::Stopped(path) => {
                    out.paths.extend(path);
                    out.stopped = true;
                    return out;
                }
                PutOutcome::Aborted { unsure } => {
                    out.unsure.extend(unsure);
                    return out;
                }
                PutOutcome::QuotaRetry(_) => unreachable!("serial upload does not return QuotaRetry"),
                PutOutcome::Failed { why, unsure } => {
                    out.unsure.extend(unsure);
                    out.failed = Some(why);
                    return out;
                }
            }
        }
        return out;
    }

    // Parallel bounded uploads (QUIC only): preserve original `out.paths` ordering, stop
    // dequeuing new files on first failure or Stop, collect every ambiguous file into
    // `out.unsure` so `upload` cleans them all up, and fall back serially if concurrent
    // reservations hit a tight daemon folder quota (`code == "full"`).
    use std::collections::VecDeque;
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicU64, AtomicUsize};

    let queue: Mutex<VecDeque<(usize, PutFile)>> = Mutex::new(
        opened.into_iter().enumerate().map(|(i, (name, size, bytes))| (i, PutFile { name, size, bytes })).collect(),
    );
    let results: Mutex<Vec<Option<PutOutcome>>> = Mutex::new((0..count).map(|_| None).collect());
    let quota_retries: Mutex<Vec<(usize, PutFile)>> = Mutex::new(Vec::new());
    let abort = AtomicBool::new(false);
    let serial_fallback = AtomicBool::new(false);
    let done_bytes = AtomicU64::new(0);
    // Per-source high-water byte count already credited into `done_bytes` so a
    // quota retry never moves displayed progress backwards or double-counts.
    let credited: Vec<AtomicU64> = (0..count).map(|_| AtomicU64::new(0)).collect();
    let finished_files = AtomicUsize::new(0);
    let last_told = Mutex::new(Instant::now() - Duration::from_secs(1));

    let cancel = Cancel::with_abort(stop, &abort);
    std::thread::scope(|scope| {
        for _ in 0..concurrency {
            scope.spawn(|| {
                let mut copy_buf = vec![0u8; COPY_BUF_BYTES];
                loop {
                    if cancel.is_cancelled() || serial_fallback.load(Ordering::Relaxed) {
                        break;
                    }
                    let next = queue.lock().unwrap().pop_front();
                    let Some((index, file)) = next else { break };
                    let name = file.name.clone();
                    {
                        let mut guard = last_told.lock().unwrap();
                        if guard.elapsed() >= progress_interval || index == 0 {
                            *guard = Instant::now();
                            let shown_idx = (finished_files.load(Ordering::Relaxed) + 1).min(count);
                            progress(Progress { name: name.clone(), index: shown_idx, count, done: done_bytes.load(Ordering::Relaxed).min(total), total });
                        }
                    }
                    let mut file_sent = 0u64;
                    let outcome = put_one(conn, target, file, cancel, &mut copy_buf, true, |delta| {
                        file_sent += delta;
                        credited[index].store(file_sent, Ordering::Relaxed);
                        done_bytes.fetch_add(delta, Ordering::Relaxed);
                        if let Ok(mut guard) = last_told.try_lock()
                            && guard.elapsed() >= progress_interval
                        {
                            *guard = Instant::now();
                            let shown_idx = (finished_files.load(Ordering::Relaxed) + 1).min(count);
                            progress(Progress { name: name.clone(), index: shown_idx, count, done: done_bytes.load(Ordering::Relaxed).min(total), total });
                        }
                    });
                    if let PutOutcome::QuotaRetry(file) = outcome {
                        serial_fallback.store(true, Ordering::Relaxed);
                        quota_retries.lock().unwrap().push((index, file));
                        break;
                    }
                    let failed_or_stopped = matches!(outcome, PutOutcome::Failed { .. } | PutOutcome::Stopped(_));
                    let aborted = matches!(outcome, PutOutcome::Aborted { .. });
                    finished_files.fetch_add(1, Ordering::Relaxed);
                    results.lock().unwrap()[index] = Some(outcome);
                    if failed_or_stopped {
                        abort.store(true, Ordering::Relaxed);
                        break;
                    }
                    if aborted {
                        break;
                    }
                }
            });
        }
    });

    let mut results = results.into_inner().unwrap();
    if serial_fallback.load(Ordering::Relaxed) && !stop.load(Ordering::Relaxed) && !abort.load(Ordering::Relaxed) {
        // In-flight parallel siblings have finished and released their daemon `Held`
        // reservations. Rewind refused files and upload the remaining batch serially,
        // storing outcomes back into `results[index]` to preserve exact file ordering.
        let mut remaining = quota_retries.into_inner().unwrap();
        remaining.extend(queue.into_inner().unwrap());
        remaining.sort_by_key(|(idx, _)| *idx);
        let mut copy_buf = vec![0u8; COPY_BUF_BYTES];
        let mut told = last_told.into_inner().unwrap();
        for (index, mut file) in remaining {
            if stop.load(Ordering::Relaxed) {
                break;
            }
            if let Err(e) = file.bytes.seek(std::io::SeekFrom::Start(0)) {
                results[index] = Some(PutOutcome::Failed {
                    why: olo_kit::tr!("Couldn’t upload “{}”: {}.", file.name, olo_kit_base::words::of_said(e.to_string().trim_end_matches('.'))),
                    unsure: None,
                });
                break;
            }
            let name = file.name.clone();
            if told.elapsed() >= progress_interval {
                told = Instant::now();
                let shown_idx = (finished_files.load(Ordering::Relaxed) + 1).min(count);
                progress(Progress { name: name.clone(), index: shown_idx, count, done: done_bytes.load(Ordering::Relaxed).min(total), total });
            }
            let prev = credited[index].load(Ordering::Relaxed);
            let mut file_sent = 0u64;
            let outcome = put_one(conn, target, file, Cancel::user(stop), &mut copy_buf, false, |delta| {
                let before = file_sent.max(prev);
                file_sent += delta;
                let after = file_sent.max(prev);
                let add = after - before;
                if add > 0 {
                    credited[index].store(after, Ordering::Relaxed);
                    done_bytes.fetch_add(add, Ordering::Relaxed);
                }
                if told.elapsed() >= progress_interval {
                    told = Instant::now();
                    let shown_idx = (finished_files.load(Ordering::Relaxed) + 1).min(count);
                    progress(Progress { name: name.clone(), index: shown_idx, count, done: done_bytes.load(Ordering::Relaxed).min(total), total });
                }
            });
            let end_serial = !matches!(outcome, PutOutcome::Done(_));
            finished_files.fetch_add(1, Ordering::Relaxed);
            results[index] = Some(outcome);
            if end_serial {
                break;
            }
        }
    }

    for slot in results.into_iter().flatten() {
        match slot {
            PutOutcome::Done(path) => out.paths.extend(path),
            PutOutcome::Stopped(path) => {
                out.paths.extend(path);
                out.stopped = true;
            }
            PutOutcome::Aborted { unsure } => {
                out.unsure.extend(unsure);
            }
            PutOutcome::QuotaRetry(_) => {}
            PutOutcome::Failed { why, unsure } => {
                out.unsure.extend(unsure);
                if out.failed.is_none() {
                    out.failed = Some(why);
                }
            }
        }
    }
    if stop.load(Ordering::Relaxed) {
        out.stopped = true;
    }
    out
}

/// The host's next answer on a file's stream; none where `cancel` was triggered as it
/// waited. Read a quarter second at a time (the stream's read timeout, [`STOP_HEARD`]),
/// `cancel` looked at between: [`HOST_SILENT`] of nothing is a failure.
pub(crate) fn answer_typed(from: &mut BufReader<std::os::unix::net::UnixStream>, cancel: Cancel<'_>) -> Result<Option<FileAnswer>, AnswerError> {
    read_frame_typed(from, cancel, f::MAX_FILES_HEADER)
}

/// The FILES byte pump, shared by terminal pastes and File Manager uploads,
/// using a caller-owned buffer so multi-file batches reuse one 256 KiB buffer.
pub(crate) fn send_bytes_with_buf(
    file: &mut impl std::io::Read,
    to: &mut std::os::unix::net::UnixStream,
    size: u64,
    stop: &AtomicBool,
    buf: &mut [u8],
    sent_bytes: impl FnMut(&[u8], u64),
) -> Result<bool, String> {
    send_bytes_cancel(file, to, size, Cancel::user(stop), buf, sent_bytes)
}

fn send_bytes_cancel(
    file: &mut impl std::io::Read,
    to: &mut std::os::unix::net::UnixStream,
    size: u64,
    cancel: Cancel<'_>,
    buf: &mut [u8],
    mut sent_bytes: impl FnMut(&[u8], u64),
) -> Result<bool, String> {
    let mut sent = 0u64;
    while sent < size {
        if cancel.is_cancelled() {
            return Ok(false);
        }
        let want = (size - sent).min(buf.len() as u64) as usize;
        let n = match file.read(&mut buf[..want]) {
            Ok(0) => break,
            Ok(n) => n,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e.to_string()),
        };
        if !write_pieces_cancel(to, &buf[..n], cancel, |written| {
            sent += written.len() as u64;
            sent_bytes(written, sent);
        })? {
            return Ok(false);
        }
    }
    if sent < size {
        return Err(olo_kit::tr!("it changed as it was read ({} of {})", format_size(sent), format_size(size)));
    }
    Ok(true)
}

pub(crate) fn write_bytes(to: &mut std::os::unix::net::UnixStream, bytes: &[u8], stop: &AtomicBool) -> Result<bool, String> {
    write_pieces_cancel(to, bytes, Cancel::user(stop), |_| {})
}

fn write_pieces_cancel(to: &mut std::os::unix::net::UnixStream, mut bytes: &[u8], cancel: Cancel<'_>, mut progress: impl FnMut(&[u8])) -> Result<bool, String> {
    let mut took = Instant::now();
    while !bytes.is_empty() {
        if cancel.is_cancelled() {
            return Ok(false);
        }
        match to.write(bytes) {
            Ok(0) => return Err(olo_kit::tr!("the connection ended").to_owned()),
            Ok(n) => {
                progress(&bytes[..n]);
                bytes = &bytes[n..];
                took = Instant::now();
            }
            Err(e) if matches!(e.kind(), std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut | std::io::ErrorKind::Interrupted) => {
                // A short burst may fill the socket before the progress
                // reporter's next update. Let it publish the bytes that
                // did go even while this write is stalled.
                progress(&[]);
                if took.elapsed() >= HOST_SILENT {
                    return Err(olo_kit::tr!("the host took nothing for {} seconds", HOST_SILENT.as_secs()));
                }
            }
            Err(e) => return Err(olo_kit::tr!("the connection ended ({})", e)),
        }
    }
    Ok(true)
}

pub(crate) fn read_frame<T: serde::de::DeserializeOwned>(from: &mut BufReader<std::os::unix::net::UnixStream>, stop: &AtomicBool, limit: usize) -> Result<Option<T>, String> {
    read_frame_typed(from, Cancel::user(stop), limit).map_err(AnswerError::into_message)
}

fn read_frame_typed<T: serde::de::DeserializeOwned>(from: &mut BufReader<std::os::unix::net::UnixStream>, cancel: Cancel<'_>, limit: usize) -> Result<Option<T>, AnswerError> {
    let Some(line) = read_line_cancel(from, cancel, limit).map_err(AnswerError::Other)? else { return Ok(None) };
    let line = String::from_utf8_lossy(&line);
    if line.trim().is_empty() {
        return Err(AnswerError::Ended(olo_kit::tr!("the host ended the upload").into()));
    }
    serde_json::from_str(&line).map(Some).map_err(|e| AnswerError::Other(olo_kit::tr!("the host’s answer wasn’t understood ({})", e)))
}

/// The host's next line on a file's stream, at most `limit` bytes of it; none where `stop`
/// was set as it waited. One read a turn, with `stop` and the host's silence looked at
/// before each, so a line that comes a little at a time is stopped between its pieces. A
/// read waits a quarter second at most (the stream's read timeout, [`STOP_HEARD`]);
/// [`HOST_SILENT`] of nothing is a failure. What follows the newline, or the limit, stays
/// in `from` for the next reader.
#[allow(dead_code)]
pub(crate) fn read_line<R: Read>(from: &mut BufReader<R>, stop: &AtomicBool, limit: usize) -> Result<Option<Vec<u8>>, String> {
    read_line_cancel(from, Cancel::user(stop), limit)
}

pub(crate) fn read_line_cancel<R: Read>(from: &mut BufReader<R>, cancel: Cancel<'_>, limit: usize) -> Result<Option<Vec<u8>>, String> {
    let mut line = Vec::new();
    let mut heard = Instant::now();
    while line.len() < limit {
        if cancel.is_cancelled() {
            return Ok(None);
        }
        if heard.elapsed() >= HOST_SILENT {
            return Err(olo_kit::tr!("the host said nothing for {} seconds", HOST_SILENT.as_secs()));
        }
        let came = match from.fill_buf() {
            Ok(came) => came,
            Err(e) if matches!(e.kind(), std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut | std::io::ErrorKind::Interrupted) => continue,
            Err(e) => return Err(e.to_string()),
        };
        // (The stream's end: the line is what came.)
        if came.is_empty() {
            break;
        }
        let room = came.len().min(limit - line.len());
        let (taken, ended) = match came[..room].iter().position(|byte| *byte == b'\n') {
            Some(at) => (at + 1, true),
            None => (room, false),
        };
        line.extend_from_slice(&came[..taken]);
        from.consume(taken);
        heard = Instant::now();
        if ended {
            break;
        }
    }
    Ok(Some(line))
}

/// The paths as typed: each read back by a shell as one word, a space after the last.
fn typed(paths: &[String]) -> String {
    paths.iter().map(|p| f::sh_quote(p) + " ").collect()
}

/// How many ended terminals are kept ([`ArmadaApp::ended_ptys`]).
pub(crate) const ENDED_KEPT: usize = 64;

impl ArmadaApp {
    /// The host connected to said that its terminal `pty_id` ended: by a push
    /// (`ServerPush::PtyExited`) or in the answer to an attach. Where it is the terminal
    /// attached here, or the job's shown live, its view is told ([`Self::mark_run`],
    /// [`Self::mark_job_run`]); another run's input is left alone. An older host's push names
    /// no terminal and is never passed here: it may be of a run before the one attached, or
    /// come before any attach.
    pub(crate) fn pty_ended(&mut self, pty_id: String, cx: &mut Cx<Self>) {
        let ended = (self.host_key(), pty_id);
        if !self.ended_ptys.contains(&ended) {
            if self.ended_ptys.len() == ENDED_KEPT {
                self.ended_ptys.pop_front();
            }
            self.ended_ptys.push_back(ended);
        }
        self.mark_run(cx);
        self.mark_job_run(cx);
        // (The Output heading's lock is drawn by this view.)
        cx.invalidate();
    }

    /// Whether the run `pty` has ended: the host said so by its id, or an agent listed with
    /// that run has news that it isn't running. The news says nothing of the run after it,
    /// which has another id.
    pub(crate) fn run_over(&self, pty: &str) -> bool {
        self.pty_over(pty) || self.agents.iter().any(|a| a.pty_id.as_deref() == Some(pty) && !a.state.is_live())
    }

    /// Whether the run whose screen the agent's pane shows has ended: by the host's word of
    /// its terminal or its agent's news, whichever came first. (Listed or told as stopped, an
    /// agent names no run: the one shown is the one that stopped.)
    pub(crate) fn shown_over(&self) -> bool {
        let Some(pty) = self.term_sync.screen_pty() else { return false };
        self.term_sync.over() || self.run_over(pty) || self.current_agent_ref().is_some_and(|a| a.pty_id.is_none() && !a.state.is_live())
    }

    /// Tells the terminal view whether the run shown has ended. When it has just ended, the
    /// view lets go of the text asked of the clipboard for it, the keys queued behind that
    /// text and what it drew of typing ahead of the echo. It has no cursor from then on,
    /// whatever its program still had to say comes after: a cursor there said that it could
    /// be typed in.
    pub(crate) fn mark_run(&mut self, cx: &mut Cx<Self>) {
        if self.term_sync.screen_pty().is_some_and(|pty| self.pty_over(pty)) {
            self.term_sync.end();
        }
        let over = self.shown_over();
        let cursor = !over && self.current_agent_ref().is_none_or(|a| a.state.is_live());
        self.terminal.update(cx, |t, cx| {
            t.set_nothing_reads(over, cx);
            t.set_cursor_shown(cursor, cx);
        });
    }

    /// Whether the host connected to said that its terminal `pty` ended. Nothing says
    /// otherwise afterwards: a run's pty id is never another run's.
    pub(crate) fn pty_over(&self, pty: &str) -> bool {
        let host = self.host_key();
        self.ended_ptys.iter().any(|(h, p)| p == pty && *h == host)
    }

    /// Whether `agent`'s terminal takes what is pasted: running by its news, and not one
    /// that the host connected to said has ended since.
    fn running(&self, agent: &AgentView) -> bool {
        let Some(pty) = agent.pty_id.as_deref() else { return false };
        agent.has_pty && agent.state.is_live() && !self.pty_over(pty)
    }

    fn paste_agent(&self, target: &Target) -> Option<&AgentView> {
        if self.host_key() != target.host || self.agent_in_front()? != target.handle {
            return None;
        }
        self.current_agent_ref().filter(|a| a.tree_id == target.tree_id)
    }

    /// Agent `agent_id`'s id as the connected host is asked by it to put files in that agent's
    /// folder and to remove them: none where it is an older one, which reads the name alone.
    pub(crate) fn id_for_files(&self, agent_id: &str) -> Option<String> {
        self.replies_kept().then(|| agent_id.to_owned())
    }

    pub(crate) fn file_reply(&self, ticket: Ticket, cx: &mut Cx<Self>) -> Option<impl FnOnce(Clipboard) + Send + use<>> {
        if !self.terminal.update(cx, |t, cx| t.awaits_paste(ticket, cx)) {
            return None;
        }
        let Some(agent) = self.current_agent_ref() else {
            self.terminal.update(cx, |t, cx| t.interrupt_paste(cx));
            return None;
        };
        let target = Target {
            host: self.host_key(), tree_id: agent.tree_id.clone(), handle: agent.handle.clone(),
            agent_id: self.id_for_files(&agent.agent_id), pty_id: agent.pty_id.clone(), into: self.terminal_files(),
        };
        let offer = Box::new(Offer {
            ticket, target, from: self.conn.as_ref().map(Arc::downgrade),
            fork: agent.lineage.read_only_fork,
            running: self.running(agent),
        });
        let to = cx.messenger();
        Some(move |got| { to.send(Msg::Files(FilesMsg::Pasted(offer, got))); })
    }

    pub(crate) fn files_message(&mut self, msg: FilesMsg, cx: &mut Cx<Self>) {
        match msg {
            FilesMsg::Offered(ticket, paths) => {
                let Some(reply) = self.file_reply(ticket, cx) else { return };
                match paths {
                    Some(paths) => reply(Clipboard::Files(paths)),
                    None => read_clipboard(|types| wanted(types, true), reply, clipboard::paste_bounded_first),
                }
            }
            FilesMsg::Pasted(offer, got) => {
                let ticket = offer.ticket;
                if !self.terminal.update(cx, |t, cx| t.awaits_paste(ticket, cx)) {
                    return;
                }
                let connected = match &offer.from {
                    Some(from) => self.still_connected_by(from),
                    None => self.conn.is_none(),
                };
                if !connected || self.paste_agent(&offer.target).is_none_or(|a| a.pty_id != offer.target.pty_id) {
                    self.terminal.update(cx, |t, cx| t.interrupt_paste(cx));
                    return;
                }
                let sources = match got {
                    Clipboard::Text(text) => return self.terminal.update(cx, |t, cx| t.paste_answer(ticket, Some(text), cx)),
                    Clipboard::TextTooLarge => return self.terminal.update(cx, |t, cx| t.expire_paste(cx)),
                    Clipboard::Nothing => vec![],
                    Clipboard::Files(paths) => paths.into_iter().map(Source::Path).collect(),
                    Clipboard::Picture { mime, bytes } => vec![Source::Bytes { name: picture_name(&mime), bytes: bytes.into() }],
                };
                if sources.is_empty() {
                    self.terminal.update(cx, |t, cx| t.paste_answer(ticket, None, cx));
                } else {
                    self.terminal.update(cx, |t, _| t.uploading(ticket));
                    self.start_upload(*offer, sources, cx);
                }
            }
            FilesMsg::Progress(progress) => {
                if let Some(upload) = &mut self.upload {
                    upload.progress = progress;
                    cx.invalidate();
                }
            }
            FilesMsg::Stop => {
                if let Some(upload) = &mut self.upload {
                    upload.stop.store(true, Ordering::Relaxed);
                    // (Said at once: the worker may yet be taking away what arrived.)
                    upload.stopping = true;
                    cx.invalidate();
                }
            }
            FilesMsg::Done(ticket, target, uploaded) => {
                self.upload = None;
                self.uploaded(ticket, target, uploaded, cx);
                cx.invalidate();
            }
            FilesMsg::RemovePasted => {
                let (Some(agent), Some(conn)) = (self.current_agent(), self.conn.clone()) else { return };
                let (host, tree_id, handle) = (self.host_key(), agent.tree_id.clone(), agent.handle.clone());
                let agent_id = self.id_for_files(&agent.agent_id);
                cx.work(
                    move || {
                        let read = match conn.call(Request::PastedList { tree_id: tree_id.clone(), handle: handle.clone() }) {
                            Ok(ResponseData::Pasted { files, .. }) => Ok(PastedHere { host: host.clone(), tree_id, handle, agent_id, files }),
                            Ok(_) => Ok(PastedHere { host: host.clone(), tree_id, handle, agent_id, files: Vec::new() }),
                            Err(e) => Err(olo_kit::tr!("Couldn’t read the files pasted into {}: {}.", handle, olo_kit_base::words::of_said(e.trim_end_matches('.')))),
                        };
                        (host, read)
                    },
                    |(host, read)| Msg::Files(FilesMsg::PastedRead(host, read)),
                );
            }
            // (Read on a host no longer the one connected: about another agent now, so nothing
            // is said or asked of it.)
            FilesMsg::PastedRead(host, _) if host != self.host_key() => {}
            FilesMsg::PastedRead(_, Err(why)) => {
                self.toast = Some((why, true));
                cx.invalidate();
            }
            FilesMsg::PastedRead(_, Ok(here)) if here.files.is_empty() => {
                self.toast = Some((olo_kit::tr!("Nothing is pasted into {}.", here.handle), false));
                cx.invalidate();
            }
            FilesMsg::PastedRead(_, Ok(here)) => {
                let bytes: u64 = here.files.iter().map(|p| p.size).sum();
                let message = format!(
                    "{}\n\n{}",
                    olo_kit::tr!("Remove the files pasted into {}?", here.handle),
                    olo_kit::tr!(
                        "{}, {} in all, in {}’s folder on the host. Once they’re gone, {} can’t read them; nothing else of the agent’s is touched.",
                        olo_kit::words::count(here.files.len() as u64, "1 file", "{n} files"),
                        format_size(bytes),
                        here.handle,
                        here.handle
                    )
                );
                let to = cx.messenger();
                // (Cancel last, the default, and Escape's.)
                olo_kit::widgets::open_alert(cx, "Olo Agent Armada", "warning", &message, &["Remove", "Cancel"], move |choice, _| {
                    if *choice == Some(0) {
                        to.send(Msg::Files(FilesMsg::RemovePastedConfirmed(here.clone())));
                    }
                });
            }
            // (Asked on one host, and another connected since: its files of those names are
            // another agent's, and nothing is taken from it.)
            FilesMsg::RemovePastedConfirmed(here) if here.host != self.host_key() => {
                self.toast = Some((olo_kit::tr!("Nothing was removed from {}’s folder: another host is connected now.", here.handle), true));
                cx.invalidate();
            }
            FilesMsg::RemovePastedConfirmed(here) => {
                let Some(conn) = self.conn.clone() else { return };
                cx.work(
                    move || {
                        let done = remove_named(&conn, &here);
                        (here, done)
                    },
                    |(here, done)| Msg::Files(FilesMsg::PastedRemoved(here, done)),
                );
            }
            FilesMsg::PastedRemoved(here, Ok(())) => {
                let said = olo_kit::words::fill(
                    &olo_kit::words::count(here.files.len() as u64, "1 file removed from {}’s folder.", "{n} files removed from {}’s folder."),
                    &[&here.handle],
                );
                self.toast = Some((said, false));
                cx.invalidate();
            }
            FilesMsg::PastedRemoved(here, Err(why)) => {
                self.toast = Some((olo_kit::tr!("Couldn’t remove the files pasted into {}: {}.", here.handle, olo_kit_base::words::of_said(why.trim_end_matches('.'))), true));
                cx.invalidate();
            }
        }
    }

    /// Where files pasted or dropped on the terminal go: the one place it is chosen. Today
    /// always put on the host with their paths typed in the terminal (a person's own
    /// terminal, an agent's); the terminal's lock (ARMADA-HOST-4 B) adds the other answer,
    /// an agent's locked terminal giving them to the message bar's attachments.
    pub(crate) fn terminal_files(&self) -> Dest {
        Dest::Terminal
    }

    fn start_upload(&mut self, offer: Offer, sources: Vec<Source>, cx: &mut Cx<Self>) {
        let Offer { ticket, target, from, fork, running: was_running } = offer;
        let say = |this: &mut Self, said: &str, cx: &mut Cx<Self>| {
            this.terminal.update(cx, |t, _| t.cancel_upload(ticket));
            this.toast = Some((said.to_owned(), true));
            cx.invalidate();
        };
        if fork {
            return say(self, &olo_kit::tr!("{} is a read-only fork: nothing is pasted into it.", target.handle), cx);
        }
        // (Its paths would be typed into a terminal nobody reads: the files wait for a run.)
        if !was_running || !self.paste_agent(&target).is_some_and(|a| self.running(a)) {
            return say(self, &olo_kit::tr!("{} isn’t running: start it to paste files into it.", target.handle), cx);
        }
        let Some(conn) = from.and_then(|c| c.upgrade()) else { return say(self, olo_kit::tr!("Not connected to olo-armadad."), cx) };
        if !self.status.as_ref().is_some_and(|s| s.files) {
            return say(self, &olo_kit::tr!("Choose {} to update Armada before pasting files on this host.", olo_kit::words::menu_path(&["Armada", "Set Up This Host Again…"])), cx);
        }
        if self.upload.is_some() {
            return say(self, olo_kit::tr!("Files are being uploaded: wait for them, or stop them, before pasting more."), cx);
        }
        if sources.len() > f::PASTE_MAX_FILES {
            return say(self, &olo_kit::tr!("{} files at once is more than Olo Agent Armada pastes ({} at most).", sources.len(), f::PASTE_MAX_FILES), cx);
        }
        let stop = Arc::new(AtomicBool::new(false));
        let first = match &sources[..] {
            [Source::Path(p), ..] => p.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default(),
            [Source::Bytes { name, .. }, ..] => name.clone(),
            [] => return,
        };
        self.upload = Some(Upload { target: target.clone(), stop: stop.clone(), progress: Progress { name: first, index: 1, count: sources.len(), done: 0, total: 0 } , stopping: false });
        self.toast = None;
        let to = cx.messenger();
        if let Err(error) = std::thread::Builder::new().name("armada-upload".into()).spawn(move || {
            let told = to.clone();
            let uploaded = upload(&conn, &target, sources, &stop, &move |p| {
                told.send(Msg::Files(FilesMsg::Progress(p)));
            });
            to.send(Msg::Files(FilesMsg::Done(ticket, target, uploaded)));
        }) {
            self.upload = None;
            return say(self, &olo_kit::tr!("Upload failed. {}", error), cx);
        }
        cx.invalidate();
    }

    /// What arrived typed where it was pasted, if that is still there to type into; what
    /// didn't, said once.
    fn uploaded(&mut self, ticket: Ticket, target: Target, uploaded: Uploaded, cx: &mut Cx<Self>) {
        let paths = if uploaded.stopped || uploaded.paths.is_empty() { None } else { self.give_paths(ticket, &target, &uploaded.paths, uploaded.failed.is_none(), cx) };
        if uploaded.stopped || uploaded.paths.is_empty() || paths.is_some() {
            self.terminal.update(cx, |t, _| t.cancel_upload(ticket));
        }
        if uploaded.stopped {
            let left = uploaded.left.len();
            let said = if left == 0 {
                olo_kit::tr!("Upload stopped: nothing of it is left on the host.").to_owned()
            } else if left == 1 {
                format!(
                    "{} {}",
                    olo_kit::tr!("Upload stopped."),
                    olo_kit::tr!("One file may still be in {}’s folder. If you choose {} for that agent, Armada asks whether to remove all files pasted there.", target.handle, remove_pasted_menu())
                )
            } else {
                // (Those that had arrived are taken away as it stops: these couldn't be.)
                olo_kit::tr!(
                    "Upload stopped. {} may still be in {}’s folder. If you choose {} for that agent, Armada asks whether to remove all files pasted there.",
                    olo_kit::words::count(left as u64, "1 file", "{n} files"),
                    target.handle,
                    remove_pasted_menu()
                )
            };
            self.say(said, false, cx);
            return;
        }
        if let Some(why) = uploaded.failed {
            // (The one(s) whose end the host never said, which couldn't be taken away either.)
            let left = uploaded.left.len();
            let said = match left {
                0 => why,
                1 => format!(
                    "{why} {}",
                    olo_kit::tr!("One file may still be in {}’s folder. If you choose {} for that agent, Armada asks whether to remove all files pasted there.", target.handle, remove_pasted_menu())
                ),
                n => format!(
                    "{why} {}",
                    olo_kit::tr!(
                        "{} may still be in {}’s folder. If you choose {} for that agent, Armada asks whether to remove all files pasted there.",
                        olo_kit::words::count(n as u64, "1 file", "{n} files"),
                        target.handle,
                        remove_pasted_menu()
                    )
                ),
            };
            match paths {
                Some(paths) => self.untyped_paths(&target, format!("{said} {paths}"), true, cx),
                None => self.say(said, true, cx),
            }
        } else if let Some(paths) = paths {
            self.untyped_paths(&target, paths, false, cx);
        }
    }

    /// Keep a long list where the person can read every path, even if
    /// they switched agents. Never interrupt work on another project.
    fn untyped_paths(&mut self, target: &Target, notice: String, failed: bool, cx: &mut Cx<Self>) {
        if !self.leaving_host()
            && !self.helm.active
            && self.active_tree.as_deref() == Some(target.tree_id.as_str())
            && self.host_key() == target.host
            && olo_kit::tip::would_clip(&notice)
            && olo_kit::widgets::open_alert(cx, "Olo Agent Armada", "warning", &notice, &["OK"], |_, _| {}).is_some()
        {
            return;
        }
        self.say_for(notice, failed, crate::FAILED_FOR, cx);
    }

    fn give_paths(&mut self, ticket: Ticket, target: &Target, paths: &[String], complete: bool, cx: &mut Cx<Self>) -> Option<String> {
        let quoted = typed(paths);
        let at = quoted.trim_end();
        let Some(agent) = self.paste_agent(target) else {
            return Some(olo_kit::tr!("Uploaded, nothing typed: another agent is shown now. In {}’s folder: {}", target.handle, at));
        };
        if !self.running(agent) || agent.pty_id != target.pty_id {
            return Some(olo_kit::tr!("Uploaded, nothing typed: that terminal ended. In {}’s folder: {}", target.handle, at));
        }
        let attached = self.conn.is_some() && self.agent_terminal_target().is_some_and(|(_, _, pty)| Some(pty) == target.pty_id.as_deref());
        let typed = !self.term_sync.denied()
            && match target.into {
                Dest::Terminal => self.terminal.update(cx, |t, cx| t.paste_paths(ticket, attached, &quoted, complete, cx)),
            };
        if !typed {
            return Some(olo_kit::tr!("Uploaded, nothing typed: the terminal isn’t taking text now. In {}’s folder: {}", target.handle, at));
        }
        None
    }

    /// How the upload under way for the agent shown stands, under its terminal: how far
    /// (a bar), the file going, and a way to stop it.
    pub(crate) fn upload_strip(&self, compact: bool, cx: &mut Cx<Self>) -> Option<Element> {
        let upload = self.upload.as_ref()?;
        let agent = self.current_agent()?;
        if self.host_key() != upload.target.host || agent.tree_id != upload.target.tree_id || agent.handle != upload.target.handle {
            return None;
        }
        let p = &upload.progress;
        let label = if upload.stopping { olo_kit::tr!("Stopping…").to_owned() } else { p.upload_label() };
        let trailing = if p.total > 0 && !upload.stopping { olo_kit_base::files::format_progress(p.done, p.total) } else { String::new() };
        let fraction = if p.total > 0 { p.done as f32 / p.total as f32 } else { 0.0 };
        let bar_h = if compact { 6.0 } else { 8.0 };
        let bar = olo_kit::widgets::StatusBar::new(fraction).label(label).trailing(trailing).color(olo_kit::style::neutral_bar(&olo_kit::theme::palette())).bar_height(bar_h);
        // ("Stop Upload": the agent's own Stop is just above it.)
        let stop = olo_kit::widgets::Button::new("Stop Upload")
            .small()
            .tip("Stop the upload: what came of it is taken away on the host.")
            .enabled(!upload.stopping)
            .on_click(cx.msg(Msg::Files(FilesMsg::Stop)));
        // (Stop beside the bar, centred on it, as a BeOS status window's: on the line of the
        // figures above it, it stood a few pixels off them, neither level nor apart.)
        let under_bar = (olo_kit::widgets::SMALL_BUTTON_HEIGHT - bar_h) / 2.0;
        // (A tight window's page ends 4 pt from its bottom edge: a button there wants the window's inset.)
        let tight = f32::from(cx.viewport_size().height) < crate::TIGHT_WINDOW_H;
        Some(
            div()
                .flex()
                .flex_row()
                .items_end()
                .gap(px(m::SPACING))
                .w_full()
                .flex_shrink_0()
                .pb(px(if tight { m::WINDOW_INSET - 4.0 } else { 0.0 }))
                .child(div().flex_1().min_w_0().pb(px(under_bar)).child(bar))
                .child(div().flex_shrink_0().child(stop))
                .into_element(),
        )
    }
}

#[cfg(test)]
#[path = "../../../tools/dev/test_socket.rs"]
mod socket;

#[cfg(test)]
mod tests {
    use super::socket::{accept, readable};
    use super::*;
    use std::collections::VecDeque;
    use std::os::unix::net::{UnixListener, UnixStream};

    type ClipboardOffer = Vec<(String, clipboard::Transfer)>;

    /// Stop is heard between the pieces of a line a host sends a little at a time, with no
    /// further read made; and a line is ended at its newline or at the limit, what follows
    /// left for the next reader. (Fault: pieces that kept coming were read to the limit,
    /// 16 KiB of a file's header, before Stop was looked at again.)
    #[test]
    fn stop_is_heard_between_the_pieces_of_a_line() {
        use std::cell::Cell;
        struct Pieces<'a> {
            stop: &'a AtomicBool,
            reads: usize,
            after_stop: &'a Cell<usize>,
        }
        impl Read for Pieces<'_> {
            fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
                if self.stop.load(Ordering::Relaxed) {
                    self.after_stop.set(self.after_stop.get() + 1);
                }
                self.reads += 1;
                if self.reads == 3 {
                    self.stop.store(true, Ordering::Relaxed);
                }
                buf[..4].copy_from_slice(b"abcd");
                Ok(4)
            }
        }
        let (stop, after_stop) = (AtomicBool::new(false), Cell::new(0));
        let stopped = read_line(&mut BufReader::new(Pieces { stop: &stop, reads: 0, after_stop: &after_stop }), &stop, 64);
        assert_eq!((stopped, after_stop.get()), (Ok(None), 0), "a line read on after Stop, and the reads made after it");

        let rest = |sent: &'static [u8], limit| {
            let mut from = BufReader::new(sent);
            let line = read_line(&mut from, &AtomicBool::new(false), limit);
            let mut left = Vec::new();
            from.read_to_end(&mut left).unwrap();
            (line, left)
        };
        assert_eq!(rest(b"head\npayload", 16), (Ok(Some(b"head\n".to_vec())), b"payload".to_vec()), "what follows a line's newline");
        assert_eq!(rest(b"abcdefghij", 4), (Ok(Some(b"abcd".to_vec())), b"efghij".to_vec()), "a line longer than the limit");
        assert_eq!(rest(b"abcd\nefgh", 5), (Ok(Some(b"abcd\n".to_vec())), b"efgh".to_vec()), "a line that ends at the limit");
    }

    struct TestClipboard {
        offers: VecDeque<ClipboardOffer>,
        reads: usize,
    }

    impl TestClipboard {
        fn new(offers: impl IntoIterator<Item = ClipboardOffer>) -> Self {
            Self { offers: offers.into_iter().collect(), reads: 0 }
        }

        fn paste(&mut self, choose: Choose) -> Clipboard {
            let (reply, pasted) = std::sync::mpsc::channel();
            read_clipboard(
                choose,
                move |item| reply.send(item).unwrap(),
                |choose, decode, reply| {
                    self.reads += 1;
                    let mut offer = self.offers.pop_front().expect("unexpected read of a newer offer");
                    let types: Vec<_> = offer.iter().map(|(mime, _)| mime.clone()).collect();
                    reply(choose(&types).into_iter().find_map(|(mime, limit)| {
                        let n = offer.iter().position(|(offered, _)| offered == &mime).unwrap();
                        let (_, data) = offer.remove(n);
                        let data = data.and_then(|bytes| if bytes.len() <= limit { Ok(bytes) } else { Err(clipboard::ReadError::TooLarge) });
                        decode(mime, data)
                    }));
                },
            );
            pasted.recv_timeout(Duration::from_secs(5)).expect("the clipboard paste hung")
        }
    }

    fn offered(mime: &str, bytes: impl Into<Vec<u8>>) -> (String, clipboard::Transfer) {
        (mime.to_owned(), Ok(bytes.into()))
    }

    #[test]
    fn a_picture_paste_uses_the_original_offer_once() {
        let original = b"original PNG bytes";
        let mut clipboard = TestClipboard::new([vec![offered("image/png", original.as_slice())], vec![offered("image/png", b"replacement PNG bytes".as_slice())]]);
        let item = clipboard.paste(|types| wanted(types, true));
        let Clipboard::Picture { mime, bytes } = item else { panic!("expected a picture, got {item:?}") };
        assert_eq!((mime.as_str(), bytes.as_slice(), clipboard.reads), ("image/png", original.as_slice(), 1));

        // The owner can close the pipe without writing a picture. Neither
        // a terminal nor a pin should get an empty attachment.
        let mut cancelled = TestClipboard::new([vec![offered("image/png", Vec::new())], vec![offered("image/png", Vec::new())]]);
        assert!(matches!(cancelled.paste(|types| wanted(types, true)), Clipboard::Nothing));
        assert!(matches!(cancelled.paste(|types| wanted(types, false)), Clipboard::Nothing));
    }

    #[test]
    fn an_oversized_text_offer_does_not_upload_its_picture() {
        let offer = vec![("text/plain".into(), Err(clipboard::ReadError::TooLarge)), offered("image/png", b"PNG bytes".as_slice())];
        let got = TestClipboard::new([offer]).paste(|types| wanted(types, true));
        assert!(matches!(got, Clipboard::TextTooLarge), "oversized text was not refused: {got:?}");
    }

    #[test]
    fn an_oversized_file_list_does_not_upload_its_picture() {
        let offer = vec![("text/uri-list".into(), Err(clipboard::ReadError::TooLarge)), offered("image/png", b"PNG bytes".as_slice())];
        let got = TestClipboard::new([offer]).paste(|types| wanted(types, true));
        assert!(matches!(got, Clipboard::Nothing), "an oversized file list was not refused: {got:?}");
    }

    #[test]
    fn a_terminal_text_offer_allows_crlf_at_the_queue_limit() {
        let fitting = "\r\n".repeat(64 * 1024).into_bytes();
        let mut over = fitting.clone();
        over.push(b'x');
        let mut clipboard = TestClipboard::new([vec![offered("text/plain", fitting)], vec![offered("text/plain", over)]]);
        let got = clipboard.paste(|types| wanted(types, true));
        assert!(matches!(got, Clipboard::Text(text) if text == "\n".repeat(64 * 1024)));
        let got = clipboard.paste(|types| wanted(types, true));
        assert!(matches!(got, Clipboard::TextTooLarge), "offered text past the raw ceiling reached the terminal queue");
    }

    #[test]
    fn a_mixed_offer_pastes_local_files_then_text_for_the_terminal() {
        let dir = crate::test_dir::TestDir::new("clipboard-files");
        let here = dir.join("Notes #1.txt");
        std::fs::write(&here, b"notes").unwrap();
        let uri = olo_kit::files::file_uri(&here);
        let missing = olo_kit::files::file_uri(&dir.join("missing"));
        let files = format!("copy\n{missing}\n{uri}\n");
        let mixed = |files| {
            vec![
                offered("image/png", b"picture".as_slice()),
                offered("text/plain", b"lower-priority text".as_slice()),
                offered("text/plain;charset=utf-8", b"  first\r\nsecond\rthird ".as_slice()),
                ("x-special/gnome-copied-files".to_owned(), files),
            ]
        };
        let mut clipboard = TestClipboard::new([mixed(Ok(files.into_bytes())), mixed(Err(clipboard::ReadError::Unavailable))]);
        assert!(matches!(clipboard.paste(|types| wanted(types, true)), Clipboard::Files(paths) if paths == [here]));
        assert!(matches!(clipboard.paste(|types| wanted(types, true)), Clipboard::Text(text) if text == "  first\nsecond\rthird "));
    }

    #[test]
    fn empty_or_invalid_terminal_text_and_pin_text_give_way_to_a_picture() {
        let dir = crate::test_dir::TestDir::new("clipboard-missing");
        let missing = olo_kit::files::file_uri(&dir.join("missing"));
        let offer = |text: &[u8]| vec![offered("text/uri-list", missing.as_bytes()), offered("text/plain", text), offered("image/svg+xml", b"<svg/>".as_slice())];
        let mut pin = offer(b"image caption");
        pin.push(offered("image/png", b"PNG bytes".as_slice()));
        let mut clipboard = TestClipboard::new([offer(b""), offer(b"\xff"), pin]);
        for _ in 0..2 {
            assert!(matches!(clipboard.paste(|types| wanted(types, true)), Clipboard::Picture { mime, bytes } if mime == "image/svg+xml" && bytes == b"<svg/>"));
        }
        assert!(matches!(clipboard.paste(|types| wanted(types, false)), Clipboard::Picture { mime, bytes } if mime == "image/png" && bytes == b"PNG bytes"));
    }

    fn conn(sock: PathBuf) -> Arc<ArmadaConn> {
        let user = olo_armada_proto::UserIdentity { handle: "zoe".into(), email: String::new(), display_name: String::new(), auth_level: olo_armada_proto::AuthLevel::LocalPeer { uid: 0 } };
        Arc::new(ArmadaConn::LocalUnix { sock_path: sock, user, next_id: Arc::default(), wait: crate::transport::ANSWER_WAIT })
    }

    const HOST_WAIT: Duration = Duration::from_secs(5);

    fn request(listener: &UnixListener) -> (UnixStream, olo_armada_proto::RpcEnvelope) {
        let stream = accept(listener, "the pasted files request");
        let mut line = String::new();
        BufReader::new(&stream).read_line(&mut line).expect("reading the pasted files request");
        (stream, serde_json::from_str(&line).unwrap())
    }

    // Keep the host sockets open until upload returns. Closing a socket would wake
    // the client even if it missed Stop.
    fn during_upload<T>(sources: Vec<Source>, host: impl FnOnce(&UnixListener, &AtomicBool, std::sync::mpsc::Receiver<Uploaded>) -> T) -> T {
        let dir = crate::test_dir::TestDir::new("upload-test");
        let sock = dir.join("d.sock");
        let stop = AtomicBool::new(false);
        std::thread::scope(|scope| {
            let listener = UnixListener::bind(&sock).unwrap();
            let (sent, done) = std::sync::mpsc::channel();
            let stop = &stop;
            scope.spawn(move || {
                let _ = sent.send(upload(&conn(sock), &target(), sources, stop, &|_| {}));
            });
            host(&listener, stop, done)
        })
    }

    /// Stop must end a stalled upload within two seconds at each step of the file transfer.
    #[test]
    fn stop_is_heard_whenever_the_host_goes_quiet() {
        // A large file waits for the host's first answer before sending any bytes.
        const SIZE: usize = 512 * 1024;
        type Host = fn(&mut UnixStream);
        let quiet_after: [(&str, Host); 3] = [
            ("the header", |_| {}),
            ("the first answer", |stream| {
                say(stream, &FileAnswer { ok: true, ..Default::default() });
                readable(stream, HOST_WAIT, "the upload to start sending bytes");
            }),
            ("every byte", |stream| {
                say(stream, &FileAnswer { ok: true, ..Default::default() });
                stream.read_exact(&mut vec![0; SIZE]).expect("waiting for the whole file");
            }),
        ];
        for (when, host) in quiet_after {
            let sources = vec![Source::Bytes { name: "big.bin".into(), bytes: vec![0; SIZE].into() }];
            during_upload(sources, |listener, stop, done| {
                let mut stream = accept(listener, "the upload");
                header(&mut stream);
                host(&mut stream);
                stop.store(true, Ordering::Relaxed);
                let done = done.recv_timeout(Duration::from_secs(2)).unwrap_or_else(|e| panic!("quiet after {when}, waiting for Stop: {e}"));
                assert!(done.stopped && done.failed.is_none(), "quiet after {when}: {done:?}");
            });
        }
    }

    fn stop_on_second_file(confirm: bool, remove: impl FnOnce(&mut UnixStream, u64)) -> (Uploaded, Duration) {
        let sources = vec![Source::Bytes { name: "a.txt".into(), bytes: b"abc".to_vec().into() }, Source::Bytes { name: "b.bin".into(), bytes: vec![0; 4096].into() }];
        during_upload(sources, |listener, stop, done| {
            let mut first = accept(listener, "the first upload");
            header(&mut first);
            say(&mut first, &FileAnswer { ok: true, ..Default::default() });
            first.read_exact(&mut [0u8; 3]).unwrap();
            let path = Some("/state/agents/a1/files/a.txt".to_owned());
            if confirm {
                say(&mut first, &FileAnswer { ok: true, path: path.clone(), confirm: true, ..Default::default() });
                let mut taken = String::new();
                BufReader::new(&first).read_line(&mut taken).expect("waiting for the upload confirmation");
                assert_eq!(taken.trim(), f::TAKEN);
            }
            say(&mut first, &FileAnswer { ok: true, path, ..Default::default() });
            let mut second = accept(listener, "the second upload");
            header(&mut second);
            let pressed = Instant::now();
            stop.store(true, Ordering::Relaxed);

            let (mut asked, env) = request(listener);
            match env.request {
                Request::PastedRemove { tree_id, handle, agent_id, names, all } => {
                    assert_eq!((tree_id.as_str(), handle.as_str(), agent_id.as_deref(), names, all), ("t", "a", Some("id-a"), vec!["a.txt".to_owned()], false))
                }
                other => panic!("the host was asked {other:?}"),
            }
            remove(&mut asked, env.id);
            let within = TAKE_AWAY_WITHIN + Duration::from_secs(2);
            let done = done.recv_timeout(within.saturating_sub(pressed.elapsed())).expect("waiting for the stopped paste to finish cleanup");
            let after_press = pressed.elapsed();
            if !done.left.is_empty() {
                // Release the cleanup worker still waiting for the silent host.
                asked.shutdown(std::net::Shutdown::Write).unwrap();
                assert_eq!(asked.read(&mut [0]).expect("waiting for the cleanup connection to close"), 0);
            }
            assert!(done.stopped && done.failed.is_none() && done.paths.is_empty(), "{done:?}");
            (done, after_press)
        })
    }

    #[test]
    fn a_stopped_paste_takes_away_what_had_arrived() {
        let (done, _) = stop_on_second_file(false, |asked, id| {
            let reply = RpcReply::ok(id, ResponseData::Pasted { files: Vec::new(), retention_days: 30 });
            writeln!(asked, "{}", serde_json::to_string(&reply).unwrap()).unwrap();
        });
        assert!(done.left.is_empty(), "{done:?}");
    }

    /// The host confirms the first file, then never answers the request to remove it.
    #[test]
    fn a_stop_ends_in_time_while_the_host_keeps_what_arrived_and_goes_quiet() {
        let (done, after_press) = stop_on_second_file(true, |_, _| {});
        assert_eq!(done.left, ["a.txt"]);
        assert!((TAKE_AWAY_WITHIN..TAKE_AWAY_WITHIN + Duration::from_secs(2)).contains(&after_press), "the upload ended {after_press:?} after Stop");
    }

    /// Remove takes the files its alert named, read when it was asked for: one pasted since
    /// stays, and one that went meanwhile doesn't refuse the rest. (The host here keeps a
    /// folder as the daemon does: a name not there refuses the whole call.)
    #[test]
    fn remove_takes_what_the_alert_named_and_nothing_pasted_since() {
        let dir = crate::test_dir::TestDir::new("remove-named");
        let sock = dir.join("d.sock");
        let file = |name: &str| PastedFile { name: name.into(), size: 1, at_ms: 0 };
        // (Read for the alert: a.txt and c.txt. Since then c.txt went and b.txt came.)
        let alert = PastedHere { host: String::new(), tree_id: "t".into(), handle: "a".into(), agent_id: None, files: vec![file("a.txt"), file("c.txt")] };
        let earlier = alert.clone();
        let mut files = vec![file("a.txt"), file("b.txt")];
        std::thread::scope(|scope| {
            let listener = UnixListener::bind(&sock).unwrap();
            scope.spawn(move || assert_eq!(remove_named(&conn(sock), &alert), Ok(())));
            loop {
                let (mut stream, env) = request(&listener);
                let removing = matches!(env.request, Request::PastedRemove { .. });
                let reply = match env.request {
                    Request::PastedList { .. } => RpcReply::ok(env.id, ResponseData::Pasted { files: files.clone(), retention_days: 30 }),
                    Request::PastedRemove { all: true, .. } => {
                        files.clear();
                        RpcReply::ok(env.id, ResponseData::Pasted { files: Vec::new(), retention_days: 30 })
                    }
                    Request::PastedRemove { names, .. } if names.iter().all(|n| files.iter().any(|p| &p.name == n)) => {
                        files.retain(|p| !names.contains(&p.name));
                        RpcReply::ok(env.id, ResponseData::Pasted { files: files.clone(), retention_days: 30 })
                    }
                    Request::PastedRemove { .. } => RpcReply::err(env.id, "no_file", "not a file pasted into a"),
                    other => panic!("asked {other:?}"),
                };
                writeln!(stream, "{}", serde_json::to_string(&reply).unwrap()).unwrap();
                if removing && reply.ok {
                    break;
                }
            }
        });
        assert_eq!(files, [file("b.txt")]);
        // An older host can report success but list a file it could not
        // remove. The warning should name only survivors from the alert.
        let sock = dir.join("older.sock");
        let listener = UnixListener::bind(&sock).unwrap();
        let warning = std::thread::scope(|scope| {
            let removed = scope.spawn(move || remove_named(&conn(sock), &earlier));
            let (mut stream, env) = request(&listener);
            assert!(matches!(env.request, Request::PastedRemove { all: false, .. }));
            let reply = RpcReply::ok(env.id, ResponseData::Pasted { files: vec![file("b.txt"), file("a.txt")], retention_days: 30 });
            writeln!(stream, "{}", serde_json::to_string(&reply).unwrap()).unwrap();
            removed.join().unwrap().expect_err("the host left a.txt in the agent’s folder")
        });
        assert!(warning.contains("a.txt") && !warning.contains("b.txt") && !warning.contains("c.txt"), "{warning}");
    }

    fn target() -> Target {
        Target { host: "local".into(), tree_id: "t".into(), handle: "a".into(), agent_id: Some("id-a".into()), pty_id: None, into: Dest::Terminal }
    }

    /// Read only the header. A small upload can already have sent its payload.
    fn header(stream: &mut UnixStream) {
        let mut byte = [0u8; 1];
        for _ in 0..f::MAX_FILES_HEADER {
            stream.read_exact(&mut byte).expect("waiting for the upload header");
            if byte[0] == b'\n' {
                return;
            }
        }
        panic!("the upload header exceeded the size limit");
    }

    fn say(stream: &mut std::os::unix::net::UnixStream, answer: &olo_armada_proto::files::FileAnswer) {
        stream.write_all(format!("{}\n", serde_json::to_string(answer).unwrap()).as_bytes()).unwrap();
    }

    /// GO note #4: A server that refuses a pipelined small `Put` and immediately closes the
    /// stream BEFORE draining the pipelined payload provokes `EPIPE`/`ECONNRESET` on the
    /// client's write. `put_one` must still read `first` `FileAnswer` and surface the exact
    /// refusal text verbatim rather than masking it as a broken pipe.
    #[test]
    fn pipelined_put_refusal_before_draining_surfaces_exact_server_error() {
        let dir = crate::test_dir::TestDir::new("put-pipeline-refusal");
        let sock = dir.join("d.sock");
        let listener = std::os::unix::net::UnixListener::bind(&sock).unwrap();
        let (closed_tx, closed_rx) = std::sync::mpsc::channel::<()>();
        let srv = std::thread::spawn(move || {
            // Connection 1: barrier-synchronized deterministic EPIPE mid-write.
            let mut stream = accept(&listener, "the first pipelined upload");
            header(&mut stream);
            say(&mut stream, &olo_armada_proto::files::FileAnswer::refused("full", "agent folder quota reached"));
            let _ = stream.shutdown(std::net::Shutdown::Both);
            drop(stream);
            let _ = closed_tx.send(());

            // Connection 2: end-to-end `upload` with 48 KiB small file refused before draining.
            let mut stream2 = accept(&listener, "the second pipelined upload");
            header(&mut stream2);
            say(&mut stream2, &olo_armada_proto::files::FileAnswer::refused("disk_full", "not enough free disk space"));
            let _ = stream2.shutdown(std::net::Shutdown::Both);
            drop(stream2);
        });

        struct WaitThenWrite {
            first_done: bool,
            closed_rx: std::sync::mpsc::Receiver<()>,
            rem: usize,
        }
        impl Read for WaitThenWrite {
            fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
                if !self.first_done {
                    self.first_done = true;
                    buf[0] = b'a';
                    return Ok(1);
                }
                if self.rem == 0 {
                    return Ok(0);
                }
                self.closed_rx.recv_timeout(Duration::from_secs(5)).expect("mock server must close socket before client resumes writing");
                let n = self.rem.min(buf.len());
                buf[..n].fill(b'b');
                self.rem -= n;
                Ok(n)
            }
        }
        impl std::io::Seek for WaitThenWrite {
            fn seek(&mut self, _: std::io::SeekFrom) -> std::io::Result<u64> {
                Ok(0)
            }
        }

        let conn = conn(sock);
        let stop = AtomicBool::new(false);
        let mut copy_buf = vec![0u8; COPY_BUF_BYTES];
        let reader = Box::new(WaitThenWrite { first_done: false, closed_rx, rem: 32 * 1024 });
        match put_one(&conn, &target(), PutFile { name: "doc.txt".into(), size: 32 * 1024 + 1, bytes: reader }, Cancel::user(&stop), &mut copy_buf, false, |_| {}) {
            PutOutcome::Failed { why, .. } => {
                assert!(why.contains("agent folder quota reached"), "expected exact server refusal, got: {why}");
                assert!(!why.to_lowercase().contains("broken pipe"), "must not mask refusal as broken pipe: {why}");
            }
            other => panic!("expected Failed refusal, got {:?}", matches!(other, PutOutcome::Done(_))),
        }

        let done = upload(&conn, &target(), vec![Source::Bytes { name: "note.bin".into(), bytes: vec![0x42; 48 * 1024].into() }], &stop, &|_| {});
        assert!(!done.stopped && done.paths.is_empty());
        let why = done.failed.expect("expected refusal error");
        assert!(why.contains("not enough free disk space"), "expected exact server refusal, got: {why}");
        srv.join().unwrap();
    }

    /// Parallel QUIC uploads open multiple streams concurrently while preserving exact
    /// original `out.paths` order even when later files finish before earlier ones.
    #[test]
    fn quic_parallel_put_preserves_exact_order_and_local_stays_serial() {
        use std::sync::atomic::AtomicUsize;
        use tokio::io::{AsyncBufReadExt as _, AsyncReadExt as _};

        // Concurrency policy check.
        let dir = crate::test_dir::TestDir::new("put-quic-parallel");
        let local = conn(dir.join("unused.sock"));
        assert_eq!(local.file_upload_concurrency(), 1);

        let active = Arc::new(AtomicUsize::new(0));
        let max_active = Arc::new(AtomicUsize::new(0));
        let active_s = active.clone();
        let max_s = max_active.clone();
        let qconn = crate::transport::test_rpc::quic_files_conn(move |mut send, recv| {
            let active_s = active_s.clone();
            let max_s = max_s.clone();
            async move {
                let cur = active_s.fetch_add(1, Ordering::SeqCst) + 1;
                max_s.fetch_max(cur, Ordering::SeqCst);
                let mut reader = tokio::io::BufReader::new(recv);
                let mut auth = String::new();
                let mut hdr_line = String::new();
                if reader.read_line(&mut auth).await.unwrap_or(0) > 0 && reader.read_line(&mut hdr_line).await.unwrap_or(0) > 0 {
                    let hdr: olo_armada_proto::files::FileHeader = serde_json::from_str(hdr_line.trim()).unwrap();
                    if let FileAsk::Put { name, size, confirms, .. } = hdr.ask {
                        // Stagger delays so later files finish first while keeping streams overlapping.
                        let idx: u64 = name.trim_start_matches("f-").trim_end_matches(".bin").parse().unwrap_or(0);
                        tokio::time::sleep(Duration::from_millis((8 - idx.min(7)) * 12)).await;
                        let _ = send.write_all(b"{\"ok\":true}\n").await;
                        let mut buf = vec![0u8; size as usize];
                        if reader.read_exact(&mut buf).await.is_ok() {
                            let ans = FileAnswer { ok: true, path: Some(format!("/files/{name}")), confirm: confirms, size, ..Default::default() };
                            let _ = send.write_all(format!("{}\n", serde_json::to_string(&ans).unwrap()).as_bytes()).await;
                            if confirms {
                                let mut taken = String::new();
                                if reader.read_line(&mut taken).await.unwrap_or(0) > 0 {
                                    let _ = send.write_all(b"{\"ok\":true}\n").await;
                                }
                            }
                        }
                    }
                }
                let _ = send.finish();
                active_s.fetch_sub(1, Ordering::SeqCst);
            }
        });
        assert_eq!(qconn.file_upload_concurrency(), 6);

        let sources: Vec<Source> = (0..8).map(|i| Source::Bytes { name: format!("f-{i}.bin"), bytes: vec![i as u8; 1024].into() }).collect();
        let stop = AtomicBool::new(false);
        let done = upload(&qconn, &target(), sources, &stop, &|_| {});
        assert!(done.failed.is_none() && !done.stopped, "{done:?}");
        let expected: Vec<String> = (0..8).map(|i| format!("/files/f-{i}.bin")).collect();
        assert_eq!(done.paths, expected, "parallel QUIC put must preserve exact original path order");
        assert!(max_active.load(Ordering::SeqCst) > 1, "expected concurrent QUIC upload streams, saw max_active={}", max_active.load(Ordering::SeqCst));
    }

    #[test]
    fn pipelined_put_eof_without_answer_surfaces_write_error_in_german_locale() {
        if !crate::projects::test_host::alone_in("de", "transfers::tests::pipelined_put_eof_without_answer_surfaces_write_error_in_german_locale") {
            return;
        }
        olo_kit_base::words::start("");
        assert_eq!(olo_kit::words::current().code, "de");
        assert_eq!(olo_kit::words::tr("the host ended the upload"), "der Host hat das Hochladen beendet");
        // Verify `answer_typed` returns `AnswerError::Ended` on bare EOF in German (used by both
        // `transfers::put_one` and `home_upload::Work::send`).
        let (eof_a, eof_b) = std::os::unix::net::UnixStream::pair().unwrap();
        drop(eof_b);
        let stop0 = AtomicBool::new(false);
        let mut eof_r = BufReader::new(eof_a);
        match answer_typed(&mut eof_r, Cancel::user(&stop0)) {
            Err(AnswerError::Ended(msg)) => assert!(msg.contains("Hochladen beendet"), "expected German EOF message, got: {msg}"),
            other => panic!("expected AnswerError::Ended, got {:?}", other.err().map(AnswerError::into_message)),
        }
        let dir = crate::test_dir::TestDir::new("put-eof-de");
        let sock = dir.join("d.sock");
        let listener = std::os::unix::net::UnixListener::bind(&sock).unwrap();
        let (closed_tx, closed_rx) = std::sync::mpsc::channel::<()>();
        let srv = std::thread::spawn(move || {
            let mut stream = accept(&listener, "the pipelined upload");
            header(&mut stream);
            // Close immediately without writing a FileAnswer.
            drop(stream);
            let _ = closed_tx.send(());
        });

        struct WaitThenWrite {
            waited: bool,
            closed_rx: std::sync::mpsc::Receiver<()>,
            rem: usize,
        }
        impl std::io::Read for WaitThenWrite {
            fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
                if !self.waited {
                    self.waited = true;
                    self.closed_rx.recv_timeout(Duration::from_secs(5)).expect("mock server must close socket before client writes");
                }
                if self.rem == 0 {
                    return Ok(0);
                }
                let n = self.rem.min(buf.len());
                buf[..n].fill(b'y');
                self.rem -= n;
                Ok(n)
            }
        }
        impl std::io::Seek for WaitThenWrite {
            fn seek(&mut self, _: std::io::SeekFrom) -> std::io::Result<u64> {
                Ok(0)
            }
        }

        let conn = conn(sock);
        let stop = AtomicBool::new(false);
        let mut copy_buf = vec![0u8; COPY_BUF_BYTES];
        let reader = Box::new(WaitThenWrite { waited: false, closed_rx, rem: 32 * 1024 });
        match put_one(&conn, &target(), PutFile { name: "doc.txt".into(), size: 32 * 1024, bytes: reader }, Cancel::user(&stop), &mut copy_buf, false, |_| {}) {
            PutOutcome::Failed { why, .. } => {
                // Must surface the write error ("die Verbindung wurde beendet (...)"), not the
                // bare German EOF fallback ("der Host hat das Hochladen beendet").
                assert!(!why.contains("Hochladen beendet"), "English substring check failed in German locale: {why}");
                assert!(why.contains("Verbindung wurde beendet"), "expected localized write error, got: {why}");
            }
            _ => panic!("expected Failed outcome"),
        }
        srv.join().unwrap();
    }

    #[test]
    fn quic_parallel_put_failure_cancels_stalled_sibling_without_marking_stopped() {
        use tokio::io::AsyncBufReadExt as _;
        let (rel_tx, rel_rx) = tokio::sync::watch::channel(false);
        let (stalled_tx, stalled_rx) = tokio::sync::watch::channel(false);
        let (refused_tx, refused_rx) = std::sync::mpsc::channel();
        let qconn = crate::transport::test_rpc::quic_files_conn(move |mut send, recv| {
            let mut rel_rx = rel_rx.clone();
            let stalled_tx = stalled_tx.clone();
            let mut stalled_rx = stalled_rx.clone();
            let refused_tx = refused_tx.clone();
            async move {
                let mut reader = tokio::io::BufReader::new(recv);
                let mut auth = String::new();
                let mut hdr_line = String::new();
                if reader.read_line(&mut auth).await.unwrap_or(0) > 0 && reader.read_line(&mut hdr_line).await.unwrap_or(0) > 0 {
                    let hdr: olo_armada_proto::files::FileHeader = serde_json::from_str(hdr_line.trim()).unwrap();
                    if let FileAsk::Put { name, .. } = hdr.ask {
                        if name == "fail.bin" {
                            // Refuse only after `stalled.bin` is actively waiting on its first answer.
                            tokio::time::timeout(HOST_WAIT, stalled_rx.wait_for(|v| *v)).await.expect("the stalled upload never started").unwrap();
                            let ans = FileAnswer::refused("quota", "quota exceeded");
                            send.write_all(format!("{}\n", serde_json::to_string(&ans).unwrap()).as_bytes()).await.unwrap();
                            send.finish().unwrap();
                            let _ = refused_tx.send(());
                            return;
                        }
                        // Stalled sibling: signal active wait, then never send first FileAnswer until released.
                        assert_eq!(name, "stalled.bin");
                        stalled_tx.send(true).unwrap();
                        let _ = tokio::time::timeout(HOST_WAIT * 2, rel_rx.changed()).await;
                    }
                }
                let _ = send.finish();
            }
        });
        let sources = vec![
            Source::Bytes { name: "fail.bin".into(), bytes: vec![1u8; 1024].into() },
            Source::Bytes { name: "stalled.bin".into(), bytes: vec![2u8; 128 * 1024].into() },
        ];
        let (done_tx, done_rx) = std::sync::mpsc::channel();
        let worker = std::thread::spawn(move || {
            let res = upload(&qconn, &target(), sources, &AtomicBool::new(false), &|_| {});
            let _ = done_tx.send(res);
        });
        // Start the cancellation deadline after both requests reached the host.
        refused_rx.recv_timeout(HOST_WAIT).expect("the host never refused fail.bin");
        let res = done_rx.recv_timeout(Duration::from_secs(2));
        let _ = rel_tx.send(true);
        let done = res.expect("stalled sibling must cancel promptly when file 0 fails");
        worker.join().unwrap();
        assert!(!done.stopped, "error abort must not mark user stopped");
        assert!(done.failed.as_deref().is_some_and(|w| w.contains("quota exceeded")), "{done:?}");
    }

    #[test]
    fn quic_parallel_put_succeeds_under_tight_host_quota_and_refuses_true_overflow() {
        use std::sync::Mutex;
        use tokio::io::{AsyncBufReadExt as _, AsyncReadExt as _};

        // Replicate daemon `files.rs:280-322`: `there` includes in-progress/placed bytes on disk,
        // while `held` keeps the full reservation until `TAKEN` completes, so concurrent uploads
        // double-count against a tight quota unless the client falls back cleanly.
        struct QuotaState {
            limit: u64,
            there: u64,
            held: u64,
            in_flight: usize,
            refused_full: usize,
        }
        let quota = Arc::new(Mutex::new(QuotaState {
            limit: 1000 * 1024,
            // Prefill leaving room for exactly 4 x 64 KiB = 256 KiB, with zero double-count slack.
            there: 1000 * 1024 - 4 * 64 * 1024,
            held: 0,
            in_flight: 0,
            refused_full: 0,
        }));
        let quota_s = quota.clone();
        let (first_placed_tx, first_placed_rx) = tokio::sync::watch::channel(false);
        let qconn = crate::transport::test_rpc::quic_files_conn(move |mut send, recv| {
            let quota_s = quota_s.clone();
            let first_placed_tx = first_placed_tx.clone();
            let mut first_placed_rx = first_placed_rx.clone();
            async move {
                let mut reader = tokio::io::BufReader::new(recv);
                let mut auth = String::new();
                let mut hdr_line = String::new();
                if reader.read_line(&mut auth).await.unwrap_or(0) == 0 || reader.read_line(&mut hdr_line).await.unwrap_or(0) == 0 {
                    let _ = send.finish();
                    return;
                }
                let hdr: olo_armada_proto::files::FileHeader = serde_json::from_str(hdr_line.trim()).unwrap();
                let FileAsk::Put { name, size, confirms, .. } = hdr.ask else {
                    let _ = send.finish();
                    return;
                };
                // Force `q-1.bin` to check quota right while `q-0.bin` has placed its bytes on disk
                // (`there += size`) and STILL holds `held += size` waiting for `TAKEN` (the exact
                // double-count window in `crates/armada-core/src/files.rs:280-322`).
                if name == "q-1.bin" {
                    let _ = tokio::time::timeout(Duration::from_secs(2), first_placed_rx.wait_for(|v| *v)).await;
                }
                let admitted = {
                    let mut st = quota_s.lock().unwrap();
                    let used = st.there + st.held;
                    if used.saturating_add(size) > st.limit {
                        st.refused_full += 1;
                        false
                    } else {
                        st.held += size;
                        st.in_flight += 1;
                        true
                    }
                };
                if !admitted {
                    let ans = FileAnswer::refused("full", "folder quota reached");
                    let _ = send.write_all(format!("{}\n", serde_json::to_string(&ans).unwrap()).as_bytes()).await;
                    let _ = send.finish();
                    return;
                }
                let _ = send.write_all(b"{\"ok\":true}\n").await;
                let mut buf = vec![0u8; size as usize];
                let got = reader.read_exact(&mut buf).await.is_ok();
                if got {
                    // File bytes now exist on disk (`there`) while `held` stays reserved until `TAKEN` completes.
                    quota_s.lock().unwrap().there += size;
                    if name == "q-0.bin" {
                        let _ = first_placed_tx.send(true);
                        tokio::time::sleep(Duration::from_millis(60)).await;
                    }
                    let ans = FileAnswer { ok: true, path: Some(format!("/files/{name}")), confirm: confirms, size, ..Default::default() };
                    let _ = send.write_all(format!("{}\n", serde_json::to_string(&ans).unwrap()).as_bytes()).await;
                    if confirms {
                        let mut taken = String::new();
                        let _ = reader.read_line(&mut taken).await;
                        let _ = send.write_all(b"{\"ok\":true}\n").await;
                    }
                }
                let mut st = quota_s.lock().unwrap();
                st.held -= size;
                st.in_flight -= 1;
                let _ = send.finish();
            }
        });

        let sources: Vec<Source> = (0..4).map(|i| Source::Bytes { name: format!("q-{i}.bin"), bytes: vec![i as u8; 64 * 1024].into() }).collect();
        let stop = AtomicBool::new(false);
        let done = upload(&qconn, &target(), sources, &stop, &|_| {});
        assert!(done.failed.is_none() && !done.stopped, "tight-quota batch must succeed cleanly: {done:?}");
        let expected: Vec<String> = (0..4).map(|i| format!("/files/q-{i}.bin")).collect();
        assert_eq!(done.paths, expected, "fallback must preserve original file ordering");

        // Now quota is completely full: one more file must still return exact `"full"` refusal.
        let over = upload(&qconn, &target(), vec![Source::Bytes { name: "over.bin".into(), bytes: vec![9u8; 1024].into() }], &stop, &|_| {});
        assert!(over.failed.as_deref().is_some_and(|w| w.contains("folder quota reached")), "true overflow must fail: {over:?}");
    }

    #[test]
    fn quic_parallel_put_cancel_resets_stalled_send_backpressure_stream() {
        let (big_ready_tx, big_ready_rx) = tokio::sync::watch::channel(false);
        let (refuse_sent_tx, refuse_sent_rx) = std::sync::mpsc::channel::<()>();
        let refuse_sent_tx = Arc::new(std::sync::Mutex::new(Some(refuse_sent_tx)));
        let (big_ended_tx, big_ended_rx) = std::sync::mpsc::channel::<bool>();
        let big_ended_tx = Arc::new(std::sync::Mutex::new(Some(big_ended_tx)));
        let (rel_tx, rel_rx) = tokio::sync::watch::channel(false);
        let qconn = crate::transport::test_rpc::quic_files_conn(move |mut send, mut recv| {
            let big_ready_tx = big_ready_tx.clone();
            let mut big_ready_rx = big_ready_rx.clone();
            let refuse_sent_tx = refuse_sent_tx.clone();
            let big_ended_tx = big_ended_tx.clone();
            let mut rel_rx = rel_rx.clone();
            async move {
                // Read auth + header lines manually so we can stop reading the recv stream
                // completely once accepted and fill the QUIC send flow-control window.
                let mut hdr_bytes = Vec::new();
                let mut newlines = 0;
                let mut byte = [0u8; 1];
                while newlines < 2 {
                    match recv.read(&mut byte).await {
                        Ok(Some(1)) => {
                            hdr_bytes.push(byte[0]);
                            if byte[0] == b'\n' {
                                newlines += 1;
                            }
                        }
                        _ => return,
                    }
                }
                let hdr_text = String::from_utf8_lossy(&hdr_bytes);
                let hdr_line = hdr_text.lines().nth(1).unwrap_or("");
                let hdr: olo_armada_proto::files::FileHeader = serde_json::from_str(hdr_line.trim()).unwrap();
                let FileAsk::Put { name, .. } = hdr.ask else { return };
                if name == "fail.bin" {
                    // Wait until big.bin is accepted and backpressuring, then refuse fail.bin.
                    let _ = tokio::time::timeout(Duration::from_secs(15), big_ready_rx.wait_for(|v| *v)).await;
                    tokio::time::sleep(Duration::from_millis(80)).await;
                    let ans = FileAnswer::refused("quota", "quota exceeded");
                    let _ = send.write_all(format!("{}\n", serde_json::to_string(&ans).unwrap()).as_bytes()).await;
                    let _ = send.finish();
                    if let Some(tx) = refuse_sent_tx.lock().unwrap().take() {
                        let _ = tx.send(());
                    }
                    return;
                }
                // Accept big.bin, keep `send` open, and STOP reading `recv` so the QUIC send
                // window fills and stalls `copy_buf` on the client side. Wait for stream reset
                // without calling `read()` (checking `stopped()` / `received_reset()`).
                let _ = send.write_all(b"{\"ok\":true}\n").await;
                let _ = big_ready_tx.send(true);
                let reset = tokio::select! {
                    res = recv.received_reset() => matches!(res, Ok(Some(_)) | Err(_)),
                    _ = rel_rx.changed() => false,
                };
                if let Some(tx) = big_ended_tx.lock().unwrap().take() {
                    let _ = tx.send(reset);
                }
                let _ = send.finish();
            }
        });
        // 12 MiB exceeds the 8 MiB per-stream QUIC receive window, stalling `copy_buf`.
        let sources = vec![
            Source::Bytes { name: "fail.bin".into(), bytes: vec![1u8; 1024].into() },
            Source::Bytes { name: "big.bin".into(), bytes: vec![2u8; 12 * 1024 * 1024].into() },
        ];
        let stop = Arc::new(AtomicBool::new(false));
        let stop_t = stop.clone();
        // Keep `qconn` alive on the test thread so dropping it after `upload` returns
        // cannot tear down the loopback QUIC server runtime before `big_ended_tx` fires.
        let qconn_t = qconn.clone();
        let worker = std::thread::spawn(move || upload(&qconn_t, &target(), sources, &stop_t, &|_| {}));
        refuse_sent_rx.recv_timeout(Duration::from_secs(15)).expect("refusal must be sent once big.bin is active");
        let got_reset = big_ended_rx.recv_timeout(Duration::from_secs(5));
        let _ = rel_tx.send(true);
        let done = worker.join().unwrap();
        drop(qconn);
        assert!(done.failed.as_deref().is_some_and(|w| w.contains("quota exceeded")), "{done:?}");
        assert_eq!(got_reset, Ok(true), "peer must observe QUIC stream reset promptly under send backpressure");
    }

    #[test]
    fn quic_pipelined_put_stop_sending_still_reads_delayed_full_answer_for_quota_retry() {
        use std::sync::atomic::AtomicUsize;

        let retry_attempts = Arc::new(AtomicUsize::new(0));
        let retry_attempts_s = retry_attempts.clone();
        // Gate `full` strictly on the client's `DrainReplyOnPeerReset` pump observing the
        // stopped send (independent of progress) AND on progress observing >= 64 KiB (with
        // Duration::ZERO progress interval), bounding every server wait to 5 s.
        let (retry_payload_tx, retry_payload_rx) = tokio::sync::watch::channel(false);
        let (peer_reset_tx, peer_reset_rx) = tokio::sync::watch::channel(0usize);
        let peer_reset_rx_check = peer_reset_rx.clone();
        let (credited_tx, credited_rx) = tokio::sync::watch::channel(false);
        let (full_sent_tx, full_sent_rx) = tokio::sync::watch::channel(false);
        let full_sent_flag = Arc::new(AtomicBool::new(false));
        let full_sent_flag_s = full_sent_flag.clone();
        let stop_ok = Arc::new(AtomicBool::new(false));
        let stop_ok_s = stop_ok.clone();
        let qconn = crate::transport::test_rpc::quic_files_conn_with_window(Some(8 * 1024), move |mut send, mut recv| {
            let retry_attempts_s = retry_attempts_s.clone();
            let retry_payload_tx = retry_payload_tx.clone();
            let mut retry_payload_rx = retry_payload_rx.clone();
            let mut peer_reset_rx = peer_reset_rx.clone();
            let mut credited_rx = credited_rx.clone();
            let full_sent_tx = full_sent_tx.clone();
            let mut full_sent_rx = full_sent_rx.clone();
            let full_sent_flag_s = full_sent_flag_s.clone();
            let stop_ok_s = stop_ok_s.clone();
            async move {
                const SERVER_WAIT: Duration = Duration::from_secs(5);
                let mut hdr_bytes = Vec::new();
                let mut newlines = 0;
                let mut byte = [0u8; 1];
                while newlines < 2 {
                    match recv.read(&mut byte).await {
                        Ok(Some(1)) => {
                            hdr_bytes.push(byte[0]);
                            if byte[0] == b'\n' {
                                newlines += 1;
                            }
                        }
                        _ => return,
                    }
                }
                let hdr_text = String::from_utf8_lossy(&hdr_bytes);
                let hdr_line = hdr_text.lines().nth(1).unwrap_or("");
                let hdr: olo_armada_proto::files::FileHeader = serde_json::from_str(hdr_line.trim()).unwrap();
                let FileAsk::Put { name, size, .. } = hdr.ask else { return };
                if name == "retry.bin" && retry_attempts_s.fetch_add(1, Ordering::SeqCst) == 0 {
                    // Read 1 payload byte, then send STOP_SENDING while 65,535 bytes stay
                    // backpressured in the 8 KiB window; check the stop result and synchronize
                    // the delayed `full` answer on the client pump observing the stopped send.
                    if !matches!(recv.read(&mut byte).await, Ok(Some(1))) {
                        return;
                    }
                    let stopped = recv.stop(0u32.into()).is_ok();
                    stop_ok_s.store(stopped, Ordering::SeqCst);
                    if !stopped {
                        return;
                    }
                    let _ = retry_payload_tx.send(true);
                    if !matches!(tokio::time::timeout(SERVER_WAIT, peer_reset_rx.wait_for(|&n| n >= 1)).await, Ok(Ok(_))) {
                        return;
                    }
                    if !matches!(tokio::time::timeout(SERVER_WAIT, credited_rx.wait_for(|v| *v)).await, Ok(Ok(_))) {
                        return;
                    }
                    full_sent_flag_s.store(true, Ordering::SeqCst);
                    let ans = FileAnswer::refused("full", "folder quota reached");
                    let _ = send.write_all(format!("{}\n", serde_json::to_string(&ans).unwrap()).as_bytes()).await;
                    let _ = send.finish();
                    let _ = full_sent_tx.send(true);
                    return;
                }
                let _ = send.write_all(b"{\"ok\":true}\n").await;
                let mut left = size as usize;
                let mut buf = [0u8; 8192];
                while left > 0 {
                    let take = left.min(buf.len());
                    match recv.read(&mut buf[..take]).await {
                        Ok(Some(n)) if n > 0 => left -= n,
                        _ => return,
                    }
                }
                if name == "hold-0.bin" {
                    // Hold until `credited_rx` opens (then wait for `full_sent_rx`), or release
                    // `hold-0.bin` after a short fallback if `retry.bin` hit `try_lock` contention
                    // so `probe.bin` publishes via its blocking `last_told.lock()`.
                    if !matches!(tokio::time::timeout(SERVER_WAIT, retry_payload_rx.wait_for(|v| *v)).await, Ok(Ok(_))) {
                        return;
                    }
                    let wait_full = tokio::select! {
                        res = credited_rx.wait_for(|v| *v) => {
                            if res.is_err() {
                                return;
                            }
                            true
                        }
                        () = tokio::time::sleep(Duration::from_millis(50)) => false,
                    };
                    if wait_full && !matches!(tokio::time::timeout(SERVER_WAIT, full_sent_rx.wait_for(|v| *v)).await, Ok(Ok(_))) {
                        return;
                    }
                } else if (name.starts_with("hold-") || name == "probe.bin") && !matches!(tokio::time::timeout(SERVER_WAIT, full_sent_rx.wait_for(|v| *v)).await, Ok(Ok(_))) {
                    return;
                }
                let stored = FileAnswer { ok: true, path: Some(format!("/files/{name}")), confirm: true, size, ..Default::default() };
                let _ = send.write_all(format!("{}\n", serde_json::to_string(&stored).unwrap()).as_bytes()).await;
                let mut taken = Vec::new();
                while !taken.ends_with(b"\n") {
                    match recv.read(&mut byte).await {
                        Ok(Some(1)) => taken.push(byte[0]),
                        _ => return,
                    }
                }
                let _ = send.write_all(b"{\"ok\":true}\n").await;
                let _ = send.finish();
            }
        });
        let _reset_guard = crate::transport::test_rpc::register_drain_reply_peer_reset(&qconn, peer_reset_tx);
        let sources = vec![
            Source::Bytes { name: "retry.bin".into(), bytes: vec![2u8; 64 * 1024].into() },
            Source::Bytes { name: "hold-0.bin".into(), bytes: vec![1u8; 1024].into() },
            Source::Bytes { name: "hold-1.bin".into(), bytes: vec![1u8; 1024].into() },
            Source::Bytes { name: "hold-2.bin".into(), bytes: vec![1u8; 1024].into() },
            Source::Bytes { name: "hold-3.bin".into(), bytes: vec![1u8; 1024].into() },
            Source::Bytes { name: "hold-4.bin".into(), bytes: vec![1u8; 1024].into() },
            Source::Bytes { name: "probe.bin".into(), bytes: vec![3u8; 1024].into() },
        ];
        let total_bytes = (64 + 6) * 1024u64;
        let stop = AtomicBool::new(false);
        let pre_full_high_water = AtomicBool::new(false);
        let saw_serial_retry_progress = AtomicBool::new(false);
        let seen = std::sync::Mutex::new(Vec::<(String, u64)>::new());
        let done = upload_with_progress_interval(&qconn, &target(), sources, &stop, Duration::ZERO, &|p| {
            let full_sent = full_sent_flag.load(Ordering::SeqCst);
            if p.done >= 64 * 1024 {
                if !full_sent {
                    pre_full_high_water.store(true, Ordering::SeqCst);
                }
                let _ = credited_tx.send(true);
            }
            if full_sent && p.name == "retry.bin" && p.done >= 64 * 1024 {
                saw_serial_retry_progress.store(true, Ordering::SeqCst);
            }
            seen.lock().unwrap().push((p.name, p.done));
        });
        let progress = seen.into_inner().unwrap();
        let progress_done: Vec<u64> = progress.iter().map(|(_, d)| *d).collect();
        assert!(stop_ok.load(Ordering::SeqCst), "server recv.stop(0) must succeed on retry.bin");
        assert!(*peer_reset_rx_check.borrow() >= 1, "client DrainReplyOnPeerReset pump must observe stopped send before delayed full answer");
        assert!(done.failed.is_none() && !done.stopped, "delayed `full` after STOP_SENDING must trigger serial retry: {done:?}");
        assert_eq!(
            done.paths,
            vec!["/files/retry.bin", "/files/hold-0.bin", "/files/hold-1.bin", "/files/hold-2.bin", "/files/hold-3.bin", "/files/hold-4.bin", "/files/probe.bin"]
                .into_iter()
                .map(str::to_owned)
                .collect::<Vec<_>>()
        );
        assert_eq!(retry_attempts.load(Ordering::SeqCst), 2, "retry.bin must be retried once serially");
        assert!(pre_full_high_water.load(Ordering::SeqCst), "expected progress >= 64 KiB before server sent `full`, got {progress:?}");
        assert!(saw_serial_retry_progress.load(Ordering::SeqCst), "expected serial-retry progress update for retry.bin at >= 64 KiB, got {progress:?}");
        assert!(progress_done.windows(2).all(|w| w[1] >= w[0]), "quota retry must never move reported upload progress backwards: {progress:?}");
        assert!(progress_done.iter().all(|&d| d <= total_bytes), "reported progress must never exceed total bytes: {progress:?}");
    }
}
