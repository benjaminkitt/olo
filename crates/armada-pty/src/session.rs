//! Managed PTY sessions combining Linux PTYs, in-process `GhosttyTerminal`
//! (`olo-rex-vt`), strictly ordered input writing, live output subscribers,
//! `/proc` resource telemetry, and hot-upgrade handoff.

use std::collections::HashMap;
use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Weak, mpsc};
use std::time::{Duration, Instant};

use olo_armada_proto::{PTY_COPY_KEPT, PTY_COPY_MOST, PtyKey, ResourceStats, new_id};
use olo_rex_vt::{Copied, GhosttyTerminal, KeyEncoder, KeyMods, KeyPress};
use olo_sync::{Condvar, Mutex};

#[path = "preview.rs"]
pub mod preview;

use crate::job::{JobHandoff, JobTerm};
use crate::proc_stats::{ProcSnapshot, ProcTable};
use crate::pty::{Checked, HandoffEntry, LaunchFailure, PtyError, PtySpawnConfig, SpawnedPty, open_folder};

/// Output/lifecycle events pushed by a [`PtySession`] to subscribed listeners.
#[derive(Clone, Debug)]
pub enum PtyEvent {
    /// What its program wrote, as read, and the number of this change of its screen
    /// (`seq`: [`PtySession::snapshot`]).
    Output { pty_id: String, tree_id: String, handle: String, seq: u64, bytes: Vec<u8> },
    /// Its screen made `cols` × `rows` (change number `seq`), before its program was told.
    Resized { pty_id: String, tree_id: String, handle: String, seq: u64, cols: u16, rows: u16 },
    /// It keeps `lines` lines of history from here (change number `seq`): fewer than it
    /// held, and its oldest went there ([`PtyManager::set_scrollback`]).
    Scrollback { pty_id: String, tree_id: String, handle: String, seq: u64, lines: u32 },
    Exited { pty_id: String, tree_id: String, handle: String, code: i32 },
    /// Its program copied something (OSC 52): kept in the terminal's one slot, the newest
    /// only, for a person's app to take by `id` ([`PtySession::copied`]); its size; whether
    /// it was too long to keep ([`PTY_COPY_MOST`]: the slot as it was); who last typed here
    /// (the writer id of a person's app run). Never its text: that is the slot's alone.
    /// `slot`, for whoever passes it on to let it go after [`PTY_COPY_KEPT`].
    Copied { pty_id: String, tree_id: String, handle: String, id: u64, bytes: u64, too_long: bool, typist: Option<String>, slot: CopySlot },
}

/// `key` by `encoder`, as it was set: none where it makes nothing of it.
fn encode(encoder: &mut KeyEncoder, key: &PtyKey) -> Option<Vec<u8>> {
    let mods = KeyMods(if key.shift { KeyMods::SHIFT } else { 0 } | if key.ctrl { KeyMods::CTRL } else { 0 } | if key.alt { KeyMods::ALT } else { 0 });
    encoder.encode(KeyPress { name: &key.key, mods, text: &key.text, repeat: key.repeat }).ok().flatten().filter(|said| !said.is_empty())
}

/// What Enter, Tab, Backspace and Escape with modifiers send in Olo's terminals where the
/// program pushed no kitty flags (the kit's `term_keys`, xterm's defaults): as without
/// Ctrl or Shift (Shift+Tab xterm's back-tab), Alt an Escape before. libghostty's encoder
/// puts these as xterm's modifyOtherKeys sequences (`CSI 27;5;13~`), which a program that
/// asked for nothing may not read (a shell prints them): `oa key ctrl-enter` sends what a
/// person's Ctrl+Enter does. None for any other key.
fn xterm_key(key: &PtyKey) -> Option<Vec<u8>> {
    let byte = match key.key.as_str() {
        "enter" => b'\r',
        "tab" if key.shift => return Some(b"\x1b[Z".to_vec()),
        "tab" => b'\t',
        "backspace" if key.ctrl => 0x08,
        "backspace" => 0x7f,
        "escape" => 0x1b,
        _ => return None,
    };
    Some(if key.alt { vec![0x1b, byte] } else { vec![byte] })
}

/// What a program copied in a terminal, kept for a person's app to take.
struct Kept {
    id: u64,
    text: Vec<u8>,
    at: Instant,
}

/// A terminal's slot for what its program last copied, as its [`PtyEvent::Copied`] holds
/// it: gone with the terminal.
#[derive(Clone)]
pub struct CopySlot(Weak<Mutex<Option<Kept>>>);

impl CopySlot {
    /// Copy `id` let go, where it is still the one kept (it was kept [`PTY_COPY_KEPT`]).
    pub fn expire(&self, id: u64) {
        if let Some(slot) = self.0.upgrade() {
            let mut kept = slot.lock().unwrap_or_else(|e| e.into_inner());
            if kept.as_ref().is_some_and(|c| c.id == id) {
                *kept = None;
            }
        }
    }
}

impl std::fmt::Debug for CopySlot {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("CopySlot")
    }
}

/// A look at a session's screen just before the Return of what the daemon typed
/// ([`PtySession::write_message_and_submit_looking`]): its text and its text without what is
/// drawn faint, as [`PtySession::screen_since_typed`] reads them, and whether it was drawn
/// since the words were written.
pub type ScreenLook<'a> = &'a dyn Fn(&str, &str, bool);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct InputScreenStamp {
    seq: u64,
    pub human_input: u64,
}

pub struct InputScreen {
    pub text: String,
    pub cols: u16,
    pub cursor: Option<(u16, u16)>,
    pub stamp: InputScreenStamp,
}

/// Where a screen-checked prompt stopped.
pub enum PromptWrite {
    Submitted,
    Blocked,
    Drafted,
}

/// An approval card and the single write it can still authorize.
#[derive(Debug)]
pub struct AnswerClaim {
    pub id: String,
    taken: AtomicBool,
}

impl AnswerClaim {
    pub fn new(id: String) -> Arc<Self> {
        Arc::new(Self { id, taken: AtomicBool::new(false) })
    }

    /// The writer takes the answer or an explicit choice cancels it.
    pub fn take(&self) -> bool {
        !self.taken.swap(true, Ordering::AcqRel)
    }
}

enum InputCheck {
    Stamp(InputScreenStamp),
    Answer(InputScreenStamp, Arc<AnswerClaim>),
    Screen(ScreenAllowsInput, u64),
}

pub type ScreenAllowsInput = fn(&str, &str) -> bool;

/// What the thread that writes a terminal's input is sent.
enum Input {
    Bytes(Vec<u8>),
    Checked {
        bytes: Vec<u8>,
        check: InputCheck,
        before: Instant,
        written: mpsc::Sender<bool>,
        #[cfg(feature = "test-snapshot")]
        on_dequeue: Option<Box<dyn FnOnce() + Send>>,
    },
    /// Told once everything sent before it has been written.
    Written(mpsc::Sender<()>, Arc<AfterWrites>),
    /// What the daemon typed ([`PtySession::write_message_and_submit`]) so far has all
    /// been written: the screen's count now is its mark ([`PtySession::screen_since_typed`]).
    /// Sent once its words are queued, and again just before its Return.
    TypedWritten,
}

/// A terminal's screen and history as a `GHOSTSNP` snapshot ([`PtySession::snapshot`]):
/// its size, and the number of the last change of the screen it holds (`seq`): every change
/// after it is told with a higher one ([`PtyEvent::Output`], [`PtyEvent::Resized`],
/// [`PtyEvent::Scrollback`]).
#[derive(Clone, Debug)]
pub struct Snapshot {
    pub bytes: Vec<u8>,
    pub cols: u16,
    pub rows: u16,
    pub seq: u64,
}

impl Snapshot {
    /// The renderable prefix must belong to one complete capture.
    pub fn ready_end(&self) -> Option<usize> {
        let mut framing = olo_rex_vt::SnapshotFramer::default();
        if framing.advance(&self.bytes).ok()?? != self.bytes.len() {
            return None;
        }
        framing.ready_end()
    }
}

/// How long [`PtySession::snapshot`] waits for a program in the middle of writing a sequence
/// to finish it (half a colour, half a character: libghostty encodes no screen then).
pub const SNAPSHOT_WAIT: Duration = Duration::from_secs(1);

#[cfg(feature = "test-snapshot")]
thread_local! {
    pub static ON_ANSWER_DEQUEUE: std::cell::Cell<Option<Box<dyn FnOnce() + Send>>> = const { std::cell::Cell::new(None) };
    /// The engine test releases the rest of a split write once its attach is waiting.
    /// Only that thread's next wait uses the test's hang guard.
    pub static ON_SNAPSHOT_WAIT: std::cell::Cell<Option<Box<dyn FnOnce() -> Duration>>> = const { std::cell::Cell::new(None) };
}

/// A hand-over's bounds, for all the daemon's terminals at once, however many: what was
/// typed written, then a screen in the middle of a sequence read on to its end
/// ([`PtyManager::prepare_all_handoffs`]).
const HANDOFF_WRITTEN: Duration = Duration::from_millis(500);
const HANDOFF_READ_ON: Duration = Duration::from_millis(500);

/// Cancel (CAN): ends any sequence a screen is in the middle of, drawing nothing; half a
/// character before it is drawn as one replacement character.
const CANCEL: &[u8] = b"\x18";

/// Where a terminal's reader stands with a hand-over to the daemon's next build.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Hand {
    Reading,
    /// The terminal left the table during the update. Its Stop needs
    /// the reader to publish the exit and the writer to send Ctrl+C.
    Stopping,
    /// Nothing more is typed, and it reads on only until its screen is between sequences.
    ReadOn,
    /// It reads nothing: what the program writes waits in the kernel for the next build.
    Held,
}

struct PtySize {
    /// A failed kernel resize leaves Ghostty and the PTY on different grids.
    grid: Option<(u16, u16)>,
    /// An adopted PTY has no known cell size until the first explicit resize.
    cell_px: Option<(u16, u16)>,
}

/// One live PTY session with its own `GhosttyTerminal` and strictly ordered writer.
pub struct PtySession {
    pub pty_id: String,
    /// The run of its agent's sockets it was started with (`PtySpawnConfig::run`).
    pub run: u64,
    /// A person's terminal, as it was started (`PtySpawnConfig::personal`).
    pub personal: bool,
    pub tree_id: String,
    pub handle: String,
    pub pid: u32,
    pty: Arc<SpawnedPty>,
    term: Arc<Mutex<preview::Screen>>,
    /// Dedicated channel guaranteeing strictly in-order writes into the PTY master.
    input_tx: mpsc::Sender<Input>,
    alive: Arc<AtomicBool>,
    lifetime: Lifetime,
    exit_code: Arc<Mutex<Option<i32>>>,
    /// The signal that ended its program (its init's, through its init), 0 where none did:
    /// set before `exit_code`.
    exit_signal: Arc<std::sync::atomic::AtomicI32>,
    /// Told as its exit code is set ([`Self::wait_exit`]).
    exited: Arc<Condvar>,
    /// A job's terminal's own (`crate::job`): none for an agent's or a person's terminal.
    pub job: Option<Arc<JobTerm>>,
    last_proc: Mutex<Option<(u64, Instant)>>,
    key_encoder: Mutex<Option<KeyEncoder>>,
    subscribers: Arc<Mutex<Vec<mpsc::Sender<PtyEvent>>>>,
    /// Where a hand-over to the build that takes over stands: while it is under way nothing
    /// is typed, and the reader reads nothing (or, its screen in the middle of a sequence,
    /// on to that sequence's end): what the program writes waits in the kernel for that build.
    /// Its reader waits for its program's end, and says it ended, under its lock; and its
    /// end is claimed to be told under it ([`Self::claim_end`]).
    handing_over: Arc<(Mutex<Hand>, Condvar)>,
    /// Its program's end claimed by this build to tell ([`Self::claim_end`]): an end not
    /// claimed is handed to the next build with the terminal ([`Self::hold_for_handoff`]).
    end_claimed: AtomicBool,
    /// The record kept after a personal shell failed to start. Its exit
    /// has already been saved and announced.
    kept_failure: std::sync::OnceLock<String>,
    /// The number of the last change of its screen: what its program wrote, a resize, a
    /// change of the lines it keeps. Changed only under the screen's lock, where each change
    /// is made and passed on, so the numbers' order is the screen's and every listener's.
    seq: Arc<AtomicU64>,
    human_input: Arc<AtomicU64>,
    /// Snapshots asked while the screen was in the middle of a sequence: taken by the
    /// reader at the end of the first write that leaves it between sequences (`wishing`:
    /// whether any is asked).
    wishes: Arc<Mutex<Vec<mpsc::Sender<Snapshot>>>>,
    wishing: Arc<AtomicBool>,
    /// Held while one message is typed and entered, so two sent at once aren't mixed
    /// (one's text, the other's, then two Enters).
    typing: Mutex<()>,
    /// The last numbered write taken from each client that numbers them, the latest last.
    input_seen: Mutex<Vec<(String, u64)>>,
    /// Who last typed here (the writer id of a person's app run), whose desktop this
    /// terminal's SSH keys are asked of; none since anything else wrote here (an agent, the
    /// daemon), or since the terminal was handed to another build of the daemon. With it, its
    /// turn: counted up at each change of who it is, so what one asked in an earlier turn
    /// (theirs, someone else's between, theirs again) is never taken for this one's.
    typist: Arc<Mutex<(Option<String>, u64)>>,
    /// What its program last copied (OSC 52), for a person's app to take: the newest only,
    /// for [`PTY_COPY_KEPT`], none once the program has ended.
    copy: Arc<Mutex<Option<Kept>>>,
    /// The size last set: columns, rows, and a cell's width and height in pixels (unknown
    /// for an adopted terminal until an explicit resize sets it).
    size: Mutex<PtySize>,
    /// How long its program ran, from its start to its end, once it has ended: none for one
    /// adopted from the build before (whose start this one didn't see), or still running.
    /// (Measured where it ends, not where it is looked at: a busy look 6 s on took a shell
    /// that failed in 1 for one that had run.)
    lived: Arc<Mutex<Option<Duration>>>,
    /// How many of its program's writes are on its screen: counted as each is put there,
    /// under the screen's lock.
    drawn: Arc<AtomicU64>,
    /// [`Self::drawn`] when what the daemon last typed had been written to its program: its
    /// words, then its Return ([`Self::write_message_and_submit_looking`]); `u64::MAX` till
    /// its words have been.
    typed_drawn: Arc<AtomicU64>,
    /// The host's setting of its scrollback it keeps ([`PtyManager::scrollback`]'s packed
    /// form: which setting, and its lines), read and written under the screen's lock: the
    /// lines it was made with, as no setting yet, till it is given one.
    scrollback_set: AtomicU64,
}

impl PtySession {
    /// Spawn a new PTY session and start its reader + ordered writer threads.
    pub fn spawn(tree_id: String, handle: String, cfg: &PtySpawnConfig, on_event: Option<mpsc::Sender<PtyEvent>>) -> Result<Arc<Self>, PtyError> {
        let pty = Arc::new(SpawnedPty::spawn(cfg)?);
        Self::from_spawned(
            new_id(),
            cfg.run,
            cfg.personal,
            tree_id,
            handle,
            pty,
            cfg.cols,
            cfg.rows,
            Some((8, 16)),
            (None, 0),
            on_event,
            None,
            cfg.job.clone(),
            Lifetime::default(),
            olo_rex_vt::DEFAULT_SCROLLBACK_LINES,
        )
    }

    /// Adopt an inherited PTY across a `SIGURG` hot-upgrade, keeping `lines` lines of its
    /// history from now on (its screen kept what the build before allowed).
    ///
    /// # Safety
    /// `entry.master_fd` must be a valid inherited PTY master descriptor.
    /// A kept screen's descriptor, if any, must be our own and unused.
    pub unsafe fn adopt(entry: &HandoffEntry, on_event: Option<mpsc::Sender<PtyEvent>>, job: Option<Arc<JobTerm>>, lines: usize) -> Result<Arc<Self>, PtyError> {
        let pty = Arc::new(unsafe { SpawnedPty::adopt(entry.master_fd, entry.pid as libc::pid_t, (entry.started_ns > 0).then_some(entry.started_ns)) });
        let screen = match &entry.kept {
            Some(kept) => {
                // SAFETY: the caller owns both descriptors from this handoff.
                let bytes = unsafe { kept.take()? };
                if !entry.personal || entry.ended.is_none() || job.is_some() {
                    return Err(io::Error::other("invalid retained terminal").into());
                }
                Some(olo_rex_vt::snapshot::SnapshotDecoder::decode_all(bytes, false, None).map_err(|_| io::Error::other("invalid terminal snapshot"))?.0)
            }
            None => entry.screen.as_ref().and_then(|file| {
                let bytes = std::fs::read(file).ok();
                let _ = std::fs::remove_file(file);
                olo_rex_vt::snapshot::SnapshotDecoder::decode_all(bytes?, false, None).ok().map(|(term, _)| term)
            }),
        };
        let sess = Self::from_spawned(
            entry.pty_id.clone(),
            entry.run,
            entry.personal,
            entry.tree_id.clone(),
            entry.handle.clone(),
            pty,
            entry.cols,
            entry.rows,
            None,
            (screen, entry.seq),
            on_event,
            entry.ended,
            job,
            Lifetime::default(),
            lines,
        )?;
        if let Some(kept) = &entry.kept {
            sess.end_claimed.store(true, Ordering::SeqCst);
            sess.keep_failed_shell(&kept.agent_id);
        }
        *sess.input_seen.lock().unwrap_or_else(|e| e.into_inner()) = entry.input_seen.clone();
        Ok(sess)
    }

    #[allow(clippy::too_many_arguments)]
    fn from_spawned(
        pty_id: String,
        run: u64,
        personal: bool,
        tree_id: String,
        handle: String,
        pty: Arc<SpawnedPty>,
        cols: u16,
        rows: u16,
        cell_px: Option<(u16, u16)>,
        // (Its screen and the number of its last change, as the build before left them: its
        // changes are numbered on from there, so a terminal's numbers only rise, whichever
        // build tells them.)
        (screen, first_seq): (Option<GhosttyTerminal>, u64),
        on_event: Option<mpsc::Sender<PtyEvent>>,
        ended: Option<crate::pty::HandedEnd>,
        job: Option<Arc<JobTerm>>,
        lifetime: Lifetime,
        // (How many lines of its history it keeps: the host's choice.)
        lines: usize,
    ) -> Result<Arc<Self>, PtyError> {
        // (From its fork, on the forking thread, or its start as the build before said it:
        // taken before a start waited its turn there, a shell that failed at once after a
        // busy wait had run long enough to be no failure, and one adopted had no start.)
        let started_ns = pty.started_ns;
        let mut term = match screen {
            Some(term) => term,
            None => GhosttyTerminal::new(cols.max(20), rows.max(5)).map_err(|e| PtyError::Io(io::Error::other(e.to_string())))?,
        };
        // (A copy by kitty's protocol no larger than one kept: the terminal holds it as it
        // comes, 64 MiB by its own default.)
        term.limit_copies(PTY_COPY_MOST);
        term.set_scrollback_lines(lines).map_err(|e| PtyError::Io(io::Error::other(e.to_string())))?;
        let term = Arc::new(Mutex::new(preview::Screen::new(term)));
        let typist = Arc::new(Mutex::new((None, 0)));
        let copy: Arc<Mutex<Option<Kept>>> = Arc::new(Mutex::new(None));
        let handing_over = Arc::new((Mutex::new(Hand::Reading), Condvar::new()));
        let seq = Arc::new(AtomicU64::new(first_seq));
        let human_input = Arc::new(AtomicU64::new(0));
        let wishes: Arc<Mutex<Vec<mpsc::Sender<Snapshot>>>> = Arc::new(Mutex::new(Vec::new()));
        let wishing = Arc::new(AtomicBool::new(false));
        let drawn = Arc::new(AtomicU64::new(0));
        let typed_drawn = Arc::new(AtomicU64::new(0));
        // A shell that already exited needs no reader or writer after exec.
        let alive = Arc::new(AtomicBool::new(ended.is_none()));
        let exit_code = Arc::new(Mutex::new(ended.map(|e| e.code)));
        let lived = Arc::new(Mutex::new(ended.and_then(|e| e.lived_ns).map(Duration::from_nanos)));
        let exit_signal = Arc::new(std::sync::atomic::AtomicI32::new(0));
        let exited = Arc::new(Condvar::new());
        let subscribers: Arc<Mutex<Vec<mpsc::Sender<PtyEvent>>>> = Arc::new(Mutex::new(on_event.into_iter().collect()));
        let (input_tx, input_rx) = mpsc::channel::<Input>();

        // Strictly ordered PTY input writer thread (guarantees keys never shuffle!).
        let write_fd = pty.master.as_raw_fd();
        let writer_alive = alive.clone();
        let writer_pty = pty.clone();
        let (writer_drawn, writer_typed) = (drawn.clone(), typed_drawn.clone());
        let (writer_seq, writer_term, writer_human) = (seq.clone(), term.clone(), human_input.clone());
        std::thread::Builder::new()
            .name(format!("pty-wr-{}", &pty_id[..8.min(pty_id.len())]))
            .spawn(move || {
                if !writer_alive.load(Ordering::Relaxed) {
                    return;
                }
                while let Ok(input) = input_rx.recv() {
                    let (bytes, told) = match input {
                        Input::Bytes(bytes) => (bytes, None),
                        Input::Checked {
                            bytes, check, before, written,
                            #[cfg(feature = "test-snapshot")]
                            on_dequeue,
                        } => {
                            #[cfg(feature = "test-snapshot")]
                            if let Some(hold) = on_dequeue {
                                hold();
                            }
                            let allowed = writer_term.lock().ok().is_some_and(|term| {
                                Instant::now() < before
                                    && match check {
                                        InputCheck::Stamp(stamp) => writer_seq.load(Ordering::Acquire) == stamp.seq && writer_human.load(Ordering::Acquire) == stamp.human_input,
                                        InputCheck::Answer(stamp, claim) => {
                                            writer_seq.load(Ordering::Acquire) == stamp.seq
                                                && writer_human.load(Ordering::Acquire) == stamp.human_input
                                                && claim.take()
                                        }
                                        InputCheck::Screen(allows, _) => {
                                            let (screen, unfaint) = term.active_bottom_text_unfaint(u16::MAX);
                                            allows(&screen, &unfaint)
                                        }
                                    }
                            });
                            if !allowed {
                                let _ = written.send(false);
                                continue;
                            }
                            (bytes, Some(written))
                        }
                        // (Everything asked before this has been written.)
                        Input::Written(told, _pending) => {
                            let _ = told.send(());
                            continue;
                        }
                        Input::TypedWritten => {
                            writer_typed.store(writer_drawn.load(Ordering::Acquire), Ordering::Release);
                            continue;
                        }
                    };
                    if !writer_alive.load(Ordering::Relaxed) {
                        break;
                    }
                    let mut written = 0;
                    while written < bytes.len() {
                        // SAFETY: write to valid master fd held alive by writer_pty.
                        let n = unsafe { libc::write(write_fd, bytes[written..].as_ptr() as *const libc::c_void, bytes.len() - written) };
                        if n > 0 {
                            written += n as usize;
                        } else if n < 0 {
                            let err = io::Error::last_os_error();
                            if err.kind() == io::ErrorKind::Interrupted {
                                continue;
                            }
                            break;
                        } else {
                            break;
                        }
                    }
                    if let Some(told) = told {
                        let _ = told.send(written == bytes.len());
                    }
                }
                drop(writer_pty);
            })
            .map_err(PtyError::Io)?;

        // PTY master reader thread -> updates GhosttyTerminal + broadcasts live chunks.
        let reader_pty = pty.clone();
        let reader_term = term.clone();
        let reader_alive = alive.clone();
        let reader_lifetime = lifetime.clone();
        let (reader_exit, reader_exited, reader_signal) = (exit_code.clone(), exited.clone(), exit_signal.clone());
        let reader_job = job.clone();
        let reader_lived = lived.clone();
        let reader_subs = subscribers.clone();
        // (What the terminal answers to the program's own questions goes to the program
        // as what is typed does, by the one writer.)
        let reader_answers = input_tx.clone();
        let reader_handing_over = handing_over.clone();
        let (reader_typist, reader_copy) = (typist.clone(), copy.clone());
        let reader_drawn = drawn.clone();
        let (reader_seq, reader_wishes, reader_wishing) = (seq.clone(), wishes.clone(), wishing.clone());
        let (r_id, r_tree, r_handle) = (pty_id.clone(), tree_id.clone(), handle.clone());
        let handed_ended = ended.is_some();
        std::thread::Builder::new()
            .name(format!("pty-rd-{}", &pty_id[..8.min(pty_id.len())]))
            .spawn(move || {
                // (Handed over ended: nothing to read, and its end is known.)
                if handed_ended {
                    return;
                }
                // The reader holds the master for its whole lifetime, even
                // when the daemon has no spare descriptors after the fork.
                let fd = reader_pty.master.as_raw_fd();
                let read = |buf: &mut [u8]| {
                    // SAFETY: reader_pty keeps fd open and buf is writable for its full length.
                    let n = unsafe { libc::read(fd, buf.as_mut_ptr().cast(), buf.len()) };
                    if n < 0 { Err(io::Error::last_os_error()) } else { Ok(n as usize) }
                };
                let mut buf = vec![0u8; 64 * 1024];
                // (A copy's number: from the time, so one of a terminal taken up by the next
                // build of the daemon is never the number of one made before it.)
                let mut copies = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(1, |d| d.as_micros() as u64);
                let mut last_read_done: Option<Instant> = None;
                loop {
                    // Asleep until the program writes or ends. Each read is made, put on the
                    // screen and passed on with the hand-over's lock held, and none is made
                    // while a hand-over is under way: the screen saved for the next build has
                    // everything read, and what comes after it stays in the kernel for that
                    // build to read.
                    let mut waits = libc::pollfd { fd, events: libc::POLLIN, revents: 0 };
                    // SAFETY: one valid pollfd for the master held above.
                    if unsafe { libc::poll(&mut waits, 1, -1) } < 0 {
                        if io::Error::last_os_error().kind() == io::ErrorKind::Interrupted {
                            continue;
                        }
                        break;
                    }
                    let (held, let_go) = &*reader_handing_over;
                    let mut handing = held.lock().unwrap_or_else(|e| e.into_inner());
                    while *handing == Hand::Held {
                        handing = let_go.wait(handing).unwrap_or_else(|e| e.into_inner());
                    }
                    match read(&mut buf) {
                        Ok(0) => break,
                        Ok(mut n) => {
                            // Coalesce burst output before locking the terminal or assigning a
                            // sequence number so `seq` stays strictly contiguous for TermSync.
                            // Interactive reads (after >2 ms idle) only drain bytes already
                            // queued in the kernel (`poll(0)`), adding zero latency. Sustained
                            // bursts coalesce up to 64 KiB within a 2 ms window.
                            let in_burst = last_read_done.is_some_and(|at| at.elapsed() < Duration::from_millis(2));
                            let burst_start = Instant::now();
                            while n < buf.len() && *handing == Hand::Reading && !reader_wishing.load(Ordering::Acquire) {
                                let mut more = libc::pollfd { fd, events: libc::POLLIN, revents: 0 };
                                // SAFETY: one valid pollfd for the same master.
                                let ready = unsafe { libc::poll(&mut more, 1, 0) };
                                if ready > 0 && (more.revents & libc::POLLIN) != 0 {
                                    match read(&mut buf[n..]) {
                                        Ok(0) => break,
                                        Ok(extra) => {
                                            n += extra;
                                            continue;
                                        }
                                        Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                                        Err(_) => break,
                                    }
                                }
                                if !in_burst || burst_start.elapsed() >= Duration::from_millis(2) {
                                    break;
                                }
                                // SAFETY: one valid pollfd for the same master.
                                let waited = unsafe { libc::poll(&mut more, 1, 1) };
                                if waited > 0 && (more.revents & libc::POLLIN) != 0 {
                                    match read(&mut buf[n..]) {
                                        Ok(0) => break,
                                        Ok(extra) => n += extra,
                                        Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                                        Err(_) => break,
                                    }
                                } else {
                                    break;
                                }
                            }
                            last_read_done = Some(Instant::now());
                            let chunk = buf[..n].to_vec();
                            // (A job's: kept before anyone is shown it.)
                            if let Some(job) = &reader_job {
                                job.output(&chunk);
                            }
                            // This terminal is the program's: what the program asks of it
                            // (where the cursor is, what it is, a mode, a colour) is
                            // answered here and nowhere else. An app's picture of it is a
                            // mirror, and answers nothing.
                            // What it copies is kept here, for a person's app to take: never
                            // sent to the clients as it is (every client that listens would
                            // have it, whatever terminal it shows), and nothing of a
                            // person's clipboard is ever told the program. (Counted as
                            // drawn under the screen's lock: `screen_since_typed`.)
                            // (Numbered and passed on with the screen held: a snapshot taken
                            // under the same lock holds every write numbered up to its own
                            // number and none after, and each listener hears them in order.)
                            let answered = match reader_term.lock() {
                                Ok(mut t) => {
                                    let answered = t.vt_write_answering(&chunk, PTY_COPY_MOST);
                                    reader_drawn.fetch_add(1, Ordering::AcqRel);
                                    let seq = reader_seq.fetch_add(1, Ordering::AcqRel) + 1;
                                    t.changed();
                                    broadcast(&reader_subs, PtyEvent::Output { pty_id: r_id.clone(), tree_id: r_tree.clone(), handle: r_handle.clone(), seq, bytes: chunk });
                                    // (A snapshot asked in the middle of a sequence, or a
                                    // hand-over reading on to the end of one: done at the
                                    // first write that leaves the screen between them.)
                                    let wished = reader_wishing.load(Ordering::Acquire);
                                    if (wished || *handing == Hand::ReadOn)
                                        && let Ok(bytes) = t.encode_snapshot()
                                    {
                                        if wished {
                                            let (cols, rows) = t.size();
                                            reader_wishing.store(false, Ordering::Release);
                                            let shot = Snapshot { bytes, cols, rows, seq };
                                            for asked in std::mem::take(&mut *reader_wishes.lock().unwrap_or_else(|e| e.into_inner())) {
                                                let _ = asked.send(shot.clone());
                                            }
                                        }
                                        if *handing == Hand::ReadOn {
                                            *handing = Hand::Held;
                                            let_go.notify_all();
                                        }
                                    }
                                    answered
                                }
                                Err(_) => Default::default(),
                            };
                            if !answered.answers.is_empty() {
                                let _ = reader_answers.send(Input::Bytes(answered.answers));
                            }
                            if let Some(copied) = answered.copied {
                                copies += 1;
                                let (id, bytes, too_long) = match copied {
                                    Copied::Text(text) => {
                                        let bytes = text.len() as u64;
                                        *reader_copy.lock().unwrap_or_else(|e| e.into_inner()) = Some(Kept { id: copies, text, at: Instant::now() });
                                        (copies, bytes, false)
                                    }
                                    Copied::TooLong(n) => (copies, n as u64, true),
                                };
                                let typist = reader_typist.lock().unwrap_or_else(|e| e.into_inner()).0.clone();
                                let slot = CopySlot(Arc::downgrade(&reader_copy));
                                broadcast(&reader_subs, PtyEvent::Copied { pty_id: r_id.clone(), tree_id: r_tree.clone(), handle: r_handle.clone(), id, bytes, too_long, typist, slot });
                            }
                        }
                        Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                        Err(_) => break,
                    }
                }
                #[cfg(test)]
                tests::reader_at_end(&r_handle);
                // (What a job's ceiling held, written: its log whole before its end is told.)
                if let Some(job) = &reader_job {
                    job.flush();
                }
                // A program can close the terminal and keep running. Keep it
                // reachable by Stop until it exits. WNOWAIT leaves the status
                // for the owner of the run after any handoff.
                let mut code = crate::pty::ended_unwaited(reader_pty.pid, true);
                // (Waited for, and said to have ended, only while the terminal isn't being
                // handed to the daemon's next build: one handed over running is that build's to
                // wait for, with its own code. Waited for here meanwhile, it had none there. The
                // exec ends this thread; a hand-over undone lets it go on. A hand-over reading
                // on to the end of a sequence is let go at once: there is no more to read, and
                // it would wait out its bound for a sequence that can't end.)
                let (held, let_go) = &*reader_handing_over;
                let mut handing = held.lock().unwrap_or_else(|e| e.into_inner());
                while matches!(*handing, Hand::ReadOn | Hand::Held) {
                    if *handing == Hand::ReadOn {
                        *handing = Hand::Held;
                        let_go.notify_all();
                    }
                    #[cfg(test)]
                    tests::reader_waits_at_end(&r_handle);
                    handing = let_go.wait(handing).unwrap_or_else(|e| e.into_inner());
                }
                // (A job's is left to its job's thread to wait for, once its end is saved, as a
                // job's own child's is: waited for here first, an update between the two left
                // the next build nothing to read its end from, and that thread, reading it
                // after, nothing but a number another process may have by then.)
                if code.is_some() && reader_job.is_none() {
                    code = reader_pty.try_wait_signal().or(code);
                }
                reader_lifetime.reader_done(code);
                let (final_code, by_signal) = code.unwrap_or((-1, None));
                if let Some(sig) = by_signal {
                    reader_signal.store(sig, Ordering::Relaxed);
                }
                // (Before its code: whoever sees the code sees how long it ran.)
                if let (Some(started), Ok(mut l)) = (started_ns, reader_lived.lock()) {
                    *l = Some(Duration::from_nanos(crate::pty::monotonic_ns().saturating_sub(started)));
                }
                // (Ended in one step, once one taken on it as live is done: `with_current_live`.)
                #[cfg(test)]
                if reader_exit.try_lock().is_err() {
                    tests::reader_ends(&r_handle, tests::ReaderEnd::Waits);
                }
                let mut ending = reader_exit.lock().unwrap_or_else(|e| e.into_inner());
                *ending = Some(final_code);
                reader_alive.store(false, Ordering::Relaxed);
                drop(ending);
                reader_exited.notify_all();
                #[cfg(test)]
                tests::reader_ends(&r_handle, tests::ReaderEnd::Told);
                reader_term.lock().unwrap_or_else(|e| e.into_inner()).ended();
                drop(handing);
                // (What it copied goes with it.)
                *reader_copy.lock().unwrap_or_else(|e| e.into_inner()) = None;
                broadcast(&reader_subs, PtyEvent::Exited { pty_id: r_id, tree_id: r_tree, handle: r_handle, code: final_code });
            })
            .map_err(PtyError::Io)?;

        Ok(Arc::new(Self {
            pty_id,
            run,
            personal,
            tree_id,
            handle,
            pid: pty.pid as u32,
            pty,
            term,
            input_tx,
            alive,
            lifetime,
            exit_code,
            exit_signal,
            exited,
            job,
            last_proc: Mutex::new(None),
            key_encoder: Mutex::new(None),
            subscribers,
            handing_over,
            end_claimed: AtomicBool::new(false),
            kept_failure: std::sync::OnceLock::new(),
            seq,
            human_input,
            wishes,
            wishing,
            typing: Mutex::new(()),
            input_seen: Mutex::new(Vec::new()),
            typist,
            copy,
            size: Mutex::new(PtySize { grid: Some((cols, rows)), cell_px }),
            lived,
            drawn,
            typed_drawn,
            scrollback_set: AtomicU64::new(u64::from(u32::try_from(lines).unwrap_or(u32::MAX))),
        }))
    }

    pub fn is_alive(&self) -> bool {
        self.alive.load(Ordering::Relaxed)
    }

    /// Waits for its program to end (its terminal read to its end), and its exit code: the
    /// workload's, through its init; 128 and the signal where a signal ended it.
    pub fn wait_exit(&self) -> i32 {
        let mut code = self.exit_code.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            if let Some(code) = *code {
                return code;
            }
            #[cfg(test)]
            tests::exit_waited_for(&self.handle);
            code = self.exited.wait(code).unwrap_or_else(|e| e.into_inner());
        }
    }

    /// Whether its program waits at its terminal (`crate::job::waits_at_its_terminal`):
    /// looked at once, in `/proc`.
    pub fn waits_at_its_terminal(&self) -> bool {
        self.is_alive() && crate::job::waits_at_its_terminal(self.pid as i32, self.pty.master.as_raw_fd(), self.pty.slave_rdev)
    }

    /// [`Self::wait_exit`], with the signal that ended its program where one did.
    pub fn wait_end(&self) -> (i32, Option<i32>) {
        let code = self.wait_exit();
        (code, Some(self.exit_signal.load(Ordering::Relaxed)).filter(|sig| *sig > 0))
    }

    pub fn exit_code(&self) -> Option<i32> {
        self.exit_code.lock().ok().and_then(|g| *g)
    }

    /// How long its program ran, start to end, once ended (see `lived`).
    pub fn lived(&self) -> Option<Duration> {
        self.lived.lock().ok().and_then(|g| *g)
    }

    /// Enqueue bytes in strict FIFO order into the PTY. Refused (`WouldBlock`) while the
    /// terminal is handed to the daemon's next build: taken then, they would be written by
    /// nobody, or written and never answered for, so whoever asks is to ask again.
    /// Written by anything but a person typing (an agent's message, the daemon answering a
    /// question for its program): from now on nobody's desktop is asked for this
    /// terminal's SSH keys, till a person types here again.
    pub fn write_input(&self, bytes: Vec<u8>) -> io::Result<()> {
        self.enqueue(bytes, Some(None), false, false)
    }

    /// A detached worker still needs Stop's Ctrl+C. A stale reference
    /// to its terminal must not restart the ordinary input stream.
    pub fn interrupt_for_stop(&self) -> io::Result<()> {
        self.enqueue(vec![0x03], Some(None), false, true)
    }

    /// `bytes` queued for the program, in order; `typist`, when given, becomes who last
    /// typed here in the same step, before the program can read them (so what they start
    /// asks the right desktop). Refused (`WouldBlock`) while the terminal is handed to the
    /// daemon's next build: taken then, they would be written by nobody, or written and
    /// never answered for, so whoever asks is to ask again.
    fn enqueue(&self, bytes: Vec<u8>, typist: Option<Option<&str>>, human: bool, stopping: bool) -> io::Result<()> {
        let handing = self.handing_over.0.lock().unwrap_or_else(|e| e.into_inner());
        if *handing != Hand::Reading && !(stopping && *handing == Hand::Stopping) {
            return Err(io::Error::new(io::ErrorKind::WouldBlock, "the terminal is being handed to the daemon's next build"));
        }
        if human && !bytes.is_empty() {
            self.human_input.fetch_add(1, Ordering::Release);
        }
        if let Some(typist) = typist
            && !bytes.is_empty()
        {
            let mut now = self.typist.lock().unwrap_or_else(|e| e.into_inner());
            if now.0.as_deref() != typist {
                *now = (typist.map(ToOwned::to_owned), now.1 + 1);
            }
        }
        self.input_tx.send(Input::Bytes(bytes)).map_err(|_| io::Error::new(io::ErrorKind::BrokenPipe, "pty writer closed"))
    }

    /// A person's unnumbered input, without a viewer ID to remember.
    pub fn write_human_input(&self, bytes: Vec<u8>) -> io::Result<()> {
        self.enqueue(bytes, Some(None), true, false)
    }

    /// A screen, its width and cursor read together with the revisions that can invalidate input.
    pub fn input_screen(&self) -> Option<InputScreen> {
        let term = self.term.lock().ok()?;
        let text = term.active_bottom_text(u16::MAX, |_| true);
        let stamp = InputScreenStamp { seq: self.seq.load(Ordering::Acquire), human_input: self.human_input.load(Ordering::Acquire) };
        Some(InputScreen { text, cols: term.size().0, cursor: term.active_cursor(), stamp })
    }

    /// Has the program read all input queued at its end of the PTY?
    /// If we cannot see the queue, we cannot confirm a read.
    pub fn input_drained(&self) -> bool {
        let Some(peer) = crate::job::open_peer(self.pty.master.as_raw_fd()) else { return false };
        let mut waiting: libc::c_int = 0;
        // SAFETY: FIONREAD writes an int through the supplied pointer.
        let result = unsafe { libc::ioctl(peer.as_raw_fd(), libc::FIONREAD, &mut waiting) };
        result == 0 && waiting == 0
    }

    /// Write a key only while the screen and the person's input match the observation.
    pub fn write_seen_key(&self, key: &PtyKey, stamp: InputScreenStamp) -> io::Result<bool> {
        let Some(bytes) = self.pressed(key) else { return Ok(false) };
        self.checked_input(bytes, InputCheck::Stamp(stamp))
    }

    /// Send the daemon's answer and Return together, on the observed screen only.
    /// The writer and an explicit answer compete for the same claim.
    pub fn write_seen_answer(&self, choice: usize, stamp: InputScreenStamp, claim: Arc<AnswerClaim>) -> io::Result<bool> {
        if !(1..=9).contains(&choice) {
            return Ok(false);
        }
        self.checked_input(vec![b'0' + choice as u8, b'\r'], InputCheck::Answer(stamp, claim))
    }

    /// An explicit choice has already cancelled any pending automatic answer.
    pub fn write_seen_choice(&self, choice: usize, stamp: InputScreenStamp, claim: Arc<AnswerClaim>) -> io::Result<bool> {
        self.checked_input(format!("{choice}\r").into_bytes(), InputCheck::Answer(stamp, claim))
    }

    /// Paste without Return only while the observed screen and human input still match.
    pub fn paste_seen(&self, text: &str, stamp: InputScreenStamp) -> io::Result<bool> {
        let bytes = if self.input_modes().2 { format!("\x1b[200~{text}\x1b[201~").into_bytes() } else { text.as_bytes().to_vec() };
        self.checked_input(bytes, InputCheck::Stamp(stamp))
    }

    /// Count of writes from a person in this terminal.
    pub fn human_input(&self) -> u64 {
        self.human_input.load(Ordering::Acquire)
    }

    /// Queue the daemon's input only if no key intervened. The writer
    /// still checks the screen when it reaches these bytes.
    pub fn write_checked_input(&self, bytes: Vec<u8>, allows: ScreenAllowsInput, human_input: u64) -> io::Result<bool> {
        self.checked_input(bytes, InputCheck::Screen(allows, human_input))
    }

    fn checked_input(&self, bytes: Vec<u8>, check: InputCheck) -> io::Result<bool> {
        let (written, result) = mpsc::channel();
        let before = Instant::now() + SNAPSHOT_WAIT;
        {
            let handing = self.handing_over.0.lock().unwrap_or_else(|e| e.into_inner());
            if *handing != Hand::Reading {
                return Ok(false);
            }
            // enqueue holds this same lock from counting a person's key
            // through sending it to the one writer. A key that comes
            // after this check therefore goes behind our bytes.
            if let InputCheck::Screen(_, expected) | InputCheck::Answer(InputScreenStamp { human_input: expected, .. }, _) = &check {
                if self.human_input() != *expected {
                    return Ok(false);
                }
                let mut typist = self.typist.lock().unwrap_or_else(|e| e.into_inner());
                if typist.0.is_some() {
                    *typist = (None, typist.1 + 1);
                }
            }
            self.input_tx
                .send(Input::Checked {
                    bytes,
                    check,
                    before,
                    written,
                    #[cfg(feature = "test-snapshot")]
                    on_dequeue: ON_ANSWER_DEQUEUE.take(),
                })
                .map_err(|_| io::Error::new(io::ErrorKind::BrokenPipe, "pty writer closed"))?;
        }
        result.recv_timeout(before.saturating_duration_since(Instant::now())).map_err(|e| io::Error::new(io::ErrorKind::TimedOut, e))
    }

    /// Bytes a client numbers (`writer`'s write `seq`, counted from 1) are written once:
    /// the same write come again, or an earlier one, is taken as written. A client sends
    /// a write again when its answer never came, and can't know whether it was written.
    /// `typed`: a person typed them (keys, a paste), so the terminal's keys are theirs from
    /// now on; false for what the client's terminal answers of itself, which changes
    /// nothing. A write sent again changes nothing either. `keys`: the keys pressed among
    /// them, put as the program asked to be told them ([`PtySession::keyed`]). The kitty
    /// keyboard flags they were put by (0: as they came) and whether this
    /// call queued any bytes.
    pub fn write_input_once(&self, writer: &str, seq: u64, bytes: Vec<u8>, typed: bool, keys: &[PtyKey]) -> io::Result<(u8, bool)> {
        let (bytes, flags) = self.keyed(bytes, keys);
        let mut seen = self.input_seen.lock().unwrap_or_else(|e| e.into_inner());
        let at = seen.iter().position(|(who, _)| who == writer);
        if at.is_some_and(|at| seq <= seen[at].1) {
            return Ok((flags, false));
        }
        let wrote = !bytes.is_empty();
        self.enqueue(bytes, typed.then_some(Some(writer)), typed, false)?;
        if let Some(at) = at {
            seen.remove(at);
        }
        seen.push((writer.to_owned(), seq));
        // (One a client that ever typed here; the oldest go.)
        if seen.len() > 64 {
            seen.remove(0);
        }
        Ok((flags, wrote))
    }

    /// `bytes` with the keys among them (`keys`) put as the program asked to be told them,
    /// by libghostty's encoder set from this terminal as it stands now (the kitty keyboard
    /// flags the program pushed, its cursor and keypad modes), and the flags. Where the
    /// program asked for nothing (flags 0) they are xterm's legacy bytes, as the client
    /// made them. A client's spans are its word, checked: where they don't fit the bytes
    /// ([`PtyKey::fits`]) or name a key the encoder doesn't know, every byte is written as
    /// it came; a key the encoder makes nothing of keeps the client's bytes. Never a byte
    /// that is neither the client's nor the encoder's for that key.
    pub fn keyed(&self, bytes: Vec<u8>, keys: &[PtyKey]) -> (Vec<u8>, u8) {
        if keys.is_empty() || !PtyKey::fits(keys, &bytes) || !keys.iter().all(|k| KeyEncoder::knows(&k.key)) {
            return (bytes, 0);
        }
        let encoded = self.with_encoder(|encoder, flags| {
            if flags == 0 {
                return None;
            }
            let mut out = Vec::with_capacity(bytes.len() + 8 * keys.len());
            let mut from = 0;
            for k in keys {
                let (at, end) = (k.at as usize, k.at as usize + k.len as usize);
                out.extend_from_slice(&bytes[from..at]);
                match encode(encoder, k) {
                    Some(said) => out.extend_from_slice(&said),
                    None => out.extend_from_slice(&bytes[at..end]),
                }
                from = end;
            }
            out.extend_from_slice(&bytes[from..]);
            Some((out, flags))
        });
        match encoded.flatten() {
            Some(pair) => pair,
            None => (bytes, 0),
        }
    }

    /// The bytes for `key` alone, as the program asked to be told it: the kitty keyboard
    /// protocol's where it pushed the protocol's flags, else what the key sends in Olo's
    /// terminals ([`xterm_key`], and xterm's encoding as the terminal's modes are). None
    /// for a key the encoder makes nothing of. (`oa key`'s keys with modifiers its table
    /// hasn't: `ctrl-enter`.)
    pub fn pressed(&self, key: &PtyKey) -> Option<Vec<u8>> {
        if key.text.len() > olo_armada_proto::PTY_KEY_TEXT_MOST {
            return None;
        }
        self.with_encoder(|encoder, flags| match flags {
            0 => xterm_key(key).or_else(|| encode(encoder, key)),
            _ => encode(encoder, key),
        })?
    }

    /// Reuses a per-session `KeyEncoder` synchronized with the terminal's current modes,
    /// avoiding FFI allocation and teardown on every keystroke.
    fn with_encoder<R>(&self, f: impl FnOnce(&mut KeyEncoder, u8) -> R) -> Option<R> {
        let mut slot = self.key_encoder.lock().ok()?;
        let encoder = match slot.as_mut() {
            Some(enc) => enc,
            None => slot.insert(KeyEncoder::new().ok()?),
        };
        let flags = {
            let term = self.term.lock().ok()?;
            encoder.set_from_terminal(&term).ok()?
        };
        Some(f(encoder, flags))
    }

    /// Current monotonic screen output/resize sequence number.
    pub fn seq(&self) -> u64 {
        self.seq.load(Ordering::Acquire)
    }

    /// What its program copied as copy `id` ([`PtyEvent::Copied`]), where that is still
    /// the one kept and no more than [`PTY_COPY_KEPT`] old: kept for another person's app
    /// that shows the terminal, till then.
    pub fn copied(&self, id: u64) -> Option<Vec<u8>> {
        let mut kept = self.copy.lock().unwrap_or_else(|e| e.into_inner());
        if kept.as_ref().is_some_and(|c| c.at.elapsed() >= PTY_COPY_KEPT) {
            *kept = None;
        }
        kept.as_ref().filter(|c| c.id == id).map(|c| c.text.clone())
    }

    /// Who last typed here, if a person did and nothing else has written since, and the
    /// turn they have typed in since (see `typist`).
    pub fn typist(&self) -> Option<(String, u64)> {
        let now = self.typist.lock().unwrap_or_else(|e| e.into_inner());
        now.0.clone().map(|who| (who, now.1))
    }

    /// Resize both the kernel PTY and the in-process `GhosttyTerminal`. A cell size of 0
    /// is "as it was". Nothing is done where nothing changes: the program is told of a new
    /// size (SIGWINCH) only when there is one. (Every attach set the size again with no
    /// cell size, after a resize that had one: the program was told its window changed
    /// each time its agent was selected or the app connected again, and a shell drawing
    /// its line again under the person's typing left stray letters.)
    pub fn resize(&self, cols: u16, rows: u16, cell_w: u16, cell_h: u16) -> io::Result<()> {
        self.resize_if(cols, rows, cell_w, cell_h, || true)
    }

    /// Check the view after earlier resizes finish. A newer attach that
    /// arrives during this one will resize last, without holding a lock
    /// shared with unrelated terminals.
    pub fn resize_if(&self, cols: u16, rows: u16, cell_w: u16, cell_h: u16, current: impl FnOnce() -> bool) -> io::Result<()> {
        self.resize_with(cols, rows, cell_w, cell_h, current, |w, h| self.pty.resize(cols, rows, w, h))
    }

    fn resize_with(&self, cols: u16, rows: u16, cell_w: u16, cell_h: u16, current: impl FnOnce() -> bool, apply: impl FnOnce(u16, u16) -> io::Result<()>) -> io::Result<()> {
        let mut size = self.size.lock().unwrap_or_else(|e| e.into_inner());
        if !current() {
            return Ok(());
        }
        let next_cell = if cell_w == 0 || cell_h == 0 { size.cell_px } else { Some((cell_w, cell_h)) };
        if size.grid == Some((cols, rows)) && size.cell_px == next_cell {
            return Ok(());
        }
        let (cell_w, cell_h) = next_cell.unwrap_or((8, 16));
        // (The screen first, numbered and passed on, then its program told, as a terminal
        // of its own does: a program that draws again at once for its new size is read
        // into a screen of that size. Told first, a quick repaint could be read into the
        // old one.)
        {
            let mut t = self.term.lock().map_err(|_| io::Error::other("terminal lock poisoned"))?;
            let (c, r) = (cols.max(20), rows.max(5));
            // Ghostty checks the axis and cell limits before changing the grid.
            t.resize(c, r, cell_w as u32, cell_h as u32).map_err(|error| match error {
                olo_rex_vt::VtError::LimitExceeded | olo_rex_vt::VtError::InvalidValue => io::Error::new(io::ErrorKind::InvalidInput, error),
                other => io::Error::other(other),
            })?;
            let seq = self.seq.fetch_add(1, Ordering::AcqRel) + 1;
            t.changed();
            broadcast(&self.subscribers, PtyEvent::Resized { pty_id: self.pty_id.clone(), tree_id: self.tree_id.clone(), handle: self.handle.clone(), seq, cols: c, rows: r });
        }
        apply(cell_w, cell_h).inspect_err(|_| size.grid = None)?;
        *size = PtySize { grid: Some((cols, rows)), cell_px: Some((cell_w, cell_h)) };
        Ok(())
    }

    /// The colours the person sees this terminal in (their app's theme), for a program
    /// that asks what they are: one that picks its own colours by the ground's (light or
    /// dark) is told the ground it is really drawn on.
    /// (Each colour `[r, g, b]`; `palette` the sixteen ANSI ones, fewer leaving the rest
    /// as they are.)
    pub fn set_colors(&self, foreground: [u8; 3], background: [u8; 3], cursor: Option<[u8; 3]>, palette: &[[u8; 3]]) -> io::Result<()> {
        self.set_colors_if(foreground, background, cursor, palette, || true)
    }

    /// Recheck the visit after waiting for the terminal lock.
    pub fn set_colors_if(&self, foreground: [u8; 3], background: [u8; 3], cursor: Option<[u8; 3]>, palette: &[[u8; 3]], current: impl FnOnce() -> bool) -> io::Result<()> {
        let rgb = |[r, g, b]: [u8; 3]| olo_rex_vt::Rgb::new(r, g, b);
        let mut theme = olo_rex_vt::TerminalTheme { foreground: rgb(foreground), background: rgb(background), cursor: cursor.map(rgb), ..Default::default() };
        for (slot, color) in theme.palette.iter_mut().zip(palette.iter().take(16)) {
            *slot = rgb(*color);
        }
        let mut term = self.term.lock().map_err(|_| io::Error::other("the terminal's lock is poisoned"))?;
        if !current() {
            return Ok(());
        }
        term.apply_theme(&theme).map_err(|e| io::Error::other(e.to_string()))?;
        term.changed();
        Ok(())
    }

    /// Its screen and history as they stand, a lossless `GHOSTSNP` snapshot, with the
    /// number of the last change it holds. In the middle of a sequence (a program's write
    /// split between two reads: half a colour, half a character) libghostty encodes none:
    /// it is taken at the end of the first write after that leaves the screen between
    /// sequences, waited for `within` at most. A program that ended in the middle of one
    /// never ends it: its screen is taken with the sequence cut ([`CANCEL`]).
    /// (Refused at once, as it was, an app showing another agent kept that one's screen
    /// and wrote this one's output over it, and one connecting again kept the screen from
    /// before, till a resize had the program draw all of it again.)
    pub fn snapshot(&self, within: Duration) -> io::Result<Snapshot> {
        let asked = {
            let t = self.term.lock().map_err(|_| io::Error::other("the terminal's lock is poisoned"))?;
            if let Ok(bytes) = t.encode_snapshot() {
                let (cols, rows) = t.size();
                return Ok(Snapshot { bytes, cols, rows, seq: self.seq.load(Ordering::Acquire) });
            }
            if !self.is_alive() {
                drop(t);
                return self.cut_snapshot();
            }
            // (Asked with the screen held: the reader's next write sees it.)
            let (asked, answered) = mpsc::channel();
            self.wishes.lock().unwrap_or_else(|e| e.into_inner()).push(asked);
            self.wishing.store(true, Ordering::Release);
            answered
        };
        #[cfg(feature = "test-snapshot")]
        let within = ON_SNAPSHOT_WAIT.take().map_or(within, |release| release());
        match asked.recv_timeout(within) {
            Ok(shot) => Ok(shot),
            Err(_) if !self.is_alive() => self.cut_snapshot(),
            Err(_) => Err(io::Error::other(format!("its program has been in the middle of writing a sequence for {} s", within.as_secs_f32()))),
        }
    }

    /// The screen with the sequence it is in the middle of cut ([`CANCEL`], numbered and
    /// passed on as the program's own writes are, so every copy of it is the same), then
    /// its snapshot.
    fn cut_snapshot(&self) -> io::Result<Snapshot> {
        let mut t = self.term.lock().map_err(|_| io::Error::other("the terminal's lock is poisoned"))?;
        if t.encode_snapshot().is_err() {
            t.vt_write(CANCEL);
            let seq = self.seq.fetch_add(1, Ordering::AcqRel) + 1;
            t.changed();
            broadcast(&self.subscribers, PtyEvent::Output { pty_id: self.pty_id.clone(), tree_id: self.tree_id.clone(), handle: self.handle.clone(), seq, bytes: CANCEL.to_vec() });
        }
        let bytes = t.encode_snapshot().map_err(|e| io::Error::other(e.to_string()))?;
        let (cols, rows) = t.size();
        Ok(Snapshot { bytes, cols, rows, seq: self.seq.load(Ordering::Acquire) })
    }

    /// Keeps the host's setting `at` of its scrollback from now on (packed: which setting,
    /// and its lines), where it is a later setting than the one it keeps: fewer lines than it
    /// holds, and the oldest go at once. Two settings reaching it in either order (a change's
    /// sweep, and its own registration's) leave it on the later. Another number of lines is
    /// a change of its screen, numbered and passed on with the screen held as what its
    /// program writes is: every copy lets go of the same lines at the same place. (Told by
    /// the host's one push, sent past output still on its way, a copy trimmed before it
    /// wrote that output kept lines the host had let go.)
    fn keep_scrollback(&self, at: u64) {
        let Ok(mut t) = self.term.lock() else { return };
        let kept = self.scrollback_set.load(Ordering::Relaxed);
        if at >> 32 <= kept >> 32 {
            return;
        }
        self.scrollback_set.store(at, Ordering::Relaxed);
        let lines = lines_set(at);
        if lines != lines_set(kept) && t.set_scrollback_lines(lines).is_ok() {
            let seq = self.seq.fetch_add(1, Ordering::AcqRel) + 1;
            t.changed();
            let lines = u32::try_from(lines).unwrap_or(u32::MAX);
            broadcast(&self.subscribers, PtyEvent::Scrollback { pty_id: self.pty_id.clone(), tree_id: self.tree_id.clone(), handle: self.handle.clone(), seq, lines });
        }
    }

    /// The last `max_lines` lines of screen and history, or all lines for zero.
    pub fn plain_text(&self, max_lines: usize) -> String {
        let Ok(t) = self.term.lock() else { return String::new() };
        t.plain_text_tail(max_lines).unwrap_or_default()
    }

    /// Read every row of the active screen once, including blank rows.
    /// A prompt or dialog can start at the top of a tall terminal.
    pub fn active_screen_text(&self) -> String {
        self.active_bottom_text(u16::MAX)
    }

    /// Read up to the last `rows` rows of the active screen, one line per
    /// physical row. Zero returns no text. Scrollback is always excluded.
    pub fn active_bottom_text(&self, rows: u16) -> String {
        if rows == 0 {
            return String::new();
        }
        let Ok(t) = self.term.lock() else { return String::new() };
        t.active_bottom_text(rows, |_| true)
    }

    /// The active screen's last `rows` rows, `(plain, unfaint)`: as read, and with what is
    /// drawn faint left out as blanks, of one screen (`olo_rex_vt`'s
    /// `active_bottom_text_unfaint`). For whether an input field holds a person's words or
    /// only its program's own hint, told by how it is drawn
    /// (`olo_agent_screen::field_empty_drawn`).
    pub fn active_bottom_text_unfaint(&self, rows: u16) -> (String, String) {
        let Ok(t) = self.term.lock() else { return (String::new(), String::new()) };
        t.active_bottom_text_unfaint(rows)
    }

    /// [`Self::active_bottom_text_unfaint`], and whether that screen was drawn after what
    /// the daemon last typed (`write_message_and_submit`) had reached its program (its words,
    /// for a look before its Return; its Return, for one after): some write of the program's
    /// put on it since. A screen from before can't say what was done with what was typed:
    /// its field drawn empty there is the field as it was.
    pub fn screen_since_typed(&self, rows: u16) -> (String, String, bool) {
        let Ok(t) = self.term.lock() else { return (String::new(), String::new(), false) };
        let (plain, unfaint) = t.active_bottom_text_unfaint(rows);
        // (Read under the screen's lock, which the count is made under: the screen read and
        // its count are one.)
        let mark = self.typed_drawn.load(Ordering::Acquire);
        (plain, unfaint, mark != u64::MAX && self.drawn.load(Ordering::Acquire) > mark)
    }

    /// Live terminal input mode flags (kitty keyboard, mouse tracking, bracketed paste).
    pub fn input_modes(&self) -> (u8, bool, bool) {
        let Ok(t) = self.term.lock() else { return (0, false, false) };
        (t.kitty_keyboard_flags(), t.mouse_tracking(), t.bracketed_paste_mode())
    }

    /// Write a prompt/message using bracketed paste when the terminal has mode 2004 on,
    /// followed by Enter (`\r`) as a separate write so TUIs never swallow Enter as a paste newline.
    pub fn write_message_and_submit(&self, text: &str) -> io::Result<()> {
        self.type_and_submit(text, None, None).map(|_| ())
    }

    /// [`Self::write_message_and_submit`], its screen looked at once just before its Return
    /// is queued: `look` is given it as [`Self::screen_since_typed`] reads it, drawn since its
    /// words were written or not, to judge before anything its Return makes can be drawn.
    pub fn write_message_and_submit_looking(&self, text: &str, look: ScreenLook<'_>) -> io::Result<()> {
        self.type_and_submit(text, Some(look), None).map(|_| ())
    }

    /// Both the paste and Return must follow the same last human key.
    /// Check the screen separately at the writer for each.
    pub fn write_checked_prompt(&self, text: &str, look: ScreenLook<'_>, human_input: u64, may_paste: ScreenAllowsInput, may_submit: ScreenAllowsInput) -> io::Result<PromptWrite> {
        self.type_and_submit(text, Some(look), Some((human_input, may_paste, may_submit)))
    }

    fn type_and_submit(&self, text: &str, look: Option<ScreenLook<'_>>, checks: Option<(u64, ScreenAllowsInput, ScreenAllowsInput)>) -> io::Result<PromptWrite> {
        let _one_at_a_time = self.typing.lock().unwrap_or_else(|e| e.into_inner());
        let (_, _, bracketed_paste) = self.input_modes();
        let clean = text.trim_end_matches(['\r', '\n']);
        let body_bytes = if bracketed_paste { format!("\x1b[200~{clean}\x1b[201~").into_bytes() } else { clean.as_bytes().to_vec() };
        // (Its marks are taken by the one writer, in order, as it writes: once its words
        // are written, for the look just before its Return; and again just before its Return
        // is written, for every look after. A mark stored after the Return was written
        // missed what the reader drew between that write and the storing: a harness that
        // answers a Return with one draw and rests was never drawn since, and a line it took
        // was said left as typed (the lead's review, 2026-12-08). Drawn after the Return,
        // nothing is counted before its mark.)
        self.typed_drawn.store(u64::MAX, Ordering::Release);
        if let Some((human_input, may_paste, _)) = checks {
            if !self.write_checked_input(body_bytes, may_paste, human_input)? {
                return Ok(PromptWrite::Blocked);
            }
        } else {
            self.write_input(body_bytes)?;
        }
        let _ = self.input_tx.send(Input::TypedWritten);
        std::thread::sleep(Duration::from_millis(80));
        if let Some(look) = look {
            let (plain, unfaint, since) = self.screen_since_typed(u16::MAX);
            look(&plain, &unfaint, since);
        }
        let _ = self.input_tx.send(Input::TypedWritten);
        if let Some((human_input, _, may_submit)) = checks {
            if !self.write_checked_input(b"\r".to_vec(), may_submit, human_input)? {
                return Ok(PromptWrite::Drafted);
            }
        } else {
            self.write_input(b"\r".to_vec())?;
        }
        Ok(PromptWrite::Submitted)
    }

    /// Subscribe to live `PtyEvent`s from this PTY.
    pub fn subscribe(&self, tx: mpsc::Sender<PtyEvent>) {
        if let Ok(mut subs) = self.subscribers.lock() {
            subs.push(tx);
        }
    }

    /// Its run's process tree and what it takes (CPU%, RSS, process count, cwd, foreground
    /// program), as `procs` read them: one reading serves every terminal a look reads. Its CPU
    /// share is counted from its last sample's reading to this one.
    pub fn sample_resources(&self, procs: &ProcTable) -> (ProcSnapshot, ResourceStats) {
        let prev = self.last_proc.lock().ok().and_then(|g| *g).map(|(ticks, at)| (ticks, procs.at.saturating_duration_since(at).as_secs_f64()));
        let (snap, stats) = procs.tree_stats(self.pid, prev);
        if snap.alive
            && let Ok(mut g) = self.last_proc.lock()
        {
            *g = Some((snap.total_ticks, procs.at));
        }
        (snap, stats)
    }

    /// Lightweight monitor resource sample: avoids reading `/proc/<pid>/cwd` and allocating
    /// per-process command names.
    pub fn sample_resources_light(&self, procs: &ProcTable) -> (bool, ResourceStats) {
        let prev = self.last_proc.lock().ok().and_then(|g| *g).map(|(ticks, at)| (ticks, procs.at.saturating_duration_since(at).as_secs_f64()));
        let (alive, total_ticks, stats) = procs.tree_resources(self.pid, prev);
        if alive && let Ok(mut g) = self.last_proc.lock() {
            *g = Some((total_ticks, procs.at));
        }
        (alive, stats)
    }

    /// Ends the run, all of it: `SIGTERM` to its init (which ends everything below it:
    /// [`crate::init`]) and its process group, and after `grace` `SIGKILL` to every process
    /// still below the init, then to the init itself, last (while it lives, what is orphaned
    /// as the others are killed comes back to it, and is found).
    pub fn terminate(&self, grace: Duration) {
        if !self.is_alive() {
            return;
        }
        self.pty.signal(libc::SIGTERM);
        let deadline = Instant::now() + grace;
        while self.is_alive() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(25));
        }
        if self.is_alive() {
            crate::tree::kill_descendants(self.pid as i32);
            self.pty.signal(libc::SIGKILL);
        }
    }

    /// Prepare a `HandoffEntry` for `SIGURG` hot-upgrade `exec`: reading stops here (what
    /// the program writes from now on waits in the kernel for the build that takes over),
    /// and the screen as it stands is saved in `dir` for that build to start from. A
    /// terminal whose program has ended is handed over only where its end isn't told here
    /// ([`Self::claim_end`]), with its code, for that build to tell; none where it is.
    /// (One terminal's [`PtyManager::prepare_all_handoffs`].)
    pub fn prepare_handoff(&self, dir: &std::path::Path) -> Option<HandoffEntry> {
        prepare_handoffs(&[self], dir, || {})?.pop()
    }

    /// A hand-over's first step: nothing more is taken to be typed, and nothing more read
    /// (a message being typed is typed to its Enter first). A reported
    /// failed shell travels separately via [`PtyManager::prepare_failed_terminals`].
    fn hold_for_handoff(&self, pending: &Arc<AfterWrites>) -> Option<Held> {
        let typing = self.typing.lock().unwrap_or_else(|e| e.into_inner());
        {
            // (Running, or ended, read under the lock its reader says it ended under, and an
            // end is claimed under: told here or by the next build, never by both or neither.
            // The next build needs the code of an exit the watcher hasn't reported.)
            let mut hand = self.handing_over.0.lock().unwrap_or_else(|e| e.into_inner());
            if *hand == Hand::Stopping || (!self.is_alive() && self.end_claimed.load(Ordering::SeqCst)) {
                return None;
            }
            *hand = Hand::Held;
        }
        drop(typing);
        let ended = (!self.is_alive()).then(|| crate::pty::HandedEnd { code: self.exit_code().unwrap_or(-1), lived_ns: self.lived().map(|d| d.as_nanos() as u64) });
        let written = ended.is_none().then(|| {
            let (told, written) = mpsc::channel();
            self.input_tx.send(Input::Written(told, Arc::clone(pending))).ok().map(|()| written)
        });
        Some(Held { ended, written: written.flatten() })
    }

    /// Its second: a screen in the middle of a sequence reads on to the sequence's end
    /// (libghostty encodes no screen in the middle of one, and the next build would start
    /// from a blank screen); whether it does.
    fn read_on_for_handoff(&self) -> bool {
        let (held, let_go) = &*self.handing_over;
        let mut hand = held.lock().unwrap_or_else(|e| e.into_inner());
        if *hand == Hand::Stopping {
            return false;
        }
        let between = self.term.lock().map(|t| t.encode_snapshot().is_ok()).unwrap_or(true);
        if between || !self.is_alive() {
            return false;
        }
        *hand = Hand::ReadOn;
        let_go.notify_all();
        true
    }

    /// Its third: read on till between sequences, or `deadline`, and then held where it is.
    fn held_by(&self, deadline: Instant) {
        #[cfg(test)]
        let deadline = tests::read_deadline(deadline);
        let (held, let_go) = &*self.handing_over;
        let mut hand = held.lock().unwrap_or_else(|e| e.into_inner());
        while *hand == Hand::ReadOn {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                *hand = Hand::Held;
                break;
            }
            hand = let_go.wait_timeout(hand, left).unwrap_or_else(|e| e.into_inner()).0;
        }
    }

    /// Its last: its entry, with its screen saved in `dir`. Still in the middle of a
    /// sequence at the hand-over's bound, the sequence is cut ([`CANCEL`]): the next build
    /// starts from everything drawn before it, and what is left of it, read there, is drawn
    /// as text till the program draws over it. `ended`: its program's end, untold here.
    fn handoff_entry(&self, dir: &std::path::Path, ended: Option<crate::pty::HandedEnd>) -> HandoffEntry {
        // (A job's held output written now, its reader held: the next build keeps on from
        // the log's end.)
        if let Some(job) = &self.job {
            job.flush();
        }
        let shot = self.snapshot(Duration::ZERO).or_else(|_| self.cut_snapshot()).ok();
        let (cols, rows) = shot.as_ref().map_or_else(|| self.term.lock().map(|t| t.size()).unwrap_or((120, 40)), |s| (s.cols, s.rows));
        let seq = shot.as_ref().map_or_else(|| self.seq.load(Ordering::Acquire), |s| s.seq);
        let screen = shot.and_then(|shot| {
            use std::io::Write as _;
            use std::os::unix::fs::OpenOptionsExt as _;
            let file = dir.join(format!("handoff-{}.screen", self.pty_id));
            // (What an agent's terminal showed is the account's alone.)
            let mut out = std::fs::OpenOptions::new().write(true).create(true).truncate(true).mode(0o600).open(&file).ok()?;
            out.write_all(&shot.bytes).ok()?;
            Some(file)
        });
        let input_seen = self.input_seen.lock().unwrap_or_else(|e| e.into_inner()).clone();
        HandoffEntry {
            pty_id: self.pty_id.clone(),
            tree_id: self.tree_id.clone(),
            handle: self.handle.clone(),
            master_fd: self.pty.prepare_for_exec(),
            pid: self.pid,
            cols,
            rows,
            screen,
            input_seen,
            run: self.run,
            personal: self.personal,
            started_ns: self.pty.started_ns.unwrap_or(0),
            seq,
            ended,
            kept: None,
        }
    }

    /// Called only for the failed shell the desktop keeps open so
    /// its owner can read the error. The watcher finished telling it.
    pub fn keep_failed_shell(&self, agent_id: &str) {
        if self.personal && !self.is_alive() && self.end_claimed.load(Ordering::SeqCst) && self.job.is_none() {
            let _ = self.kept_failure.set(agent_id.to_owned());
        }
    }

    /// A new terminal wakes the watcher for every session. Skip an exit
    /// it has already claimed, including a failed shell kept for its owner.
    pub fn end_claimed(&self) -> bool {
        self.end_claimed.load(Ordering::SeqCst)
    }

    /// Whether a look at its program's end may go on: never while the terminal is being
    /// handed to the daemon's next build, which tells the end instead (handed over as ended:
    /// [`Self::hold_for_handoff`]). A look that `tells` it claims it: the terminal isn't
    /// handed over after that. One that tells nothing (its run's record not yet saved by
    /// its start) leaves it to the next look, or to the next build where a hand-over comes
    /// first.
    pub fn claim_end(&self, tells: bool) -> bool {
        let handing = self.handing_over.0.lock().unwrap_or_else(|e| e.into_inner());
        if *handing != Hand::Reading || self.kept_failure.get().is_some() {
            return false;
        }
        if tells {
            self.end_claimed.store(true, Ordering::SeqCst);
        }
        true
    }

    /// The claim of a look that couldn't save the end it claimed, given back: it told
    /// nothing. The end is the next look's to tell, or the next build's where a hand-over
    /// comes first. (An update waits for the look under way before it hands over.)
    pub fn unclaim_end(&self) {
        let _handing = self.handing_over.0.lock().unwrap_or_else(|e| e.into_inner());
        self.end_claimed.store(false, Ordering::SeqCst);
    }

    /// This terminal now belongs to Stop. A snapshot that already
    /// captured it must leave the reader running until the program ends.
    pub fn resume_for_stop(&self) {
        *self.handing_over.0.lock().unwrap_or_else(|e| e.into_inner()) = Hand::Stopping;
        self.handing_over.1.notify_all();
    }

    /// The hand-over didn't happen (the next build couldn't be run): reading goes on here,
    /// and the terminal is this daemon's alone again (not passed to what it starts next).
    pub fn resume_after_handoff(&self) {
        crate::pty::set_cloexec(self.pty.master.as_raw_fd(), true);
        let mut hand = self.handing_over.0.lock().unwrap_or_else(|e| e.into_inner());
        if *hand != Hand::Stopping {
            *hand = Hand::Reading;
            self.handing_over.1.notify_all();
        }
    }
}

/// A terminal held for a hand-over ([`PtySession::hold_for_handoff`]): its program's end,
/// where it has ended untold here (told by the next build, with its code), and what tells
/// when what was taken to be typed has been written to its program (a write the next build
/// doesn't know of would be asked again and written twice, one never written lost): none
/// where it has ended.
struct Held {
    ended: Option<crate::pty::HandedEnd>,
    written: Option<mpsc::Receiver<()>>,
}

/// A retry belongs to all the writers in this snapshot. The last writer
/// to reach its marker or close its queue wakes the daemon once. The
/// snapshot holds a reference until the retry is armed, even if a writer
/// finishes as the wait expires.
#[derive(Default)]
struct AfterWrites {
    retry: Mutex<Option<Box<dyn FnOnce() + Send>>>,
}

impl Drop for AfterWrites {
    fn drop(&mut self) {
        let retry = self.retry.lock().unwrap_or_else(|e| e.into_inner()).take();
        if let Some(retry) = retry {
            retry();
        }
    }
}

/// The hand-over of `sessions`, all at once: each step for every terminal before the
/// next, each wait one for all of them, so an update is held [`HANDOFF_WRITTEN`] and
/// [`HANDOFF_READ_ON`] at most however many terminals there are. (Each terminal waited
/// its own 500 ms for what was typed to be written, one after another: forty whose
/// programs read nothing held an update 20 s.)
fn prepare_handoffs(sessions: &[&PtySession], dir: &std::path::Path, retry: impl FnOnce() + Send + 'static) -> Option<Vec<HandoffEntry>> {
    let pending = Arc::new(AfterWrites::default());
    let held: Vec<_> = sessions.iter().filter_map(|s| s.hold_for_handoff(&pending).map(|h| (*s, h))).collect();
    // (A program that reads nothing leaves the terminal's input full: not waited on past
    // the bound.)
    let by = Instant::now() + HANDOFF_WRITTEN;
    for told in held.iter().filter_map(|(_, h)| h.written.as_ref()) {
        if matches!(told.recv_timeout(by.saturating_duration_since(Instant::now())), Err(mpsc::RecvTimeoutError::Timeout)) {
            // The next build would inherit input_seen but lose the old
            // writer's queue. Keep this daemon and its readers running.
            for (session, _) in &held {
                session.resume_after_handoff();
            }
            *pending.retry.lock().unwrap_or_else(|e| e.into_inner()) = Some(Box::new(retry));
            return None;
        }
    }
    let reading_on: Vec<_> = held.iter().filter(|(s, _)| s.read_on_for_handoff()).collect();
    let by = Instant::now() + HANDOFF_READ_ON;
    for (s, _) in reading_on {
        s.held_by(by);
    }
    Some(held.into_iter().map(|(s, h)| s.handoff_entry(dir, h.ended)).collect())
}

fn broadcast(subs: &Mutex<Vec<mpsc::Sender<PtyEvent>>>, ev: PtyEvent) {
    if let Ok(mut list) = subs.lock() {
        list.retain(|tx| tx.send(ev.clone()).is_ok());
    }
}

/// A process another thread asks the forking thread to start, and where its answer goes;
/// none only wakes that thread.
type Start = Box<dyn FnOnce(&PtyManager) + Send>;
/// None has the forking thread stop serving ([`PtyManager::wake_forker`]).
type SpawnAsk = Option<Start>;

/// Whether the forking thread waits for what it is asked, and how much of it isn't done yet.
/// Every ask is sent under its lock, so that one counted here is there to be received.
#[derive(Default)]
struct Forking {
    serving: bool,
    asked: usize,
    /// The events of those who wait for it to be idle ([`PtyManager::busy`]). Each is its
    /// waiter's own, and closed as that one stops waiting.
    waiting: Vec<Weak<OwnedFd>>,
}

impl Forking {
    fn idle(&self) -> bool {
        self.serving && self.asked == 0
    }

    fn wake_if_idle(&mut self) {
        if !self.idle() {
            return;
        }
        for event in self.waiting.drain(..).filter_map(|event| event.upgrade()) {
            // SAFETY: eight bytes of ours to an event we hold.
            unsafe { libc::write(event.as_raw_fd(), 1u64.to_ne_bytes().as_ptr().cast(), 8) };
        }
    }
}

/// The forking thread's next start, kept for whoever holds this ([`PtyManager::turn`]). It
/// waits for that start, or for this to be dropped.
pub struct Turn(Option<mpsc::Sender<Start>>);

/// Where a run is made: its folder, already open, and the turn taken for it, if any. With
/// none, it is made after all the forking thread was asked before.
pub struct Place {
    pub folder: OwnedFd,
    pub turn: Option<Turn>,
}

impl From<OwnedFd> for Place {
    fn from(folder: OwnedFd) -> Self {
        Self { folder, turn: None }
    }
}

// A rejected send leaves the request here. Once accepted, a lost reply
// tells us nothing about whether the forking thread started a child.
fn checked_ask<T, E>(submit: impl FnOnce(mpsc::Sender<Checked<T>>) -> Result<(), E>) -> Checked<T> {
    let gone = || PtyError::Io(io::Error::other("the daemon isn't starting processes now"));
    let (answer, answered) = mpsc::channel();
    submit(answer).map_err(|_| LaunchFailure::NoFork(gone()))?;
    answered.recv().map_err(|_| LaunchFailure::Unknown(gone()))?
}

fn checked_launch<P, G, S>(running: Option<u32>, acquire: impl FnOnce() -> Checked<(P, G)>, register: impl FnOnce(P) -> Result<S, PtyError>) -> Checked<S> {
    if let Some(pid) = running {
        return Err(LaunchFailure::NoFork(PtyError::Running(pid)));
    }
    // Keep the count through registration, including cleanup on a late collision.
    let (pty, _untabled) = acquire()?;
    register(pty).map_err(LaunchFailure::Unknown)
}

type UntabledCount = Arc<(Mutex<usize>, Condvar)>;

/// The manager lends this identity once, before the reader starts. The directory
/// is the one requested at launch, open before the fork. That the child
/// entered it, and its exec, are not confirmed here.
pub struct LaunchIdentity<'a> {
    pty_id: &'a str,
    tree_id: &'a str,
    handle: &'a str,
    run: u64,
    cwd: &'a std::path::Path,
}

impl LaunchIdentity<'_> {
    pub fn pty_id(&self) -> &str {
        self.pty_id
    }

    pub fn tree_id(&self) -> &str {
        self.tree_id
    }

    pub fn handle(&self) -> &str {
        self.handle
    }

    pub fn run(&self) -> u64 {
        self.run
    }

    pub fn cwd(&self) -> &std::path::Path {
        self.cwd
    }
}

/// What first ended observation of this terminal. Only Exited confirms an exit.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TerminalEnd {
    /// As [`PtySession::wait_end`] gives it.
    Exited {
        code: i32,
        signal: Option<i32>,
    },
    ReaderLost,
    Replaced,
}

#[derive(Clone, Default)]
struct Lifetime(Option<Arc<dyn Fn(TerminalEnd) + Send + Sync>>);

impl Lifetime {
    fn finish(&self, end: TerminalEnd) {
        if let Some(observer) = &self.0 {
            observer(end);
        }
    }

    fn reader_done(&self, end: Option<(i32, Option<i32>)>) {
        self.finish(end.map_or(TerminalEnd::ReaderLost, |(code, signal)| TerminalEnd::Exited { code, signal }));
    }
}

/// Registry of all live PTY sessions owned by `olo-armadad`, keyed by `(tree_id, handle)`.
pub struct PtyManager {
    sessions: Mutex<HashMap<(String, String), Arc<PtySession>>>,
    /// Jobs' terminals, by their job's id: a table of the job runner's own, reached by
    /// [`Self::job_spawn`], [`Self::job_get`], [`Self::job_remove`] and [`Self::job_all`]
    /// alone. Nothing that finds an agent's terminal ([`Self::get`], [`Self::all`],
    /// [`Self::remove`], [`Self::find_owner_for_pid`]) finds one of these: no answer, message,
    /// stop or read meant for an agent reaches a job.
    jobs: Mutex<HashMap<String, Arc<PtySession>>>,
    /// The one thread that forks, once a thread has said it is
    /// ([`PtyManager::fork_on_this_thread`]); until then each thread forks what it starts.
    forker: std::sync::OnceLock<std::thread::ThreadId>,
    /// What the other threads ask the forking thread to start.
    asks: mpsc::Sender<SpawnAsk>,
    asked: Mutex<mpsc::Receiver<SpawnAsk>>,
    forking: Mutex<Forking>,
    /// How many terminals have joined (started here or adopted), and what wakes whoever
    /// sleeps until one does ([`PtyManager::wait_for_another`]): what watches the
    /// terminals has nothing to wake for while none lives.
    joined: (Mutex<u64>, Condvar),
    /// How many terminals the forking thread has started and answered that their asker
    /// hasn't put in its table yet, and what wakes whoever waits for none
    /// ([`PtyManager::wait_tabled`]): a hand-over prepared meanwhile left that terminal out,
    /// and it closed with the exec, its run hung up.
    untabled: UntabledCount,
    /// How many lines of history each terminal keeps ([`PtyManager::set_scrollback`]): the
    /// host's one choice, for every terminal started or taken up here. Its low 32 bits are
    /// the lines, its high ones how many times it has been set ([`PtySession::keep_scrollback`]).
    scrollback: AtomicU64,
    /// How many lines of history every terminal keeps: a change's number once the sweep
    /// has given it to them all ([`PtyManager::scrollback_kept`]).
    scrollback_kept: AtomicUsize,
    /// Held while a change of [`Self::scrollback`] is given to every terminal, one change at
    /// a time. It takes the tables' locks, one at a time; nothing holding a table's lock
    /// takes it.
    sweep: Mutex<()>,
    /// What a test runs between a terminal's being given the host's setting and its table's
    /// lock taken, once.
    #[cfg(test)]
    registering: Mutex<Option<Box<dyn FnOnce() + Send>>>,
    /// What a test runs with a terminal once it is in its table, the table's lock let go: as
    /// the terminal is first seen there, once.
    #[cfg(test)]
    tabled_hook: Mutex<Option<SeenTabled>>,
    /// What a test runs as a change of the host's scrollback is given to the terminals, with
    /// what a read of the host's number gets then, once.
    #[cfg(test)]
    sweeping: Mutex<Option<Sweeping>>,
}

/// What a test runs with a terminal as it is first seen in its table ([`PtyManager::seen_tabled`]).
#[cfg(test)]
type SeenTabled = Box<dyn FnOnce(&Arc<PtySession>) + Send>;

/// What a test runs as a change is given to the terminals, with what a read of the host's
/// number gets then ([`PtyManager::sweeping`]).
#[cfg(test)]
type Sweeping = Box<dyn FnOnce(usize) + Send>;

/// The lines of a setting of [`PtyManager::scrollback`].
fn lines_set(at: u64) -> usize {
    (at & u64::from(u32::MAX)) as usize
}

impl Default for PtyManager {
    fn default() -> Self {
        let (asks, asked) = mpsc::channel();
        Self {
            sessions: Mutex::new(HashMap::new()),
            jobs: Mutex::new(HashMap::new()),
            forker: std::sync::OnceLock::new(),
            asks,
            asked: Mutex::new(asked),
            forking: Mutex::default(),
            joined: (Mutex::new(0), Condvar::new()),
            untabled: Arc::new((Mutex::new(0), Condvar::new())),
            scrollback: AtomicU64::new(olo_rex_vt::DEFAULT_SCROLLBACK_LINES as u64),
            scrollback_kept: AtomicUsize::new(olo_rex_vt::DEFAULT_SCROLLBACK_LINES),
            sweep: Mutex::new(()),
            #[cfg(test)]
            registering: Mutex::new(None),
            #[cfg(test)]
            tabled_hook: Mutex::new(None),
            #[cfg(test)]
            sweeping: Mutex::new(None),
        }
    }
}

/// A terminal the forking thread started for another, counted in
/// [`PtyManager::untabled`] till this is dropped: once its asker has put it in its table, or
/// given it up.
struct Untabled(UntabledCount);

impl Drop for Untabled {
    fn drop(&mut self) {
        let (count, tabled) = &*self.0;
        let mut n = count.lock().unwrap_or_else(|e| e.into_inner());
        *n = n.saturating_sub(1);
        if *n == 0 {
            tabled.notify_all();
        }
    }
}

impl PtyManager {
    pub fn new() -> Self {
        Self::default()
    }

    /// How many lines of history the host's newest setting keeps: what a terminal started or
    /// taken up here is made with. What a read of the host gets is [`Self::scrollback_kept`].
    pub fn scrollback(&self) -> usize {
        lines_set(self.scrollback.load(Ordering::Acquire))
    }

    /// Every terminal, those running now and those started or taken up after, keeps
    /// `lines` lines of history: fewer than one holds, and its oldest go at once. A terminal
    /// going in its table meanwhile is given it before it goes there
    /// ([`Self::keeping_newest`]) where this sweep doesn't find it. A read of the host's
    /// number gets it once every terminal keeps it ([`Self::scrollback_kept`]).
    pub fn set_scrollback(&self, lines: usize) {
        let _one = self.sweep.lock().unwrap_or_else(|e| e.into_inner());
        let set = (self.scrollback.load(Ordering::Acquire) >> 32) + 1;
        let at = set << 32 | u64::from(u32::try_from(lines).unwrap_or(u32::MAX));
        self.scrollback.store(at, Ordering::Release);
        #[cfg(test)]
        self.sweeping();
        let agents: Vec<Arc<PtySession>> = self.sessions.lock().unwrap_or_else(|e| e.into_inner()).values().cloned().collect();
        for sess in agents.iter().chain(&self.job_all()) {
            sess.keep_scrollback(at);
        }
        self.scrollback_kept.store(lines_set(at), Ordering::Release);
    }

    /// How many lines of history every terminal keeps: the number of the last change once it
    /// has been given to them all, what a read of the host gets. (Read as the change began,
    /// it was a number that the terminals still to come in the sweep didn't keep.)
    pub fn scrollback_kept(&self) -> usize {
        self.scrollback_kept.load(Ordering::Acquire)
    }

    /// The host's setting, as a registration reads it ([`Self::keeping_newest`]).
    fn tabled(&self) -> u64 {
        self.scrollback.load(Ordering::Acquire)
    }

    /// The lock `lock` takes of a terminal's table, taken once `sess` keeps the host's newest
    /// setting of its scrollback: given it before the lock (no terminal's lock is taken under
    /// a table's), and again where a change stored another meanwhile. Put in its table under
    /// that lock, the terminal is found there by the sweep of any change after, and is never
    /// found there on an older setting. (Given it only before, it missed a change made
    /// between then and its going in, whose sweep didn't find it, and kept the older number
    /// for good.)
    fn keeping_newest<G>(&self, sess: &PtySession, lock: impl Fn() -> G) -> G {
        loop {
            let at = self.tabled();
            sess.keep_scrollback(at);
            #[cfg(test)]
            self.registering();
            let table = lock();
            if self.tabled() == at {
                return table;
            }
        }
    }

    /// What a test runs between a terminal's making and its going in its table.
    #[cfg(test)]
    fn registering(&self) {
        let run = self.registering.lock().unwrap_or_else(|e| e.into_inner()).take();
        if let Some(run) = run {
            run();
        }
    }

    /// What a test runs as a change is given to the terminals ([`Self::set_scrollback`]).
    #[cfg(test)]
    fn sweeping(&self) {
        let run = self.sweeping.lock().unwrap_or_else(|e| e.into_inner()).take();
        if let Some(run) = run {
            run(self.scrollback_kept());
        }
    }

    /// What a test runs with `sess`, in its table now and its lock let go.
    #[cfg(test)]
    fn seen_tabled(&self, sess: &Arc<PtySession>) {
        let run = self.tabled_hook.lock().unwrap_or_else(|e| e.into_inner()).take();
        if let Some(run) = run {
            run(sess);
        }
    }

    /// From now on every process this manager starts is forked by the calling thread, which
    /// serves the other threads' asks in [`PtyManager::serve_spawns`]. For the daemon's main
    /// thread. A run's init ends it as its parent ends (`PR_SET_PDEATHSIG`), which goes by
    /// the *thread* that forked, not by its process: an agent forked by the thread serving
    /// one client was killed as that client went away (six of eight shells started with `oa
    /// start`, 2026-12-04, when bwrap's `--die-with-parent` did it), and one that outlived it
    /// only by luck. The main thread lasts as
    /// long as the daemon and is the one that re-executes for an update, so what it forked
    /// is still its own afterwards.
    pub fn fork_on_this_thread(&self) {
        let _ = self.forker.set(std::thread::current().id());
    }

    /// Forks what other threads ask to be started, on the calling thread, until it is woken
    /// ([`PtyManager::wake_forker`]); asleep in between.
    pub fn serve_spawns(&self) {
        self.serve(|asked| asked.recv().ok());
    }

    fn serve(&self, next: impl Fn(&mpsc::Receiver<SpawnAsk>) -> Option<SpawnAsk>) {
        let asked = self.asked.lock().unwrap_or_else(|e| e.into_inner());
        let mut forking = self.forking();
        forking.serving = true;
        forking.wake_if_idle();
        drop(forking);
        loop {
            let came = next(&asked);
            let (counted, start) = (came.is_some(), came.flatten());
            let more = start.is_some();
            if let Some(start) = start {
                start(self);
            }
            let mut forking = self.forking();
            forking.asked -= usize::from(counted);
            // (Its time over, what was asked just then is done still: a turn can have been
            // taken of it.)
            if !more && (counted || forking.asked == 0) {
                forking.serving = false;
                return;
            }
            forking.wake_if_idle();
        }
    }

    fn forking(&self) -> olo_sync::MutexGuard<'_, Forking> {
        self.forking.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn ask(&self, ask: SpawnAsk) -> Result<(), mpsc::SendError<SpawnAsk>> {
        let mut forking = self.forking();
        self.asks.send(ask)?;
        forking.asked += 1;
        Ok(())
    }

    fn forks_elsewhere(&self) -> bool {
        self.forker.get().is_some_and(|forker| *forker != std::thread::current().id())
    }

    /// How much the forking thread was asked for and hasn't done yet, and how many wait for it
    /// to be idle. (For a test to see that a start has come to it, or has gone.)
    pub fn asked_for(&self) -> usize {
        let forking = self.forking();
        forking.asked + forking.waiting.iter().filter(|event| event.strong_count() > 0).count()
    }

    /// The forking thread's next start, where it has nothing else to do. It waits for that
    /// start from here on, so its holder does nothing slow before it. None: it is busy.
    pub fn turn(&self) -> Option<Turn> {
        if !self.forks_elsewhere() {
            return Some(Turn(None));
        }
        let mut forking = self.forking();
        if !forking.idle() {
            return None;
        }
        let (give, given) = mpsc::channel::<Start>();
        let turn = move |manager: &PtyManager| {
            if let Ok(start) = given.recv() {
                start(manager);
            }
        };
        self.asks.send(Some(Box::new(turn))).ok()?;
        forking.asked += 1;
        Some(Turn(Some(give)))
    }

    /// Where the forking thread is busy, an event to wait on, which can be read once that
    /// thread is idle. It can be held long by one process it makes: a job's, whose folder
    /// doesn't answer. Whoever stops waiting drops the event, and nothing of it is left.
    pub fn busy(&self) -> io::Result<Option<Arc<OwnedFd>>> {
        if !self.forks_elsewhere() {
            return Ok(None);
        }
        let mut forking = self.forking();
        if forking.idle() {
            return Ok(None);
        }
        // SAFETY: eventfd takes a count and flags, and gives a new descriptor or -1.
        let event = unsafe { libc::eventfd(0, libc::EFD_CLOEXEC | libc::EFD_NONBLOCK) };
        if event < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: a fresh descriptor, owned from here.
        let event = Arc::new(unsafe { OwnedFd::from_raw_fd(event) });
        forking.waiting.retain(|event| event.strong_count() > 0);
        forking.waiting.push(Arc::downgrade(&event));
        Ok(Some(event))
    }

    // Send the guard with the terminal. Even a successful send can go unread.
    fn answer_checked<T>(&self, answer: mpsc::Sender<Checked<(T, Untabled)>>, spawned: Checked<T>) {
        let reply = spawned.map(|pty| {
            *self.untabled.0.lock().unwrap_or_else(|e| e.into_inner()) += 1;
            (pty, Untabled(self.untabled.clone()))
        });
        let _ = answer.send(reply);
    }

    /// Waits, `within` at most, till each terminal the forking thread started is in its
    /// table (an agent's, or a job's): before a hand-over is prepared, on the forking thread,
    /// which starts nothing meanwhile. False where one still wasn't.
    pub fn wait_tabled(&self, within: std::time::Duration) -> bool {
        let (count, tabled) = &*self.untabled;
        let n = count.lock().unwrap_or_else(|e| e.into_inner());
        let (n, _) = tabled.wait_timeout_while(n, within, |n| *n > 0).unwrap_or_else(|e| e.into_inner());
        *n == 0
    }

    /// [`PtyManager::serve_spawns`] for `within` at most: while the daemon waits to hand
    /// itself over, what it has in service may start an agent.
    pub fn serve_spawns_within(&self, within: std::time::Duration) {
        let by = std::time::Instant::now() + within;
        self.serve(|asked| asked.recv_timeout(by.saturating_duration_since(std::time::Instant::now())).ok());
    }

    /// Has [`PtyManager::serve_spawns`] return, once it has forked what was asked before.
    pub fn wake_forker(&self) {
        let _ = self.ask(None);
    }

    /// Starts a run of `tree_id`/`handle`. Refused where one of it is running: the
    /// registry holds one run of each, and one put in over another left that one going,
    /// unknown to the daemon (2026-12-08).
    pub fn spawn(&self, tree_id: String, handle: String, cfg: &PtySpawnConfig, on_event: Option<mpsc::Sender<PtyEvent>>) -> Result<Arc<PtySession>, PtyError> {
        self.spawn_in(tree_id, handle, cfg, open_folder(&cfg.cwd)?, on_event)
    }

    /// [`Self::spawn`] in `folder`, `cfg`'s own already open ([`open_folder`]) and not opened
    /// again: for a caller that holds a lock other starts wait for, which a folder that doesn't
    /// answer would keep held. (With a turn of the forking thread's, where it has one.)
    pub fn spawn_in(&self, tree_id: String, handle: String, cfg: &PtySpawnConfig, place: impl Into<Place>, on_event: Option<mpsc::Sender<PtyEvent>>) -> Result<Arc<PtySession>, PtyError> {
        let key = (tree_id, handle);
        checked_launch(self.running(&key), || self.start_checked(cfg, place), |pty| self.register(key, cfg, on_event, pty, new_id(), Lifetime::default())).map_err(LaunchFailure::into_error)
    }

    /// Start a numbered run in `place`, whose folder is `cfg`'s own, already open
    /// ([`Self::spawn_in`]). Call `record` on the requesting thread after
    /// acquisition, before the reader can start. Only its returned observer
    /// stays with the terminal. It must only invalidate the binding, without
    /// waiting or calling back into the manager. The reader may hold the
    /// handoff lock. Removal is reported after releasing the registry lock.
    pub fn spawn_recorded<F>(
        &self,
        tree_id: String,
        handle: String,
        cfg: &PtySpawnConfig,
        place: impl Into<Place>,
        on_event: Option<mpsc::Sender<PtyEvent>>,
        record: impl FnOnce(LaunchIdentity<'_>) -> F,
    ) -> Result<Arc<PtySession>, LaunchFailure>
    where
        F: Fn(TerminalEnd) + Send + Sync + 'static,
    {
        self.launch((tree_id, handle), cfg, || self.start_checked(cfg, place), record, |key, pty, id, lifetime| self.register(key, cfg, on_event, pty, id, lifetime))
    }

    fn running(&self, key: &(String, String)) -> Option<u32> {
        self.sessions.lock().unwrap().get(key).filter(|s| s.is_alive()).map(|s| s.pid)
    }

    fn launch<P, G, S, F>(
        &self,
        key: (String, String),
        cfg: &PtySpawnConfig,
        acquire: impl FnOnce() -> Checked<(P, G)>,
        record: impl FnOnce(LaunchIdentity<'_>) -> F,
        install: impl FnOnce((String, String), P, String, Lifetime) -> Result<S, PtyError>,
    ) -> Checked<S>
    where
        F: Fn(TerminalEnd) + Send + Sync + 'static,
    {
        if cfg.run == 0 {
            return Err(LaunchFailure::NoFork(PtyError::Io(io::Error::new(io::ErrorKind::InvalidInput, "a recorded terminal needs a run number"))));
        }
        checked_launch(self.running(&key), acquire, |pty| {
            let id = new_id();
            let observer = record(LaunchIdentity { pty_id: &id, tree_id: &key.0, handle: &key.1, run: cfg.run, cwd: &cfg.cwd });
            let first = std::sync::Once::new();
            let lifetime = Lifetime(Some(Arc::new(move |end| first.call_once(|| observer(end)))));
            install(key, pty, id, lifetime)
        })
    }

    fn register(&self, key: (String, String), cfg: &PtySpawnConfig, on_event: Option<mpsc::Sender<PtyEvent>>, pty: SpawnedPty, id: String, lifetime: Lifetime) -> Result<Arc<PtySession>, PtyError> {
        let sess = PtySession::from_spawned(
            id,
            cfg.run,
            cfg.personal,
            key.0.clone(),
            key.1.clone(),
            Arc::new(pty),
            cfg.cols,
            cfg.rows,
            Some((8, 16)),
            (None, 0),
            on_event,
            None,
            None,
            lifetime.clone(),
            self.scrollback(),
        )
        .inspect_err(|_| lifetime.reader_done(None))?;
        let mut sessions = self.keeping_newest(&sess, || self.sessions.lock().unwrap());
        // (One started meanwhile: this one ended whole, its group with it, not kept.)
        if let Some(running) = sessions.get(&key).filter(|s| s.is_alive()) {
            let pid = running.pid;
            drop(sessions);
            lifetime.finish(TerminalEnd::Replaced);
            sess.pty.signal(libc::SIGKILL);
            return Err(PtyError::Running(pid));
        }
        let old = sessions.insert(key, sess.clone());
        drop(sessions);
        #[cfg(test)]
        self.seen_tabled(&sess);
        if let Some(old) = old {
            old.lifetime.finish(TerminalEnd::Replaced);
        }
        self.wake_watchers();
        Ok(sess)
    }

    /// `cfg` started, by the forking thread where one has said it is: counted as not in its
    /// table till what is returned with it is dropped ([`Self::wait_tabled`]).
    fn started_by_forker(&self, cfg: &PtySpawnConfig) -> Result<(SpawnedPty, Option<Untabled>), PtyError> {
        self.start_checked(cfg, open_folder(&cfg.cwd)?).map_err(LaunchFailure::into_error)
    }

    fn start_checked(&self, cfg: &PtySpawnConfig, place: impl Into<Place>) -> Checked<(SpawnedPty, Option<Untabled>)> {
        let Place { folder, turn } = place.into();
        if !self.forks_elsewhere() {
            return SpawnedPty::spawn_in(cfg, folder).map(|pty| (pty, None));
        }
        let cfg = cfg.clone();
        let (pty, guard) = checked_ask(|answer| {
            let start: Start = Box::new(move |manager| manager.answer_checked(answer, SpawnedPty::spawn_in(&cfg, folder)));
            match turn.and_then(|turn| turn.0) {
                Some(turn) => turn.send(start).map_err(drop),
                None => self.ask(Some(start)).map_err(drop),
            }
        })?;
        Ok((pty, Some(guard)))
    }

    /// Start an agent's job without a terminal on the same thread as
    /// its agent. The init's parent-death signal follows that thread
    /// across exec. The job runner owns its start gate and waits for it.
    pub fn spawn_job_command(&self, mut cmd: std::process::Command) -> io::Result<std::process::Child> {
        if !self.forks_elsewhere() {
            return cmd.spawn();
        }
        let gone = || io::Error::other("the daemon isn't starting processes now");
        let (answer, answered) = mpsc::channel();
        self.ask(Some(Box::new(move |_| {
            let _ = answer.send(cmd.spawn());
        }))).map_err(|_| gone())?;
        answered.recv().map_err(|_| gone())?
    }

    /// Job `job_id` of `tree_id` started on a terminal of its own (`crate::job`), by the
    /// forking thread as every run is (its init ends with the daemon's main thread, and
    /// outlives an update): its terminal, `job:ID` ([`crate::job::job_handle`]), in the
    /// jobs' table alone. Refused where one of it runs.
    pub fn job_spawn(&self, job_id: &str, tree_id: String, cfg: &PtySpawnConfig, on_event: Option<mpsc::Sender<PtyEvent>>) -> Result<Arc<PtySession>, PtyError> {
        if let Some(running) = self.job_get(job_id).filter(|s| s.is_alive()) {
            return Err(PtyError::Running(running.pid));
        }
        // (Counted as not in the table till this returns: `wait_tabled`.)
        let (pty, _untabled) = self.started_by_forker(cfg)?;
        let sess = PtySession::from_spawned(
            new_id(),
            cfg.run,
            false,
            tree_id,
            crate::job::job_handle(job_id),
            Arc::new(pty),
            cfg.cols,
            cfg.rows,
            Some((8, 16)),
            (None, 0),
            on_event,
            None,
            cfg.job.clone(),
            Lifetime::default(),
            self.scrollback(),
        )?;
        self.table_job(job_id, &sess);
        Ok(sess)
    }

    /// Job `job_id`'s terminal, while the job runner has it.
    pub fn job_get(&self, job_id: &str) -> Option<Arc<PtySession>> {
        self.jobs.lock().unwrap_or_else(|e| e.into_inner()).get(job_id).cloned()
    }

    /// Job `job_id`'s terminal `pty_id` taken out of the table (its job has ended).
    pub fn job_remove(&self, job_id: &str, pty_id: &str) -> Option<Arc<PtySession>> {
        let mut jobs = self.jobs.lock().unwrap_or_else(|e| e.into_inner());
        if jobs.get(job_id).is_some_and(|s| s.pty_id == pty_id) { jobs.remove(job_id) } else { None }
    }

    /// Every job's terminal.
    pub fn job_all(&self) -> Vec<Arc<PtySession>> {
        self.jobs.lock().unwrap_or_else(|e| e.into_inner()).values().cloned().collect()
    }

    /// The jobs' hand-over prepared didn't happen: their terminals read on here.
    pub fn resume_jobs_after_handoff(&self, entries: &[JobHandoff]) {
        for job in entries {
            if let Some(file) = &job.entry.screen {
                let _ = std::fs::remove_file(file);
            }
            if let Some(sess) = self.job_get(&job.job_id) {
                sess.resume_after_handoff();
            }
        }
    }

    /// A job's terminal handed over by the build before (`job`), taken up into the jobs'
    /// table with its own (`term`).
    ///
    /// # Safety
    /// `job.entry.master_fd` must be a valid PTY master descriptor inherited from that build.
    pub unsafe fn adopt_job(&self, job: &JobHandoff, term: Arc<JobTerm>, on_event: Option<mpsc::Sender<PtyEvent>>) -> Result<Arc<PtySession>, PtyError> {
        let sess = unsafe { PtySession::adopt(&job.entry, on_event, Some(term), self.scrollback()) }?;
        self.table_job(&job.job_id, &sess);
        Ok(sess)
    }

    /// `sess`, job `job_id`'s terminal, put in the jobs' table once it keeps the host's newest
    /// setting of its scrollback ([`Self::keeping_newest`]).
    fn table_job(&self, job_id: &str, sess: &Arc<PtySession>) {
        self.keeping_newest(sess, || self.jobs.lock().unwrap_or_else(|e| e.into_inner())).insert(job_id.to_owned(), sess.clone());
        #[cfg(test)]
        self.seen_tabled(sess);
    }

    pub fn get(&self, tree_id: &str, handle: &str) -> Option<Arc<PtySession>> {
        self.sessions.lock().unwrap().get(&(tree_id.to_owned(), handle.to_owned())).cloned()
    }

    /// Keep this terminal live and registered for the operation without
    /// holding the registry while a database write runs. The operation
    /// must not remove this terminal or ask for its exit code.
    pub fn with_current_live<T>(&self, tree_id: &str, handle: &str, pty_id: &str, f: impl FnOnce() -> T) -> Option<T> {
        let key = (tree_id.to_owned(), handle.to_owned());
        let session = self.sessions.lock().unwrap().get(&key).filter(|session| session.pty_id == pty_id)?.clone();
        let _not_ended = session.exit_code.lock().unwrap_or_else(|e| e.into_inner());
        let current = self.sessions.lock().unwrap().get(&key).is_some_and(|now| Arc::ptr_eq(now, &session));
        (current && session.is_alive()).then(f)
    }

    pub fn remove(&self, tree_id: &str, handle: &str) -> Option<Arc<PtySession>> {
        self.detach(tree_id, handle, None)
    }

    /// [`Self::remove`] of the terminal `pty_id` only: not one started since in its place.
    pub fn remove_this(&self, tree_id: &str, handle: &str, pty_id: &str) -> Option<Arc<PtySession>> {
        self.detach(tree_id, handle, Some(pty_id))
    }

    fn detach(&self, tree_id: &str, handle: &str, pty_id: Option<&str>) -> Option<Arc<PtySession>> {
        let session = self.replace_session((tree_id.to_owned(), handle.to_owned()), pty_id, None)?;
        session.lifetime.finish(TerminalEnd::Replaced);
        Some(session)
    }

    /// A failed retry can replace the old terminal and then lose its own
    /// slot when its start cannot be saved. The caller holds that agent's
    /// run and has verified that its saved start still names the old run.
    pub fn restore_pending_exit(&self, previous: &Arc<PtySession>) -> bool {
        if previous.is_alive() || !previous.end_claimed() || previous.personal || previous.job.is_some() {
            return false;
        }
        let key = (previous.tree_id.clone(), previous.handle.clone());
        let mut sessions = self.keeping_newest(previous, || self.sessions.lock().unwrap_or_else(|e| e.into_inner()));
        let std::collections::hash_map::Entry::Vacant(slot) = sessions.entry(key) else { return false };
        slot.insert(Arc::clone(previous));
        true
    }

    /// A new launch refuses a live predecessor. Removal and adoption
    /// can replace one, so they take the same exit lock as `with_current_live`.
    /// Always wait outside the table and recheck the entry afterwards.
    fn replace_session(&self, key: (String, String), pty_id: Option<&str>, replacement: Option<&Arc<PtySession>>) -> Option<Arc<PtySession>> {
        let table = || self.sessions.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            let old = table().get(&key).cloned();
            if let Some(id) = pty_id
                && old.as_ref()?.pty_id != id
            {
                return None;
            }
            let _held = old.as_ref().map(|session| session.exit_code.lock().unwrap_or_else(|e| e.into_inner()));
            let mut sessions = match replacement {
                Some(next) => self.keeping_newest(next, table),
                None => table(),
            };
            if sessions.get(&key).map(Arc::as_ptr) != old.as_ref().map(Arc::as_ptr) {
                continue;
            }
            return match replacement {
                Some(next) => sessions.insert(key, Arc::clone(next)),
                None => sessions.remove(&key),
            };
        }
    }

    /// How many terminals have joined so far: read before looking at them, and given to
    /// [`PtyManager::wait_for_another`], so that one that joins meanwhile isn't slept through.
    pub fn joined(&self) -> u64 {
        *self.joined.0.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Sleeps until a terminal has joined that hadn't when `seen` was read
    /// ([`PtyManager::joined`]), or [`PtyManager::wake_watchers`] is called.
    pub fn wait_for_another(&self, seen: u64) {
        let mut joined = self.joined.0.lock().unwrap_or_else(|e| e.into_inner());
        while *joined == seen {
            joined = self.joined.1.wait(joined).unwrap_or_else(|e| e.into_inner());
        }
    }

    /// Wakes whoever sleeps in [`PtyManager::wait_for_another`]: a terminal joined, or
    /// they are to look again for a reason of the caller's (it is going away).
    pub fn wake_watchers(&self) {
        *self.joined.0.lock().unwrap_or_else(|e| e.into_inner()) += 1;
        self.joined.1.notify_all();
    }

    pub fn all(&self) -> Vec<Arc<PtySession>> {
        self.sessions.lock().unwrap_or_else(|e| e.into_inner()).values().cloned().collect()
    }

    /// Identify which live managed agent owns `peer_pid` by walking Linux `/proc/<pid>/stat`
    /// ancestor PIDs, process groups, and session IDs (kernel-backed, immune to env-var spoofing).
    pub fn find_owner_for_pid(&self, peer_pid: u32) -> Option<(String, String)> {
        if peer_pid == 0 {
            return None;
        }
        let sessions = self.all();
        if sessions.is_empty() {
            return None;
        }
        let mut by_pid: HashMap<u32, (String, String)> = HashMap::with_capacity(sessions.len());
        for s in &sessions {
            if s.is_alive() {
                by_pid.insert(s.pid, (s.tree_id.clone(), s.handle.clone()));
            }
        }
        if by_pid.is_empty() {
            return None;
        }
        let mut cur = peer_pid;
        for _ in 0..48 {
            if let Some(owner) = by_pid.get(&cur) {
                return Some(owner.clone());
            }
            let Some((ppid, pgrp, sid)) = read_proc_lineage(cur) else { break };
            if let Some(owner) = by_pid.get(&pgrp).or_else(|| by_pid.get(&sid)) {
                return Some(owner.clone());
            }
            if ppid <= 1 || ppid == cur {
                break;
            }
            cur = ppid;
        }
        None
    }

    pub fn prepare_all_handoffs(&self, dir: &std::path::Path) -> Vec<HandoffEntry> {
        self.prepare_handoffs_with_jobs(dir, false).0
    }

    /// [`Self::prepare_all_handoffs`], and with `jobs` every running job's terminal too, as an
    /// agent's (its held output written first), all of them within the one bound. (Each
    /// job's prepared after the agents', on its own, held an update the bound again for each.)
    pub fn prepare_handoffs_with_jobs(&self, dir: &std::path::Path, jobs: bool) -> (Vec<HandoffEntry>, Vec<JobHandoff>) {
        self.handoff_sessions(jobs).prepare(dir)
    }

    /// Add only the personal shells the watcher kept after reporting
    /// their failed starts. Keep up to 64 recent screens within 64 MiB
    /// in all. Their snapshots have no path on disk. Keep the returned
    /// descriptors open through exec or drop them on failure.
    #[must_use]
    pub fn prepare_failed_terminals(&self, entries: &mut Vec<HandoffEntry>) -> Vec<std::fs::File> {
        self.handoff_sessions(false).prepare_failed_terminals(entries)
    }

    /// Hold the exact terminals that supplied the plan until exec or undo.
    pub fn handoff_sessions(&self, jobs: bool) -> HandoffSessions {
        // (Every agent's terminal: one whose program has ended and whose end isn't told
        // here is handed over with its code, for the next build to tell.)
        let agents: Vec<Arc<PtySession>> = self.sessions.lock().unwrap().values().cloned().collect();
        let held: Vec<(String, Arc<PtySession>)> = match jobs {
            true => self.jobs.lock().unwrap_or_else(|e| e.into_inner()).iter().filter(|(_, s)| s.is_alive()).map(|(id, s)| (id.clone(), s.clone())).collect(),
            false => Vec::new(),
        };
        HandoffSessions { agents, jobs: held }
    }
}

/// A Stop can remove an entry from the live table during the update.
/// Retain its master and resume that same reader if the plan is canceled.
pub struct HandoffSessions {
    agents: Vec<Arc<PtySession>>,
    jobs: Vec<(String, Arc<PtySession>)>,
}

impl HandoffSessions {
    /// For callers without a reload loop. A writer still busy at the
    /// deadline resumes the terminals and leaves no entries.
    pub fn prepare(&self, dir: &std::path::Path) -> (Vec<HandoffEntry>, Vec<JobHandoff>) {
        self.prepare_or_retry(dir, || {}).unwrap_or_default()
    }

    /// Prepare one complete handoff. If input is still queued, resume the
    /// original terminals and return None. Ask for a fresh snapshot with
    /// `retry` once every writer has reached its marker or ended.
    pub fn prepare_or_retry(&self, dir: &std::path::Path, retry: impl FnOnce() + Send + 'static) -> Option<(Vec<HandoffEntry>, Vec<JobHandoff>)> {
        let (agents, held) = (&self.agents, &self.jobs);
        let all: Vec<&PtySession> = agents.iter().chain(held.iter().map(|(_, s)| s)).map(|s| &**s).collect();
        // (Each entry its terminal's by its id: a terminal whose end is told here gives none,
        // so the entries are not one a terminal, in order.)
        let job_of: HashMap<&str, &str> = held.iter().map(|(job_id, s)| (s.pty_id.as_str(), job_id.as_str())).collect();
        let (mut entries, mut handed) = (Vec::new(), Vec::new());
        for entry in prepare_handoffs(&all, dir, retry)? {
            match job_of.get(entry.pty_id.as_str()) {
                Some(job_id) => handed.push(JobHandoff { job_id: (*job_id).to_owned(), entry }),
                None => entries.push(entry),
            }
        }
        Some((entries, handed))
    }

    #[must_use]
    pub fn prepare_failed_terminals(&self, entries: &mut Vec<HandoffEntry>) -> Vec<std::fs::File> {
        use crate::pty::{HandedEnd, KeptScreen};
        let mut room = KeptScreen::MAX;
        let mut files = Vec::new();
        let mut sessions: Vec<_> = self.agents.iter().filter(|s| s.kept_failure.get().is_some()).collect();
        sessions.sort_unstable_by_key(|s| std::cmp::Reverse(s.pty.started_ns));
        for s in sessions.into_iter().take(64) {
            let Some(agent_id) = s.kept_failure.get() else { continue };
            if room == 0 {
                break;
            }
            if entries.iter().any(|e| e.pty_id == s.pty_id) {
                continue;
            }
            let (Some(code), Some(lived)) = (s.exit_code(), s.lived()) else { continue };
            let Ok(shot) = s.snapshot(Duration::ZERO) else { continue };
            if shot.bytes.len() > room {
                continue;
            }
            let Ok((kept, file)) = KeptScreen::save(agent_id, &shot.bytes) else { continue };
            room -= shot.bytes.len();
            files.push(file);
            entries.push(HandoffEntry {
                pty_id: s.pty_id.clone(),
                tree_id: s.tree_id.clone(),
                handle: s.handle.clone(),
                master_fd: s.pty.prepare_for_exec(),
                pid: s.pid,
                cols: shot.cols,
                rows: shot.rows,
                screen: None,
                input_seen: Vec::new(),
                run: s.run,
                personal: true,
                started_ns: s.pty.started_ns.unwrap_or(0),
                seq: shot.seq,
                ended: Some(HandedEnd { code, lived_ns: Some(lived.as_nanos() as u64) }),
                kept: Some(kept),
            });
        }
        files
    }

    pub fn resume(&self, entries: &[HandoffEntry], jobs: &[JobHandoff]) {
        for entry in entries.iter().chain(jobs.iter().map(|job| &job.entry)) {
            if let Some(path) = &entry.screen {
                let _ = std::fs::remove_file(path);
            }
        }
        for session in self.agents.iter().chain(self.jobs.iter().map(|(_, session)| session)) {
            session.resume_after_handoff();
        }
    }
}

impl PtyManager {
    /// The hand-over prepared didn't happen: every terminal reads on here, and the screens
    /// saved for the next build are removed.
    pub fn resume_after_handoff(&self, entries: &[HandoffEntry]) {
        for entry in entries {
            if let Some(file) = &entry.screen {
                let _ = std::fs::remove_file(file);
            }
            if let Some(sess) = self.get(&entry.tree_id, &entry.handle) {
                sess.resume_after_handoff();
            }
        }
    }

    /// Adopt inherited PTYs after a `SIGURG` hot-upgrade.
    ///
    /// # Safety
    /// Each entry must meet the requirements of [`PtySession::adopt`].
    pub unsafe fn adopt_all(&self, entries: &[HandoffEntry], on_event: Option<mpsc::Sender<PtyEvent>>) -> usize {
        // SAFETY: the caller supplies the inherited descriptors.
        unsafe { self.adopt_verified(entries, on_event, |_| false) }
    }

    /// Only restore an already announced shell to its original record.
    ///
    /// # Safety
    /// Each entry must meet the requirements of [`PtySession::adopt`].
    pub unsafe fn adopt_verified(&self, entries: &[HandoffEntry], on_event: Option<mpsc::Sender<PtyEvent>>, keep: impl Fn(&HandoffEntry) -> bool) -> usize {
        let mut count = 0;
        for e in entries {
            if let Ok(sess) = unsafe { PtySession::adopt(e, on_event.clone(), None, self.scrollback()) } {
                if e.kept.is_some() && (!keep(e) || self.get(&e.tree_id, &e.handle).is_some()) {
                    continue;
                }
                let key = (e.tree_id.clone(), e.handle.clone());
                let old = self.replace_session(key, None, Some(&sess));
                #[cfg(test)]
                self.seen_tabled(&sess);
                if let Some(old) = old {
                    old.lifetime.finish(TerminalEnd::Replaced);
                }
                count += 1;
            }
        }
        if count > 0 {
            self.wake_watchers();
        }
        count
    }
}

/// Read `(ppid, pgrp, session_id)` from `/proc/<pid>/stat` on Linux.
fn read_proc_lineage(pid: u32) -> Option<(u32, u32, u32)> {
    let stat = std::fs::read(format!("/proc/{pid}/stat")).ok()?;
    let (_, mut fields) = crate::tree::stat_fields(&stat)?;
    let ppid = fields.nth(1)?.parse().ok()?;
    let pgrp = fields.next()?.parse().ok()?;
    let sid = fields.next()?.parse().ok()?;
    Some((ppid, pgrp, sid))
}

#[cfg(test)]
#[path = "../../armada-proto/tests/scratch/mod.rs"]
mod scratch;

#[cfg(test)]
mod launch_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use olo_rex_vt::FormatKind;
    use std::collections::BTreeMap;
    use std::path::PathBuf;

    #[test]
    fn pty_preserves_ordered_input_may_gain_privileges_and_encodes_snapshot() {
        let mgr = PtyManager::new();
        let cfg = PtySpawnConfig {
            argv: vec!["/bin/sh".into(), "-c".into(), "grep NoNewPrivs /proc/self/status; cat".into()],
            cwd: PathBuf::from("/var/tmp"),
            cols: 100,
            rows: 30,
            env: BTreeMap::new(),
            env_strip: Vec::new(),
            allow_token_pool: false,
            init: None,
            supervise: None,
            run: 0,
            personal: false,
            inherit: Default::default(),
            job: None,
            gate: None,
        };
        let sess = mgr.spawn("t1".into(), "w1".into(), &cfg, None).expect("spawn pty");
        // Send 20 sequential chunks back-to-back to verify strict ordering.
        for i in 0..20 {
            sess.write_input(format!("L{i:02}\n").into_bytes()).unwrap();
        }
        std::thread::sleep(Duration::from_millis(250));
        let text = sess.plain_text(100);
        // (A run may gain privileges as the daemon may: no `PR_SET_NO_NEW_PRIVS` of its own,
        // which kept `sudo` from an agent the host's account lets have it.)
        let ours = std::fs::read_to_string("/proc/self/status").unwrap().lines().find(|l| l.starts_with("NoNewPrivs:")).map(|l| l.split_whitespace().last().unwrap_or_default().to_owned()).unwrap();
        assert!(text.lines().any(|l| l.trim_start().starts_with("NoNewPrivs:") && l.trim_end().ends_with(&ours)), "expected NoNewPrivs {ours}, as the daemon's, in the run, got:\n{text}");
        let idx0 = text.find("L00").expect("L00 missing");
        let idx19 = text.find("L19").expect("L19 missing");
        assert!(idx0 < idx19, "expected ordered output, got:\n{text}");

        let snap = sess.snapshot(SNAPSHOT_WAIT).expect("snapshot");
        assert!(!snap.bytes.is_empty());
        assert_eq!((snap.cols, snap.rows), (100, 30));

        let (proc_snap, stats) = sess.sample_resources(&ProcTable::read());
        assert!(proc_snap.alive);
        assert!(stats.proc_count >= 1);

        sess.terminate(Duration::from_millis(300));
        assert!(!sess.is_alive());
    }

    /// A job's terminal is in the job runner's table alone: nothing that finds an agent's
    /// terminal finds it (by its tree and handle, among them all, or by a process of it), so
    /// nothing built for an agent (Auto Approve, the typist, a stop of a project's agents, the
    /// screen's reader) reaches a job.
    #[test]
    fn a_jobs_terminal_is_found_by_nothing_that_finds_an_agents() {
        let mgr = PtyManager::new();
        let cfg = PtySpawnConfig {
            argv: vec!["/bin/sh".into(), "-c".into(), "sleep 30".into()],
            cwd: PathBuf::from("/var/tmp"),
            cols: 80,
            rows: 24,
            env: BTreeMap::new(),
            env_strip: Vec::new(),
            allow_token_pool: false,
            init: None,
            supervise: None,
            run: 0,
            personal: false,
            inherit: Default::default(),
            job: None,
            gate: None,
        };
        let sess = mgr.job_spawn("j1", "t1".into(), &cfg, None).expect("the job's terminal starts");
        let found = (mgr.get("t1", &crate::job::job_handle("j1")).is_some(), mgr.all().len(), mgr.find_owner_for_pid(sess.pid));
        sess.terminate(Duration::from_millis(300));
        assert_eq!(found, (false, 0, None), "an agent's lookup found a job's terminal");
        assert!(mgr.job_get("j1").is_some(), "the job runner's own lookup didn't find it");
    }

    /// An inherited listener can ask for a job before the main loop
    /// starts. Even a reload already waiting behind it must let it start.
    #[test]
    fn a_job_queued_before_the_forker_serves_gets_its_answer() {
        const HANG_GUARD: Duration = Duration::from_secs(75);
        let mgr = Arc::new(PtyManager::new());
        mgr.fork_on_this_thread();
        let (done, answer) = mpsc::channel();
        let client = {
            let mgr = mgr.clone();
            std::thread::spawn(move || {
                let mut cmd = std::process::Command::new("/bin/sh");
                cmd.args(["-c", "exit 17"]);
                let result = mgr.spawn_job_command(cmd).and_then(|mut child| child.wait());
                done.send(result).unwrap();
            })
        };
        // Receive and put back the only request so we know it arrived
        // before the wake and before the first call to serve_spawns.
        let request = mgr.asked.lock().unwrap().recv_timeout(HANG_GUARD).unwrap();
        mgr.asks.send(request).unwrap();
        mgr.wake_forker();
        mgr.serve_spawns();
        assert_eq!(answer.recv_timeout(HANG_GUARD).unwrap().unwrap().code(), Some(17));
        client.join().unwrap();
    }

    /// A hand-over waits till each terminal the forking thread started for another thread is
    /// in that one's table (`wait_tabled`), and no longer. Forked and answered but not yet put
    /// there, a terminal was left out of the hand-over prepared meanwhile: closed with the
    /// exec, its run (an agent, a job) hung up.
    #[test]
    fn a_hand_over_waits_for_a_terminal_started_for_another_thread_to_be_in_its_table() {
        let mgr = Arc::new(PtyManager::new());
        mgr.fork_on_this_thread();
        let cfg = PtySpawnConfig {
            argv: vec!["/bin/sh".into(), "-c".into(), "exit 0".into()],
            cwd: PathBuf::from("/var/tmp"),
            cols: 80,
            rows: 24,
            env: BTreeMap::new(),
            env_strip: Vec::new(),
            allow_token_pool: false,
            init: None,
            supervise: None,
            run: 0,
            personal: false,
            inherit: Default::default(),
            job: None,
            gate: None,
        };
        let (got, has) = mpsc::channel();
        let (go, gone) = mpsc::channel::<()>();
        let asker = {
            let mgr = mgr.clone();
            std::thread::spawn(move || {
                // (Answered, and not yet tabled till it is told to.)
                let (_pty, untabled) = mgr.started_by_forker(&cfg).expect("forked by the forking thread");
                got.send(()).unwrap();
                let _ = gone.recv();
                drop(untabled);
            })
        };
        let by = std::time::Instant::now() + Duration::from_secs(10);
        while has.try_recv().is_err() {
            assert!(std::time::Instant::now() < by, "the asker was never answered");
            mgr.serve_spawns_within(Duration::from_millis(50));
        }
        assert!(!mgr.wait_tabled(Duration::from_millis(300)), "a terminal not yet in its table was let pass");
        go.send(()).unwrap();
        assert!(mgr.wait_tabled(Duration::from_secs(5)), "a terminal tabled was still waited for");
        asker.join().unwrap();
    }

    /// A terminal handed to the daemon's next build (an update in place) is there as it was:
    /// what was on its screen, what the program wrote while it was being handed over, and
    /// what it writes after, which reaches whoever listens. (Taken up with a blank screen and
    /// nobody listening, an agent's terminal in the app was empty and silent after an update,
    /// and the daemon read an agent waiting for an answer as doing nothing.)
    /// A program that asks its terminal where the cursor is, is told (it reads the answer
    /// as what is typed): what a shell does before it draws its prompt, and what a
    /// program does to learn what the terminal is. Nobody answered: brush drew its first
    /// prompt at the foot of the screen, having waited for an answer that never came.
    #[test]
    fn a_program_that_asks_its_terminal_where_the_cursor_is_is_told() {
        // Bash reads the reply up to its final R. Wait for the whole line
        // from the program, including its marker after the coordinates.
        let mut cfg = run_of(r#"stty -echo -icanon; printf 'a\nb\ncdef\033[6n'; IFS= read -r -d R at; printf '\ntold %s (answer)' "${at#*[}"; read done"#);
        cfg.argv[0] = "/bin/bash".into();
        cfg.cwd = std::env::temp_dir();
        cfg.env_strip.push("BASH_ENV".into());
        let (heard, output) = mpsc::channel();
        let session = Live(PtyManager::new().spawn("t1".into(), "asks".into(), &cfg, Some(heard)).expect("spawn pty"));
        through(&output, b" (answer)");
        let text = session.0.plain_text(100);
        assert!(text.contains("told 3;5"), "the program wasn't told where its cursor is (row 3, column 5):\n{text}");
    }

    #[test]
    fn an_update_keeps_accepted_pastes_for_the_agent_and_the_job_until_both_are_written() {
        use std::io::Write as _;

        let dir = super::scratch::TestDir::make("olo-pty-input-", "", usize::MAX, None);
        let mgr = PtyManager::new();
        let start = |name: &str, job: bool| {
            let gate = dir.join(format!("{name}.go"));
            let path = std::ffi::CString::new(gate.as_os_str().as_encoded_bytes()).unwrap();
            // SAFETY: a terminated path in the test's own folder.
            assert_eq!(unsafe { libc::mkfifo(path.as_ptr(), 0o600) }, 0);
            let release = std::fs::OpenOptions::new().read(true).write(true).open(gate).unwrap();
            let mut cfg = run_of(&format!("stty raw -echo; printf ready; read go < {name}.go; head -c 262148 > {name}.in; printf received; read hold"));
            cfg.cwd = dir.clone();
            let (tx, rx) = mpsc::channel();
            let session = if job { mgr.job_spawn(name, "site".into(), &cfg, Some(tx)) } else { mgr.spawn("site".into(), name.into(), &cfg, Some(tx)) };
            let live = Live(session.unwrap());
            through(&rx, b"ready");
            let paste = vec![if job { b'j' } else { b'a' }; 256 * 1024];
            assert!(live.0.write_input_once("desktop", 1, paste.clone(), true, &[]).unwrap().1);
            (live, rx, release, paste, dir.join(format!("{name}.in")))
        };
        let mut waiting = [start("agent", false), start("build", true)];
        let (resume, ready) = mpsc::channel();
        let plan = mgr.handoff_sessions(true);
        let prepared = plan.prepare_or_retry(&dir, move || {
            let _ = resume.send(());
        });
        if let Some((entries, jobs)) = prepared {
            plan.resume(&entries, &jobs);
            panic!("the old writer still owns part of an acknowledged paste");
        }

        for (live, rx, release, paste, path) in &mut waiting {
            assert!(matches!(ready.try_recv(), Err(mpsc::TryRecvError::Empty)), "a writer is still blocked");
            // The original terminals are usable again. A repeated packet
            // stays acknowledged, and the next four bytes follow the paste.
            assert!(!live.0.write_input_once("desktop", 1, paste.clone(), true, &[]).unwrap().1);
            assert!(live.0.write_input_once("desktop", 2, b"tail".to_vec(), true, &[]).unwrap().1);
            release.write_all(b"go\n").unwrap();
            through(rx, b"received");
            let mut expected = paste.clone();
            expected.extend_from_slice(b"tail");
            assert!(std::fs::read(&*path).unwrap() == expected, "the program did not receive the paste and tail exactly once");
        }
        ready.recv_timeout(Duration::from_secs(10)).expect("the update was not requested again");
        let fresh = mgr.handoff_sessions(true);
        let (entries, jobs) = fresh.prepare_or_retry(&dir, || {}).expect("the next update should proceed");
        fresh.resume(&entries, &jobs);
        assert_eq!((entries.len(), jobs.len()), (1, 1));
    }

    #[test]
    fn a_terminal_handed_over_keeps_its_screen_and_what_was_written_meanwhile() {
        let dir = super::scratch::TestDir::make("olo-pty-handoff-", "", usize::MAX, None);
        let mgr = PtyManager::new();
        let cfg = PtySpawnConfig {
            argv: vec!["/bin/sh".into(), "-c".into(), "echo shown-before; read a; echo meanwhile-$a; read b; echo after-$b; sleep 30".into()],
            cwd: PathBuf::from("/var/tmp"),
            cols: 100,
            rows: 30,
            env: BTreeMap::new(),
            env_strip: Vec::new(),
            allow_token_pool: false,
            init: None,
            supervise: None,
            run: 0,
            personal: false,
            inherit: Default::default(),
            job: None,
            gate: None,
        };
        let old = mgr.spawn("t1".into(), "w1".into(), &cfg, None).expect("spawn pty");
        let shows = |sess: &PtySession, text: &str| {
            let deadline = Instant::now() + Duration::from_secs(5);
            while !sess.plain_text(100).contains(text) && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(20));
            }
            sess.plain_text(100).contains(text)
        };
        assert!(shows(&old, "shown-before"));
        old.write_input_once("client", 7, Vec::new(), true, &[]).unwrap();

        let mut entries = mgr.prepare_all_handoffs(&dir);
        assert_eq!(entries.len(), 1);
        // (Asked of the build handing over, a write is refused: asked again of the next.)
        assert_eq!(old.write_input(b"x".to_vec()).map_err(|e| e.kind()), Err(io::ErrorKind::WouldBlock));
        // (Written by the program's own doing while it is handed over: nobody reads it yet.)
        unsafe { libc::write(entries[0].master_fd, b"1\n".as_ptr().cast(), 2) };
        std::thread::sleep(Duration::from_millis(300));
        assert!(!old.plain_text(100).contains("meanwhile-1"), "the build handing over went on reading");

        // (Its entry as a release before ARMADA-HOST-4 C wrote it (v2026.12.08.2), with no
        // `seq`, is read all the same: an update from that release takes its terminals up,
        // numbered from their start. Its clients attach again after any update: their
        // connections close as the daemon executes the next build.)
        let mut written = serde_json::to_value(&entries[0]).unwrap();
        written.as_object_mut().unwrap().remove("seq");
        assert_eq!(serde_json::from_value::<HandoffEntry>(written).expect("a release's entry, read").seq, 0);

        // The next build's side, in this process: the descriptor as it would be inherited.
        entries[0].master_fd = unsafe { libc::dup(entries[0].master_fd) };
        let (heard, hears) = mpsc::channel();
        let new = unsafe { PtySession::adopt(&entries[0], Some(heard), None, olo_rex_vt::DEFAULT_SCROLLBACK_LINES) }.expect("adopt");
        assert!(new.plain_text(100).contains("shown-before"), "its screen was not kept:\n{}", new.plain_text(100));
        assert!(shows(&new, "meanwhile-1"), "what was written during the hand-over was lost:\n{}", new.plain_text(100));
        // (A client's numbered write, taken before the hand-over and sent again after it
        // because its answer was lost, is not written a second time; its next one is.)
        new.write_input_once("client", 7, b"again\n".to_vec(), true, &[]).unwrap();
        new.write_input_once("client", 8, b"2\n".to_vec(), true, &[]).unwrap();
        assert!(shows(&new, "after-2"), "a write sent again was written twice:\n{}", new.plain_text(100));
        let mut told = Vec::new();
        let mut first = None;
        while let Ok(PtyEvent::Output { seq, bytes, .. }) = hears.try_recv() {
            first.get_or_insert(seq);
            told.extend(bytes);
        }
        assert!(String::from_utf8_lossy(&told).contains("after-2"), "nobody was told what it wrote after");
        // (Its changes numbered on from the build before's: a client's copy following its
        // numbers sees no number twice.)
        assert_eq!(first, Some(entries[0].seq + 1), "the next build numbered its changes again from the start");

        new.terminate(Duration::from_millis(300));
    }

    /// A terminal taken up from a build before this one keeps the host's scrollback, though
    /// its screen came with that build's limit (a single page of the library's, about a
    /// thousand lines), and a change on the host reaches it while it runs: an update that
    /// left the terminals it took up at one page kept an agent's history short till its
    /// next start. The library keeps whole pages, so the counts are bounds.
    #[test]
    fn a_terminal_taken_up_keeps_the_hosts_scrollback_and_follows_a_change() {
        let dir = super::scratch::TestDir::make("olo-pty-scrollback-", "", usize::MAX, None);
        let before = PtyManager::new();
        let cfg = run_of("echo shown-before; read go; seq 1 20000; echo all-written; sleep 30");
        let old = before.spawn("t1".into(), "w1".into(), &cfg, None).expect("spawn pty");
        let hang_guard = Instant::now() + Duration::from_secs(60);
        while !old.plain_text(5).contains("shown-before") && Instant::now() < hang_guard {
            std::thread::sleep(Duration::from_millis(20));
        }
        let mut entries = before.prepare_all_handoffs(&dir);
        assert_eq!(entries.len(), 1);
        // (Its screen as a build before #210 wrote it: the library's own limits.)
        let file = entries[0].screen.clone().expect("its screen, written");
        let (screen, _) = olo_rex_vt::snapshot::SnapshotDecoder::decode_all(std::fs::read(&file).unwrap(), false, None).unwrap();
        for option in [olo_rex_vt::ffi::GHOSTTY_TERMINAL_OPT_SCROLLBACK_MAX_BYTES, olo_rex_vt::ffi::GHOSTTY_TERMINAL_OPT_SCROLLBACK_MAX_LINES] {
            // SAFETY: a null value restores the library's default, on a terminal this test owns.
            unsafe { olo_rex_vt::ffi::ghostty_terminal_set(screen.raw(), option, std::ptr::null()) };
        }
        std::fs::write(&file, screen.encode_snapshot().unwrap()).unwrap();

        let next = PtyManager::new();
        next.set_scrollback(25_000);
        // SAFETY: a copy of a descriptor this test holds, given to the session that takes it.
        entries[0].master_fd = unsafe { libc::dup(entries[0].master_fd) };
        assert_eq!(unsafe { next.adopt_all(&entries, None) }, 1);
        let new = next.get("t1", "w1").expect("taken up");
        new.write_input(b"go\n".to_vec()).unwrap();
        while !new.plain_text(5).contains("all-written") && Instant::now() < hang_guard {
            std::thread::sleep(Duration::from_millis(20));
        }
        let kept = |sess: &PtySession| sess.plain_text(0).lines().map(|line| line.trim().to_owned()).collect::<Vec<_>>();
        let lines = kept(&new);
        assert!(lines.iter().any(|line| line == "all-written"), "its program's output never came (hang guard)");
        assert!(lines.iter().any(|line| line == "1"), "a terminal taken up kept the build before's limit: {} lines", lines.len());

        next.set_scrollback(10_000);
        let lines = kept(&new);
        assert!(lines.len() <= 10_000 + 30, "lowered to 10,000, it kept {} lines", lines.len());
        assert!(!lines.iter().any(|line| line == "1"), "lowered, its oldest line stayed");
        assert!(lines.iter().any(|line| line == "20000"), "lowered, its newest lines went too");
        new.terminate(Duration::from_millis(300));
        old.terminate(Duration::from_millis(300));
    }

    /// A terminal started for an agent, and one for a job, while the host's scrollback is
    /// raised to 25,000 between its making (at 10,000) and its going in its table: its first
    /// snapshot there, as an attach would take it the moment it can be found, keeps the new
    /// number. (It kept the number it was made with: the change's sweep hadn't found it.)
    /// The library keeps whole pages, so the first of 20,000 lines is the test.
    #[test]
    fn a_terminal_registered_as_the_number_changes_keeps_the_new_one() {
        let cfg = run_of("sleep 30");
        let raised_meanwhile = |manager: &Arc<PtyManager>, first: &Arc<Mutex<Option<Vec<u8>>>>| {
            let to = Arc::downgrade(manager);
            *manager.registering.lock().unwrap() = Some(Box::new(move || to.upgrade().expect("the manager").set_scrollback(25_000)));
            let first = first.clone();
            *manager.tabled_hook.lock().unwrap() = Some(Box::new(move |sess| *first.lock().unwrap() = Some(sess.snapshot(Duration::ZERO).expect("its first snapshot").bytes)));
        };
        let (agents, jobs) = (Arc::new(PtyManager::new()), Arc::new(PtyManager::new()));
        let (agent_first, job_first) = (Arc::default(), Arc::default());
        raised_meanwhile(&agents, &agent_first);
        raised_meanwhile(&jobs, &job_first);
        let _agent = Live(agents.spawn("t1".into(), "w1".into(), &cfg, None).expect("spawn the agent's pty"));
        let _job = Live(jobs.job_spawn("j1", "t1".into(), &cfg, None).expect("spawn the job's pty"));
        for (first, what) in [(&agent_first, "agent"), (&job_first, "job")] {
            let bytes = first.lock().unwrap().take().unwrap_or_else(|| panic!("the {what}'s terminal was never seen in its table"));
            let (mut copy, _) = olo_rex_vt::snapshot::SnapshotDecoder::decode_all(bytes, false, None).expect("decode its snapshot");
            let lines: String = (1..=20_000).map(|n| format!("{n}\r\n")).collect();
            copy.vt_write(lines.as_bytes());
            let kept = copy.format(FormatKind::Plain, false, true).unwrap_or_default();
            assert!(kept.lines().any(|line| line.trim() == "1"), "the {what}'s first snapshot kept the number from before the change: {} lines", kept.lines().count());
        }
    }

    /// A read of the host's number while a change is given to its terminals gets the number
    /// from before, and the new one once every terminal keeps it. (It got the new one as the
    /// change began, while terminals still to come in the sweep kept the old one.)
    #[test]
    fn a_change_is_read_once_every_terminal_keeps_it() {
        let manager = PtyManager::new();
        manager.set_scrollback(10_000);
        let read = Arc::new(Mutex::new(None));
        let during = read.clone();
        *manager.sweeping.lock().unwrap() = Some(Box::new(move |lines| *during.lock().unwrap() = Some(lines)));
        manager.set_scrollback(25_000);
        assert_eq!(*read.lock().unwrap(), Some(10_000), "read during the change");
        assert_eq!(manager.scrollback_kept(), 25_000, "read after it");
    }

    /// `argv` as a terminal's program, 100 × 30, in /var/tmp.
    fn run_of(script: &str) -> PtySpawnConfig {
        PtySpawnConfig {
            argv: vec!["/bin/sh".into(), "-c".into(), script.into()],
            cwd: PathBuf::from("/var/tmp"),
            cols: 100,
            rows: 30,
            env: BTreeMap::new(),
            env_strip: Vec::new(),
            allow_token_pool: false,
            init: None,
            supervise: None,
            run: 0,
            personal: false,
            inherit: Default::default(),
            job: None,
            gate: None,
        }
    }

    #[test]
    fn preview_waits_for_complete_sequences_without_answering_or_cutting_them() {
        let script = "stty -echo; printf 'one \\033[3'; read a; printf '1mR\\033[0m \\347\\225'; read b; printf '\\214!'; read c";
        let (session, output) = preview_session(script);
        let mut state = olo_rex_vt::RenderState::new().unwrap();
        for suffix in [&b"\x1b[3"[..], b"\xe7\x95"] {
            through(&output, suffix);
            assert!(preview::read(&session.0, &mut state, &AtomicBool::new(true)).unwrap().is_none(), "published half a terminal write");
            session.0.write_input(b"\n".to_vec()).unwrap();
        }
        let end = through(&output, b"!");
        let screen = preview::read(&session.0, &mut state, &AtomicBool::new(true)).unwrap().unwrap();
        assert_eq!(screen.seq, end);
        let line = &screen.rows[0].cells;
        assert_eq!(line[4].codepoint, 'R' as u32);
        assert!(line[4].fg.is_some());
        assert_eq!(line[6].codepoint, '界' as u32);
        assert_eq!(line[6].wide, olo_rex_vt::CellWide::Wide);
        assert_eq!(line[7].wide, olo_rex_vt::CellWide::SpacerTail);
        assert_eq!(line[8].codepoint, '!' as u32);
        assert_eq!(session.0.human_input(), 0);
        assert_eq!(state.size(), (100, 30));
    }

    #[test]
    fn preview_blanks_concealed_text_and_drops_packed_cells() {
        let (session, output) = preview_session("printf 'A\\033[8mpáss界\\033[0mZ'; read hold");
        through(&output, b"Z");
        let screen = preview::read(&session.0, &mut olo_rex_vt::RenderState::new().unwrap(), &AtomicBool::new(true)).unwrap().unwrap();
        let row = &screen.rows[0];
        assert_eq!(row.cells[0].codepoint, 'A' as u32);
        assert_eq!(row.cells[7].codepoint, 'Z' as u32);
        assert!(row.cells[1..7].iter().all(|cell| cell.codepoint == 0 && cell.grapheme.is_empty()), "concealed text in preview");
        assert!(row.raw.cells.is_empty());
    }

    #[test]
    fn active_rows_keep_wrapping_blanks_and_faint_text_on_a_tall_screen() {
        let cfg = PtySpawnConfig {
            cols: 20,
            rows: 200,
            cwd: std::env::temp_dir(),
            ..run_of(r"printf 'Context compacted\033[197;1H01234567890123456789continued\033[200;1H> \033[2mhint\033[22m'; read hold")
        };
        let (tx, events) = mpsc::channel();
        let session = Live(PtyManager::new().spawn("site".into(), "reader".into(), &cfg, Some(tx)).unwrap());
        through(&events, b"\x1b[22m");
        let pty = &session.0;
        let whole = pty.active_bottom_text(201);
        assert_eq!(whole, pty.input_screen().unwrap().text);
        assert_eq!(whole.split('\n').count(), 200);
        assert!(whole.starts_with("Context compacted\n"));
        let tail = "01234567890123456789\ncontinued\n\n> hint";
        assert_eq!(pty.active_bottom_text(4), tail);
        assert_eq!(pty.active_bottom_text(3), "continued\n\n> hint");
        assert_eq!(pty.active_bottom_text_unfaint(4), (tail.to_owned(), "01234567890123456789\ncontinued\n\n>".to_owned()));
        assert_eq!(pty.active_bottom_text(1), "> hint");
        assert_eq!(pty.active_bottom_text(0), "");
    }

    #[test]
    fn plain_text_tail_leaves_older_history_compressed() {
        let (session, output) = preview_session(
            "stty -echo; i=0; while [ $i -lt 4096 ]; do printf 'history %s\\r\\n' \"$i\"; i=$((i + 1)); done; \
             printf 'middle\\r\\n\\r\\nend   \\r\\n\\r\\n\\033[0m'; read line",
        );
        through(&output, b"\x1b[0m");
        let before = {
            let mut term = session.0.term.lock().unwrap();
            term.compress_scrollback(false);
            term.memory_usage().compressed_pages
        };
        assert_eq!(session.0.plain_text(3), "middle\n\nend");
        assert_eq!(session.0.plain_text(2), "\nend");
        let after = session.0.term.lock().unwrap().memory_usage().compressed_pages;
        assert_eq!(after, before, "reading the last three lines unpacked older scrollback");
        let all = session.0.plain_text(0);
        assert!(all.starts_with("history 0\n"), "zero still requests the full history");
        assert_eq!(session.0.plain_text(usize::MAX), all);
    }

    #[test]
    fn preview_readers_each_see_writes_above_the_cursor() {
        let (session, output) = preview_session("stty -echo; printf 'first\\033[4;1H!'; read a; printf '\\033[1;1Hlater\\033[4;1H?'; read b");
        through(&output, b"!");
        let mut fast = preview::Preview::subscribe(&session.0).unwrap();
        let mut slow = preview::Preview::subscribe(&session.0).unwrap();
        let line = |viewer: &mut preview::Preview, revision| {
            assert!(viewer.dirty());
            let frame = viewer.capture(1, 0, revision, 100, 30, false).unwrap().unwrap();
            frame.changed[0].runs.iter().map(|r| r.text.as_str()).collect::<String>()
        };
        assert_eq!(line(&mut fast, 1).trim_end(), "first");
        assert_eq!(line(&mut slow, 1).trim_end(), "first");
        session.0.write_input(b"\n".to_vec()).unwrap();
        through(&output, b"?");
        assert_eq!(line(&mut fast, 2).trim_end(), "later");
        assert_eq!(line(&mut slow, 2).trim_end(), "later", "the other viewer consumed the changed row");
    }

    #[test]
    fn preview_coalesces_writes_but_still_wakes_a_slow_reader_when_the_lead_exits() {
        let (session, output) = preview_session("stty -echo; printf A; read a; printf B; read b; printf C; read c; printf D; read d; printf E; read e");
        let wakes = || session.0.term.lock().unwrap().wakes.load(Ordering::Relaxed);
        let advance = |suffix: &[u8]| {
            session.0.write_input(b"\n".to_vec()).unwrap();
            through(&output, suffix);
        };
        through(&output, b"A");
        assert_eq!(wakes(), 0);
        let mut watch = preview::Preview::subscribe(&session.0).unwrap();
        watch.capture(1, 0, 1, 38, 5, false).unwrap().unwrap();
        advance(b"B");
        advance(b"C");
        assert_eq!(wakes(), 1);
        drop(watch);
        advance(b"D");
        assert_eq!(wakes(), 1, "unsubscribed worker woke");
        let mut slow = preview::Preview::subscribe(&session.0).unwrap();
        slow.capture(2, 0, 2, 38, 5, false).unwrap().unwrap();
        advance(b"E");
        assert_eq!(wakes(), 2);
        session.0.write_input(b"\n".to_vec()).unwrap();
        assert!(matches!(output.recv_timeout(Duration::from_secs(15)).expect("PTY exit hang guard"), PtyEvent::Exited { .. }));
        assert_eq!(wakes(), 3, "a pending frame hid the exit wake");
    }

    struct Live(Arc<PtySession>);

    impl Drop for Live {
        fn drop(&mut self) {
            self.0.terminate(Duration::from_millis(300));
        }
    }

    fn preview_session(script: &str) -> (Live, mpsc::Receiver<PtyEvent>) {
        let (tx, events) = mpsc::channel();
        let mut cfg = run_of(script);
        cfg.cwd = std::env::temp_dir();
        (Live(PtyManager::new().spawn("site".into(), "lead".into(), &cfg, Some(tx)).unwrap()), events)
    }

    #[test]
    fn a_failed_kernel_resize_allows_returning_to_the_previous_grid() {
        let (session, _events) = preview_session("read line");
        let pty = &session.0;
        pty.resize(80, 24, 10, 18).unwrap();
        let failed = pty.resize_with(100, 30, 11, 19, || true, |_, _| Err(io::Error::from_raw_os_error(libc::EIO)));
        assert_eq!(failed.unwrap_err().raw_os_error(), Some(libc::EIO));
        pty.resize(80, 24, 0, 0).unwrap();
        assert_eq!(pty.term.lock().unwrap().size(), (80, 24));
    }

    #[test]
    fn a_grid_rejected_by_ghostty_leaves_the_pty_size_alone() {
        use std::os::fd::AsRawFd as _;
        let (session, _events) = preview_session("read line");
        let pty = &session.0;
        let size = || {
            let mut ws = libc::winsize { ws_row: 0, ws_col: 0, ws_xpixel: 0, ws_ypixel: 0 };
            // SAFETY: the master stays open and ws holds the complete result.
            assert_eq!(unsafe { libc::ioctl(pty.pty.master.as_raw_fd(), libc::TIOCGWINSZ as _, &mut ws) }, 0);
            (ws.ws_col, ws.ws_row, ws.ws_xpixel, ws.ws_ypixel)
        };
        pty.resize(80, 24, 8, 16).unwrap();
        for _ in 0..2 {
            let result = pty.resize(1024, 512, 8, 16);
            assert_eq!(size(), (80, 24, 640, 384));
            assert_eq!(result.unwrap_err().kind(), io::ErrorKind::InvalidInput);
        }
    }

    fn through(events: &mpsc::Receiver<PtyEvent>, suffix: &[u8]) -> u64 {
        let end = Instant::now() + Duration::from_secs(15);
        let mut seen = Vec::new();
        loop {
            let PtyEvent::Output { bytes, seq, .. } = events.recv_timeout(end.saturating_duration_since(Instant::now())).expect("preview output hang guard") else { panic!("unexpected PTY event") };
            seen.extend(bytes);
            if seen.ends_with(suffix) {
                return seq;
            }
        }
    }

    /// The screen of snapshot `shot`, as plain text.
    fn text_of(shot: &Snapshot) -> String {
        let (term, _) = olo_rex_vt::snapshot::SnapshotDecoder::decode_all(shot.bytes.clone(), false, None).expect("a snapshot that decodes");
        term.format(FormatKind::Plain, false, true).unwrap_or_default()
    }

    /// A snapshot asked while the screen is in the middle of a sequence (a program's write
    /// split between two reads: half a colour, half a character) comes when the sequence
    /// ends, numbered with the write that ended it, its screen the host's. One whose program
    /// ended in the middle of one is taken with the sequence cut. (Refused at once,
    /// "invalid value", an app showing that agent kept another's screen and wrote this one's
    /// output over it till a resize, request 56.)
    #[test]
    fn a_snapshot_asked_in_the_middle_of_a_sequence_comes_when_it_ends() {
        let mgr = PtyManager::new();
        // The next split write must wait for the previous snapshot. Otherwise
        // a busy reader can get the rest of the colour and half the character at once.
        let (session, output) = preview_session("stty -echo; printf 'one \\033[3'; read a; printf '1mred'; read next; printf '\\033[0m \\342\\224'; read b; printf '\\200 two'; read done");
        let sess = &session.0;
        for (partial, tail, whole) in [(&b"\x1b[3"[..], &b"1mred"[..], "one red"), (b"\xe2\x94", b"\x80 two", "red ─ two")] {
            through(&output, partial);
            let asking = {
                let sess = sess.clone();
                std::thread::spawn(move || sess.snapshot(Duration::from_secs(75)))
            };
            let end = Instant::now() + Duration::from_secs(75);
            while !sess.wishing.load(Ordering::Acquire) {
                assert!(Instant::now() < end && !asking.is_finished(), "the snapshot was never asked");
                std::thread::sleep(Duration::from_millis(5));
            }
            sess.write_input(b"\n".to_vec()).unwrap();
            let ended = through(&output, tail);
            let shot = asking.join().unwrap().expect("a snapshot once the sequence ended");
            assert!(text_of(&shot).contains(whole), "its screen isn't the host's: {:?}", text_of(&shot));
            assert!(!text_of(&shot).contains("1m"), "the colour was drawn as text: {:?}", text_of(&shot));
            assert_eq!(shot.seq, ended, "the snapshot's number isn't the write that ended its sequence");
            sess.write_input(b"\n".to_vec()).unwrap();
        }
        drop(session);

        let gone = mgr.spawn("t1".into(), "gone".into(), &run_of("printf 'end \\033['"), None).expect("spawn pty");
        let end = Instant::now() + Duration::from_secs(10);
        while gone.is_alive() {
            assert!(Instant::now() < end, "never ended");
            std::thread::sleep(Duration::from_millis(10));
        }
        let shot = gone.snapshot(SNAPSHOT_WAIT).expect("an ended program's screen, its sequence cut");
        assert!(text_of(&shot).contains("end"), "{:?}", text_of(&shot));
    }

    // Only the thread handing this test's terminals over uses this clock.
    // Reader threads and other tests keep their own time.
    thread_local! {
        static READ_CLOCK: std::cell::RefCell<Option<ReadClock>> = const { std::cell::RefCell::new(None) };
    }

    struct ReadClock {
        finish: std::fs::File,
        output: mpsc::Receiver<PtyEvent>,
        guard: Instant,
        deadlines: Vec<Instant>,
    }

    /// At the first wait, let one terminal finish its escape sequence.
    /// Once the reader has drawn it, expire the wait for every terminal.
    pub(super) fn read_deadline(deadline: Instant) -> Instant {
        use std::io::Write as _;
        READ_CLOCK.with_borrow_mut(|clock| {
            let Some(clock) = clock else { return deadline };
            if clock.deadlines.is_empty() {
                clock.finish.write_all(b"\n").unwrap();
                let event = clock.output.recv_timeout(clock.guard.saturating_duration_since(Instant::now())).expect("the terminal never finished the erase");
                assert!(matches!(event, PtyEvent::Output { ref handle, ref bytes, .. } if handle == "ends" && bytes == b"K"), "{event:?}");
            }
            clock.deadlines.push(deadline);
            Instant::now()
        })
    }

    /// An update gives agents and jobs one deadline to finish a sequence.
    /// The next build gets a screen from each, including the ones cut short.
    #[test]
    fn every_terminal_is_handed_over_with_its_screen_within_one_bound() {
        const HANDOVER_HANG_GUARD: Duration = Duration::from_secs(75);
        let dir = super::scratch::TestDir::make("olo-pty-fleet-", "", usize::MAX, None);
        let mgr = PtyManager::new();
        let (tx, output) = mpsc::channel();
        let stuck: Vec<_> = (0..12)
            .map(|i| mgr.spawn("t1".into(), format!("stuck{i}"), &run_of(&format!("printf 'stuck-{i} \\033[2'; read hold")), Some(tx.clone())).expect("spawn pty"))
            .collect();
        let jobs: Vec<_> = (0..6)
            .map(|i| mgr.job_spawn(&format!("j{i}"), "t1".into(), &run_of(&format!("printf 'job-{i} \\033[2'; read hold")), Some(tx.clone())).expect("spawn a job's pty"))
            .collect();

        // One byte completes the erase and changes the screen in the same read.
        let go = dir.join("go");
        let fifo = std::ffi::CString::new(go.as_os_str().as_encoded_bytes()).unwrap();
        // SAFETY: fifo is a terminated path in this test's directory.
        assert_eq!(unsafe { libc::mkfifo(fifo.as_ptr(), 0o600) }, 0);
        let finish = std::fs::OpenOptions::new().read(true).write(true).open(go).unwrap();
        let mut cfg = run_of("printf 'ends\\nerase me\\033[2'; read go < go; printf K; read hold");
        cfg.cwd = dir.clone();
        let ends = mgr.spawn("t1".into(), "ends".into(), &cfg, Some(tx)).expect("spawn pty");

        let guard = Instant::now() + HANDOVER_HANG_GUARD;
        let mut seen = HashMap::<String, Vec<u8>>::new();
        while seen.values().filter(|bytes| bytes.ends_with(b"\x1b[2")).count() < 19 {
            let event = output.recv_timeout(guard.saturating_duration_since(Instant::now())).expect("never saw all 19 partial sequences");
            let PtyEvent::Output { handle, bytes, .. } = event else { panic!("unexpected terminal event: {event:?}") };
            seen.entry(handle).or_default().extend(bytes);
        }
        READ_CLOCK.set(Some(ReadClock { finish, output, guard, deadlines: Vec::new() }));
        let (entries, job_entries) = mgr.prepare_handoffs_with_jobs(&dir, true);
        let deadlines = READ_CLOCK.take().unwrap().deadlines;
        assert_eq!((entries.len(), job_entries.len()), (13, 6));
        assert_eq!(deadlines.len(), 19);
        assert!(deadlines.iter().all(|by| *by == deadlines[0]), "the handover gave terminals separate deadlines");
        for entry in entries.iter().chain(job_entries.iter().map(|j| &j.entry)) {
            let file = entry.screen.as_ref().unwrap_or_else(|| panic!("{} handed over with no screen", entry.handle));
            let (term, _) = olo_rex_vt::snapshot::SnapshotDecoder::decode_all(std::fs::read(file).unwrap(), false, None).unwrap();
            let text = term.format(FormatKind::Plain, false, true).unwrap_or_default();
            let shown = match crate::job::job_of(&entry.handle) {
                Some(job) => format!("job-{}", &job[1..]),
                None if entry.handle == "ends" => {
                    assert!(!text.contains("erase me"), "the handover cut the erase short: {text:?}");
                    "ends".to_owned()
                }
                None => format!("stuck-{}", &entry.handle[5..]),
            };
            assert!(text.contains(&shown), "{}'s screen: {text:?}", entry.handle);
            assert!(entry.seq >= 1, "{} handed over unnumbered", entry.handle);
        }
        for sess in stuck.iter().chain(&jobs).chain([&ends]) {
            sess.terminate(Duration::from_millis(300));
        }
    }

    /// Where a test holds a terminal's reader as it has read its program's end
    /// ([`reader_at_end`]): whether its reader came there, whether it was let go, whether it
    /// then waited for the hand-over to end, and whether someone waits for the terminal's exit.
    #[derive(Clone, Copy, Default)]
    struct AtEnd {
        reached: bool,
        let_go: bool,
        waits: bool,
        waited_for: bool,
    }

    // (The standard library's: a static's lock, made at compile time.)
    /// Of each terminal a test names, by its handle.
    static AT_END: std::sync::Mutex<BTreeMap<&str, AtEnd>> = std::sync::Mutex::new(BTreeMap::new());
    static AT_END_MOVED: std::sync::Condvar = std::sync::Condvar::new();

    /// What [`AT_END`] keeps of terminal `handle`, which a test has named, changed by `f`.
    fn at_end<T>(handle: &str, f: impl FnOnce(&mut AtEnd) -> T) -> Option<T> {
        let mut ends = AT_END.lock().unwrap_or_else(|e| e.into_inner());
        let changed = ends.get_mut(handle).map(f);
        AT_END_MOVED.notify_all();
        changed
    }

    /// The first reader of a terminal a test names in [`AT_END`] held there till let go.
    pub(super) fn reader_at_end(handle: &str) {
        if at_end(handle, |st| std::mem::replace(&mut st.reached, true)) != Some(false) {
            return;
        }
        let ends = AT_END.lock().unwrap_or_else(|e| e.into_inner());
        drop(AT_END_MOVED.wait_while(ends, |ends| !ends[handle].let_go).unwrap_or_else(|e| e.into_inner()));
    }

    /// The reader of that terminal waiting, at its end, for the hand-over to end.
    pub(super) fn reader_waits_at_end(handle: &str) {
        at_end(handle, |st| st.waits = true);
    }

    /// Someone about to wait for that terminal's exit, its lock held until they do.
    pub(super) fn exit_waited_for(handle: &str) {
        at_end(handle, |st| st.waited_for = true);
    }

    /// What the reader of the terminal a test names did first as its run ended.
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub(super) enum ReaderEnd {
        /// It waited for a step taken while the terminal is live.
        Waits,
        /// It said the run had ended.
        Told,
    }

    static READER_END: std::sync::Mutex<(Option<String>, Option<ReaderEnd>)> = std::sync::Mutex::new((None, None));
    static READER_END_MOVED: std::sync::Condvar = std::sync::Condvar::new();

    pub(super) fn reader_ends(handle: &str, end: ReaderEnd) {
        let mut st = READER_END.lock().unwrap_or_else(|e| e.into_inner());
        if st.0.as_deref() == Some(handle) && st.1.is_none() {
            st.1 = Some(end);
            READER_END_MOVED.notify_all();
        }
    }

    #[test]
    fn a_live_approval_write_does_not_block_the_monitors_terminal_list() {
        let mgr = PtyManager::new();
        let session = mgr.spawn("t1".into(), "waiting".into(), &run_of("exec sleep 90"), None).unwrap();
        let observed = std::thread::scope(|scope| {
            let (writing, started) = mpsc::channel();
            let (listed, done) = mpsc::channel();
            let manager = &mgr;
            let id = &session.pty_id;
            let writer = scope.spawn(move || {
                manager.with_current_live("t1", "waiting", id, || {
                    writing.send(()).unwrap();
                    done.recv_timeout(Duration::from_secs(5)).ok()
                })
            });
            started.recv_timeout(Duration::from_secs(75)).expect("the live approval was never claimed");
            let _ = listed.send(mgr.all().iter().any(|current| Arc::ptr_eq(current, &session)));
            writer.join().unwrap()
        });
        session.terminate(Duration::from_millis(300));
        assert_eq!(observed, Some(Some(true)), "the terminal list waited for the approval write");
    }

    /// A step taken while a terminal is live (an approval's reminder kept) is done before
    /// anyone sees that its run ended: the program ends inside the step, and its reader waits.
    #[test]
    fn a_step_on_a_live_terminal_is_done_before_its_run_ends() {
        let mgr = PtyManager::new();
        let session = mgr.spawn("t1".into(), "step".into(), &run_of("exec sleep 3600"), None).expect("spawn pty");
        *READER_END.lock().unwrap() = (Some("step".into()), None);
        let live = mgr.with_current_live("t1", "step", &session.pty_id, || {
            // SAFETY: this test's own child, which nothing has waited for.
            assert_eq!(unsafe { libc::kill(session.pid as i32, libc::SIGKILL) }, 0);
            let st = READER_END.lock().unwrap();
            let (st, late) = READER_END_MOVED.wait_timeout_while(st, Duration::from_secs(75), |st| st.1.is_none()).unwrap();
            assert!(!late.timed_out(), "its reader never came to its end");
            drop(st);
            session.is_alive()
        });
        assert_eq!(live, Some(true), "the terminal ended while a step was taken on it as live");
        assert_eq!(session.wait_exit(), 128 + libc::SIGKILL);
        assert_eq!(mgr.with_current_live("t1", "step", &session.pty_id, || ()), None, "a terminal whose end is told was still live");
    }

    /// A program can close its terminal before it exits. Stop must still
    /// reach that program and wake everyone waiting for its exit.
    #[test]
    fn a_program_that_closes_its_terminal_can_still_be_stopped() {
        const HANG_GUARD: Duration = Duration::from_secs(10);
        AT_END.lock().unwrap().insert("unread", AtEnd::default());
        let mgr = PtyManager::new();
        let (told, events) = mpsc::channel();
        let cfg = run_of("trap '' TERM; exec /bin/sleep 30 </dev/null >/dev/null 2>&1");
        let session = mgr.spawn("t1".into(), "unread".into(), &cfg, Some(told)).expect("spawn pty");
        // Someone waits for its end before its reader comes to it.
        let (woken, end) = mpsc::channel();
        let waiter = Arc::clone(&session);
        std::thread::spawn(move || woken.send(waiter.wait_exit()));
        let ends = AT_END.lock().unwrap();
        let (ends, late) = AT_END_MOVED.wait_timeout_while(ends, HANG_GUARD, |ends| !(ends["unread"].reached && ends["unread"].waited_for)).unwrap();
        drop(ends);
        at_end("unread", |st| st.let_go = true);
        // The old reader reported a false exit 500 ms after the terminal closed.
        let early = end.recv_timeout(Duration::from_secs(1));
        session.terminate(Duration::from_millis(50));
        let waited = early.or_else(|_| end.recv_timeout(HANG_GUARD));
        let event = events.recv_timeout(HANG_GUARD).expect("its end is told");
        crate::pty::tests::assert_reaped(session.pid);
        assert!(!late.timed_out(), "its reader and whoever waits for its end never came there");
        assert_eq!(waited, Ok(128 + libc::SIGKILL));
        assert_eq!((session.is_alive(), session.exit_code()), (false, Some(128 + libc::SIGKILL)));
        assert!(matches!(&event, PtyEvent::Exited { handle, code, .. } if handle == "unread" && *code == 128 + libc::SIGKILL), "{event:?}");
    }

    /// A run's end is told once, by the build that has it, with its program's own code: one
    /// handed over running that ends before the exec is the next build's to wait for (the
    /// build handing over waits for none of it), and so is one whose end its reader read just
    /// before the hand-over, while it looked for its program's end; one that had ended before,
    /// its end not yet told, is handed over ended, with its code; one whose end was told
    /// isn't handed over, and one looked at that told nothing is. (Before: the second was
    /// waited for by the build handing over, and the next build had no code for it, -1; the
    /// third wasn't handed over, and the next build said it "lost its terminal across daemon
    /// restart", -1.)
    #[test]
    fn a_runs_end_across_a_hand_over_is_told_once_with_its_own_code() {
        let dir = super::scratch::TestDir::make("olo-pty-ends-", "", usize::MAX, None);
        let cfg = |script: String| PtySpawnConfig {
            argv: vec!["/bin/sh".into(), "-c".into(), script],
            cwd: PathBuf::from("/var/tmp"),
            cols: 80,
            rows: 24,
            env: BTreeMap::new(),
            env_strip: Vec::new(),
            allow_token_pool: false,
            init: None,
            supervise: None,
            run: 0,
            personal: false,
            inherit: Default::default(),
            job: None,
            gate: None,
        };
        let within = |what: &dyn Fn() -> bool| {
            let deadline = Instant::now() + Duration::from_secs(10);
            while !what() && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(10));
            }
            what()
        };
        let mgr = PtyManager::new();
        let go = dir.join("go");
        let running = mgr.spawn("t1".into(), "running".into(), &cfg(format!("while [ ! -e {} ]; do sleep 0.02; done; exit 5", go.display())), None).expect("spawn pty");
        let ended = mgr.spawn("t1".into(), "ended".into(), &cfg("exit 6".into()), None).expect("spawn pty");
        let told = mgr.spawn("t1".into(), "told".into(), &cfg("exit 7".into()), None).expect("spawn pty");
        let looked = mgr.spawn("t1".into(), "looked".into(), &cfg("exit 9".into()), None).expect("spawn pty");
        // (Its reader held as it has read its program's end, before it looks for it.)
        AT_END.lock().unwrap().insert("window", AtEnd::default());
        let window = mgr.spawn("t1".into(), "window".into(), &cfg("exit 8".into()), None).expect("spawn pty");
        assert!(within(&|| !ended.is_alive() && !told.is_alive() && !looked.is_alive() && AT_END.lock().unwrap()["window"].reached), "the four didn't end");
        assert!(told.claim_end(false) && told.claim_end(true), "an end not told yet couldn't be looked at, or claimed");
        assert!(looked.claim_end(false), "an end not told yet couldn't be looked at");
        let mut entries = mgr.prepare_all_handoffs(&dir);
        entries.sort_by(|a, b| a.handle.cmp(&b.handle));
        assert_eq!(entries.iter().map(|e| (e.handle.as_str(), e.ended.map(|end| end.code))).collect::<Vec<_>>(), [("ended", Some(6)), ("looked", Some(9)), ("running", None), ("window", None)]);
        // (The one running ends now, as the exec is about to come; the reader held at its end
        // goes on, and finds its program's end.)
        std::fs::write(&go, "").unwrap();
        at_end("window", |st| st.let_go = true);
        let pid = running.pid as libc::pid_t;
        assert!(within(&|| crate::pty::ended_unwaited(pid, false).is_some()), "the build handing over waited for a run it handed over running, or it didn't end");
        let window_pid = window.pid as libc::pid_t;
        assert!(within(&|| AT_END.lock().unwrap()["window"].waits || crate::pty::ended_unwaited(window_pid, false).is_none()), "its reader neither waited nor went on");
        assert!(crate::pty::ended_unwaited(window_pid, false).is_some(), "the build handing over waited for a run whose end its reader had read just before the hand-over");

        // The next build's side, in this process: the descriptors as it would inherit them.
        for entry in &mut entries {
            // SAFETY: a copy of a descriptor this test holds, given to the session that takes it.
            entry.master_fd = unsafe { libc::dup(entry.master_fd) };
        }
        let next = PtyManager::new();
        // SAFETY: the copies made above, owned by nothing else.
        assert_eq!(unsafe { next.adopt_all(&entries, None) }, 4);
        let of = |handle: &str| next.get("t1", handle).unwrap();
        assert_eq!((of("ended").is_alive(), of("ended").exit_code()), (false, Some(6)));
        assert!(within(&|| !of("running").is_alive() && !of("window").is_alive()), "the next build didn't see their end");
        assert_eq!((of("running").exit_code(), of("window").exit_code()), (Some(5), Some(8)));
        for pid in [pid, window_pid] {
            assert!(!std::path::Path::new(&format!("/proc/{pid}")).exists(), "{pid} was left a zombie");
        }
    }

    /// A terminal takes none of the daemon's descriptors but its own: with no supervisor,
    /// whatever the daemon had at the supervisor's number, and everything after it, went in
    /// (while the daemon hands itself over, every terminal's and socket's is open across exec).
    #[test]
    fn a_terminal_takes_none_of_the_daemons_descriptors() {
        use std::os::fd::AsRawFd as _;
        let held = std::fs::File::open("/dev/null").unwrap();
        // SAFETY: a copy of a descriptor of ours at the first free number from 300, open
        // across exec as F_DUPFD makes it.
        let fd = unsafe { libc::fcntl(held.as_raw_fd(), libc::F_DUPFD, 300) };
        assert!(fd >= 300);
        let cfg = PtySpawnConfig {
            argv: vec!["/bin/sh".into(), "-c".into(), "for f in /proc/self/fd/*; do echo \"fd:${f##*/}\"; done; echo listed; sleep 30".into()],
            cwd: PathBuf::from("/var/tmp"),
            cols: 120,
            rows: 40,
            env: BTreeMap::new(),
            env_strip: Vec::new(),
            allow_token_pool: false,
            init: None,
            supervise: None,
            run: 0,
            personal: false,
            inherit: Default::default(),
            job: None,
            gate: None,
        };
        let sess = PtyManager::new().spawn("t1".into(), "fds".into(), &cfg, None).expect("spawn pty");
        // SAFETY: the copy made above, ours to close (the terminal has started).
        unsafe { libc::close(fd) };
        let deadline = Instant::now() + Duration::from_secs(10);
        let mut text = String::new();
        while Instant::now() < deadline && !text.contains("listed") {
            std::thread::sleep(Duration::from_millis(50));
            text = sess.plain_text(40);
        }
        sess.terminate(Duration::from_millis(300));
        assert!(text.contains("listed"), "the terminal didn't start:\n{text}");
        assert!(!text.lines().any(|l| l.trim() == format!("fd:{fd}")), "the terminal had the daemon's descriptor {fd}:\n{text}");
    }

    #[test]
    fn adopted_pty_applies_first_explicit_8x16_resize_over_non_default_kernel_cell_pixels() {
        use std::os::fd::AsRawFd as _;
        let dir = super::scratch::TestDir::make("olo-pty-adopt-", "", usize::MAX, None);
        let cfg = PtySpawnConfig {
            argv: vec!["/bin/sh".into(), "-c".into(), "sleep 30".into()],
            cwd: dir.clone(),
            cols: 80,
            rows: 24,
            env: BTreeMap::new(),
            env_strip: Vec::new(),
            allow_token_pool: false,
            init: None,
            supervise: None,
            run: 0,
            personal: false,
            inherit: Default::default(),
            job: None,
            gate: None,
        };
        let mgr = PtyManager::new();
        let orig = mgr.spawn("t1".into(), "px".into(), &cfg, None).expect("spawn pty");
        // Set non-default 10x20 cell pixels before handoff.
        orig.resize(80, 24, 10, 20).expect("set 10x20 pixels");
        let mut entries = mgr.prepare_all_handoffs(&dir);
        assert_eq!(entries.len(), 1);
        entries[0].master_fd = unsafe { libc::dup(entries[0].master_fd) };
        let adopted = unsafe { PtySession::adopt(&entries[0], None, None, olo_rex_vt::DEFAULT_SCROLLBACK_LINES) }.expect("adopt pty");

        // Zero cell size on same cols/rows is a no-op and preserves existing kernel pixels.
        adopted.resize(80, 24, 0, 0).expect("resize with 0 cell px");
        let mut ws: libc::winsize = unsafe { std::mem::zeroed() };
        assert_eq!(unsafe { libc::ioctl(adopted.pty.master.as_raw_fd(), libc::TIOCGWINSZ as _, &mut ws) }, 0);
        assert_eq!((ws.ws_col, ws.ws_row, ws.ws_xpixel, ws.ws_ypixel), (80, 24, 800, 480));

        // First explicit 8x16 resize must not early-return; it updates kernel pixels to 640x384.
        adopted.resize(80, 24, 8, 16).expect("explicit 8x16 resize");
        assert_eq!(unsafe { libc::ioctl(adopted.pty.master.as_raw_fd(), libc::TIOCGWINSZ as _, &mut ws) }, 0);
        assert_eq!((ws.ws_col, ws.ws_row, ws.ws_xpixel, ws.ws_ypixel), (80, 24, 640, 384));

        adopted.terminate(Duration::from_millis(300));
    }
}
