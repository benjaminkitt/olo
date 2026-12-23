//! This computer's sound, on the device (design 4.12). While a device is
//! in the person's session and “Play sound on the other device” is
//! ticked, the computer's speakers are silent: every program's sound goes
//! to an output of Remote Desktop's own that plays nowhere here, made the
//! default. Once the device's sound channel has started, what reaches
//! that output is recorded and sent on as PCM. A device that asked for
//! sound to stay at the computer leaves it there; one that asked for
//! none, or opened no sound channel, still silences the room. Unticking
//! the box puts sound back at once, the connection going on. The
//! speakers' volume and mute are never touched. The login screen sends
//! no sound: none of this starts until the device is in the session.
//!
//! Each connection has one thread that does all of this, woken when what
//! it follows changes: the box, where the device is, the sound channel,
//! the sound server's streams. RDP's handlers only tell it, and never
//! wait. Sound comes back on every way out: the connection's end, the
//! service's ([`settle`]), and a crash: `olo-remote-desktop
//! --restore-sound` ([`restore`]), which the session runs as it starts,
//! the unit after it stops, and the service as it starts. Whoever has
//! the sound holds a lock beside its marker until it is back, so a
//! restore anywhere else leaves a live connection's sound alone, and a
//! connection that wants it waits until the one before (in this process
//! or the other copy) has given it back.

use std::{
    fs::{File, OpenOptions},
    io::Write as _,
    os::{
        fd::{AsFd as _, AsRawFd as _, FromRawFd as _, OwnedFd},
        unix::fs::OpenOptionsExt as _,
    },
    path::PathBuf,
    sync::{
        Arc, Condvar, Mutex, Weak,
        atomic::{AtomicBool, AtomicUsize, Ordering::SeqCst},
        mpsc::{TryRecvError, sync_channel},
    },
    time::{Duration, Instant},
};

use ironrdp_rdpsnd::{
    pdu::{AudioFormat, WaveFormat},
    server::{NegotiatedFormat, RdpsndError, RdpsndServerHandler, RdpsndServerMessage, RdpsndTransport},
};
use ironrdp_server::{ServerEvent, ServerEventSender, SoundServerFactory};
use olo_system::{
    audio,
    recording::{Capture, CaptureStart},
};
use serde::{Deserialize, Serialize};
use tokio::sync::{Semaphore, mpsc, watch};

use crate::session::{Session, SoundAt};

/// Remote Desktop's own output.
pub const OUTPUT: &str = "olo.remote-desktop";
/// Blocks of sound on their way to the device and not yet confirmed by
/// it, at most: those queued for the connection and those it has sent.
/// Past that, new sound is dropped rather than heard late.
const UNCONFIRMED: usize = 10;
/// Each block's length.
const BLOCK_MS: u32 = 20;

/// Where sound went before Remote Desktop took it, kept on disk until it
/// is put back (`~/.local/state/olo/remote-desktop/sound.json`).
#[derive(Serialize, Deserialize, Default, Clone)]
struct Marker {
    /// The default output it replaced ("": not known).
    default: String,
    /// Streams that played on another output than the default when they
    /// were moved, each to go back there.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    elsewhere: Vec<Elsewhere>,
}

/// A stream and the output it played on.
#[derive(Serialize, Deserialize, Clone, PartialEq, Eq)]
struct Elsewhere {
    /// The sound server's number for the stream, and what the stream
    /// said it is: a number given to another stream since isn't taken
    /// for this one.
    stream: u32,
    app: String,
    pid: Option<u32>,
    /// The output's name.
    output: String,
}

fn marker() -> PathBuf {
    olo_protocol::remote_desktop::kept_dir().join("sound.json")
}

impl Marker {
    /// The marker on disk; None when there is none. One that can't be
    /// read still says sound was taken.
    fn load() -> Option<Marker> {
        let text = std::fs::read(marker()).ok()?;
        Some(serde_json::from_slice(&text).unwrap_or_default())
    }

    /// Written whole: a crash in the middle leaves the one before.
    fn save(&self) -> Result<(), String> {
        let path = marker();
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
        }
        let text = serde_json::to_vec(self).map_err(|e| e.to_string())?;
        let new = path.with_extension("json.new");
        let mut f = File::create(&new).map_err(|e| format!("{}: {e}", new.display()))?;
        f.write_all(&text).and_then(|()| f.sync_all()).map_err(|e| format!("{}: {e}", new.display()))?;
        std::fs::rename(&new, &path).map_err(|e| format!("{}: {e}", path.display()))
    }
}

/// Remote Desktop's hold on the computer's sound: an exclusive lock on
/// `sound.lock`, beside the marker, from before the marker is written
/// until the sound is back and the marker gone. A restore (as a service
/// starts, or `--restore-sound`) finds it taken while another process
/// has the sound, and leaves that alone. A connection waits for whoever
/// has it, another connection of this process or the other copy's, to
/// give the sound back ([`Waiting`]).
struct Owner {
    file: File,
}

impl Owner {
    /// The lock's file (each open of it is a lock of its own, in this
    /// process too).
    fn open() -> Result<(File, PathBuf), String> {
        let path = olo_protocol::remote_desktop::kept_dir().join("sound.lock");
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
        }
        let file = OpenOptions::new().read(true).write(true).create(true).truncate(false).mode(0o600).open(&path).map_err(|e| format!("{}: {e}", path.display()))?;
        Ok((file, path))
    }

    /// The hold, without waiting; None while another has it.
    fn take() -> Result<Option<Owner>, String> {
        Owner::lock(libc::LOCK_EX | libc::LOCK_NB)
    }

    /// The hold, once whoever has it lets go.
    fn wait() -> Result<Owner, String> {
        Owner::lock(libc::LOCK_EX)?.ok_or_else(|| "the sound's lock".to_owned())
    }

    fn lock(how: libc::c_int) -> Result<Option<Owner>, String> {
        let (file, path) = Owner::open()?;
        loop {
            // SAFETY: flock on a file of our own, open until the Owner goes.
            if unsafe { libc::flock(file.as_raw_fd(), how) } == 0 {
                return Ok(Some(Owner { file }));
            }
            let e = std::io::Error::last_os_error();
            match e.raw_os_error() {
                Some(libc::EINTR) => {}
                Some(libc::EWOULDBLOCK) => return Ok(None),
                _ => return Err(format!("{}: {e}", path.display())),
            }
        }
    }
}

impl Drop for Owner {
    fn drop(&mut self) {
        // (Let go before the descriptor closes: whoever waits takes it.)
        // SAFETY: our own descriptor, still open.
        unsafe { libc::flock(self.file.as_raw_fd(), libc::LOCK_UN) };
    }
}

/// A connection waiting for the hold while another has it: a thread of
/// its own blocked on the lock, which costs nothing meanwhile and wakes
/// the sound thread once it has the hold. One a connection no longer
/// wants is let go as it comes.
struct Waiting(std::sync::mpsc::Receiver<Result<Owner, String>>);

impl Waiting {
    fn start(control: &Arc<Control>) -> Result<Waiting, String> {
        let (got, waiting) = sync_channel(1);
        let control = Arc::clone(control);
        std::thread::Builder::new()
            .name("rd-sound-wait".into())
            .spawn(move || {
                // (No one waiting any more: the hold goes with the message.)
                if got.send(Owner::wait()).is_ok() {
                    control.poke.poke();
                }
            })
            .map_err(|e| e.to_string())?;
        Ok(Waiting(waiting))
    }

    /// The hold, once it has come (None until then).
    fn came(&self) -> Option<Result<Owner, String>> {
        match self.0.try_recv() {
            Ok(got) => Some(got),
            Err(TryRecvError::Empty) => None,
            Err(TryRecvError::Disconnected) => Some(Err("waiting for the sound ended".into())),
        }
    }
}

/// The hold for a connection: at once when it's free. While another has
/// it, None, and the sound thread is woken once they have let go.
fn hold(waiting: &mut Option<Waiting>, control: &Arc<Control>) -> Result<Option<Owner>, String> {
    if let Some(w) = waiting {
        let came = w.came();
        if came.is_some() {
            *waiting = None;
        }
        return came.transpose();
    }
    if let Some(owner) = Owner::take()? {
        return Ok(Some(owner));
    }
    *waiting = Some(Waiting::start(control)?);
    Ok(None)
}

fn sound_server(e: impl std::fmt::Display) -> String {
    format!("the sound server: {e}")
}

/// Put sound back where the marker says, if Remote Desktop still has it
/// after a crash. Nothing to do when there's no marker, or while another
/// process (the unit, or the session's copy, with a device) has the sound
/// and will put it back itself.
pub fn restore() -> Result<(), String> {
    // (The usual case, at every start: nothing was left.)
    if !marker().exists() {
        return Ok(());
    }
    let Some(_owner) = Owner::take()? else { return Ok(()) };
    // (Read under the hold: the one who had it may have put it back.)
    let Some(was) = Marker::load() else { return Ok(()) };
    let path = marker();
    if !audio::Streams::open().and_then(|mut s| put_back(&mut s, &was, false)).map_err(sound_server)? {
        // (The next restore tries again: the marker stays.)
        eprintln!("olo-remote-desktop: not every stream is back where it played: {} stays", path.display());
        return Ok(());
    }
    std::fs::remove_file(&path).map_err(|e| format!("{}: {e}", path.display()))
}

/// Sound put back as `was` says: the output it replaced made the default
/// again if Remote Desktop's still is (a choice the person made since
/// stays), each stream on Remote Desktop's output moved back to the
/// output it was on if that is still there, else to the default (which
/// it then follows), and Remote Desktop's output taken away. A stream
/// kept in `was` that a give back before this one left elsewhere goes
/// back too. `live`: a connection's own, whose output may have been
/// taken away under it, so that the default now is one the sound server
/// fell back to (after a crash, the person may have chosen it since).
/// True once every stream kept is on its output again (or that output,
/// or the stream, has gone): the marker can go.
fn put_back(streams: &mut audio::Streams, was: &Marker, live: bool) -> audio::Result<bool> {
    let outputs = streams.outputs()?;
    let there = |name: &str| outputs.iter().any(|(_, n)| n == name);
    let index = |name: &str| outputs.iter().find(|(_, n)| n == name).map(|(i, _)| *i);
    let mut default = default_of(streams)?;
    let fell_back = default == OUTPUT || default.is_empty() || (live && !there(OUTPUT));
    if fell_back && !was.default.is_empty() && was.default != OUTPUT && was.default != default && there(&was.default) {
        // (The streams go back all the same.)
        if let Err(e) = audio::make_default_output_for_now(&was.default) {
            eprintln!("olo-remote-desktop: {} isn't the default again: {}", was.default, sound_server(e));
        }
        default.clone_from(&was.default);
    }
    let ours = index(OUTPUT);
    let mut moved = Vec::new();
    for s in streams.list()? {
        let back = was.elsewhere.iter().find(|e| e.stream == s.index && e.app == s.app && e.pid == s.pid).map(|e| e.output.as_str()).filter(|o| there(o));
        let to = match back {
            Some(output) => output,
            None if Some(s.output) == ours => &default,
            None => continue,
        };
        // (No default to follow: the output's removal sends it where the
        // sound server sends it.)
        if !to.is_empty() && to != OUTPUT && index(to) != Some(s.output) && streams.move_if_there(s.index, to)? {
            moved.push(s.index);
        }
    }
    // WirePlumber links a moved stream to its new output a moment later.
    // Remote Desktop's output taken away before then can leave the stream
    // linked to nothing, heard nowhere.
    let settled = streams.until(SETTLE_WITHIN, |s| Ok(s.list()?.iter().filter(|s| moved.contains(&s.index)).all(|s| Some(s.output) != ours && s.output != NOWHERE)));
    if let Err(e) = settled {
        eprintln!("olo-remote-desktop: the streams put back haven't all arrived: {}", sound_server(e));
    }
    audio::remove_output(OUTPUT)?;
    // (Looked at once it's done: a move the sound server refused, or one
    // that went somewhere else, leaves its stream where it isn't.)
    let (now, outputs) = (streams.list()?, streams.outputs()?);
    Ok(was.elsewhere.iter().all(|e| {
        let Some(s) = now.iter().find(|s| s.index == e.stream && s.app == e.app && s.pid == e.pid) else { return true };
        outputs.iter().find(|(_, n)| *n == e.output).is_none_or(|(i, _)| *i == s.output)
    }))
}

/// The output of a stream that's between two (the sound server's
/// invalid index).
const NOWHERE: u32 = u32::MAX;
/// How long the streams put back have to reach their outputs.
const SETTLE_WITHIN: Duration = Duration::from_secs(5);

/// The default output's name ("" while there is none: as the default
/// changes, PipeWire names it "@DEFAULT_SINK@" for a moment).
fn default_of(streams: &mut audio::Streams) -> audio::Result<String> {
    let name = streams.default_output()?;
    Ok(if name == "@DEFAULT_SINK@" { String::new() } else { name })
}

/// Sound threads still running, each putting sound back before it ends,
/// and what tells [`settle`] one has.
static RUNNING: (Mutex<usize>, Condvar) = (Mutex::new(0), Condvar::new());

/// One of [`RUNNING`], counted from before its thread starts.
struct Running;

impl Running {
    fn new() -> Running {
        *RUNNING.0.lock().unwrap() += 1;
        Running
    }
}

impl Drop for Running {
    fn drop(&mut self) {
        *RUNNING.0.lock().unwrap() -= 1;
        RUNNING.1.notify_all();
    }
}

/// Wait, at most `within`, until every connection's sound thread has put
/// the sound back: for the service as it exits, once its connections'
/// handlers have gone (which tells their threads), so the process
/// doesn't end with the room still silent.
pub fn settle(within: Duration) {
    let deadline = Instant::now() + within;
    let mut running = RUNNING.0.lock().unwrap();
    while *running > 0 {
        let Some(left) = deadline.checked_duration_since(Instant::now()) else { return };
        running = RUNNING.1.wait_timeout(running, left).unwrap().0;
    }
}

pub struct Sound {
    pub session: Arc<Session>,
}

impl ServerEventSender for Sound {
    fn set_sender(&mut self, sender: mpsc::UnboundedSender<ServerEvent>) {
        *self.session.events.lock().unwrap() = Some(sender);
    }
}

impl SoundServerFactory for Sound {
    fn build_backend(&self) -> Box<dyn RdpsndServerHandler> {
        Box::new(Handler::new(&self.session))
    }

    fn transport(&self) -> RdpsndTransport {
        RdpsndTransport::Dynamic
    }
}

/// 16-bit stereo PCM at 48 and 44.1 kHz: what every client plays.
fn formats() -> Vec<AudioFormat> {
    [48000u32, 44100]
        .into_iter()
        .map(|rate| AudioFormat { format: WaveFormat::PCM, n_channels: 2, n_samples_per_sec: rate, n_avg_bytes_per_sec: rate * 4, n_block_align: 4, bits_per_sample: 16, data: None })
        .collect()
}

/// An eventfd: written to wake the sound thread, which waits on it
/// beside the sound server's events.
struct Poke(OwnedFd);

impl Poke {
    fn new() -> std::io::Result<Poke> {
        // SAFETY: eventfd makes a descriptor, owned from here on.
        let fd = unsafe { libc::eventfd(0, libc::EFD_CLOEXEC | libc::EFD_NONBLOCK) };
        if fd < 0 {
            return Err(std::io::Error::last_os_error());
        }
        // SAFETY: the descriptor eventfd has made, owned by nothing else.
        Ok(Poke(unsafe { OwnedFd::from_raw_fd(fd) }))
    }

    fn poke(&self) {
        let one = 1u64;
        // SAFETY: eight bytes to our own eventfd.
        unsafe { libc::write(self.0.as_raw_fd(), std::ptr::from_ref(&one).cast(), 8) };
    }

    /// Empty it, before looking at what changed.
    fn take(&self) {
        let mut n = 0u64;
        // SAFETY: eight bytes from our own non-blocking eventfd.
        unsafe { libc::read(self.0.as_raw_fd(), std::ptr::from_mut(&mut n).cast(), 8) };
    }

    /// Wait until it's written to.
    fn wait(&self) {
        let mut fd = libc::pollfd { fd: self.0.as_raw_fd(), events: libc::POLLIN, revents: 0 };
        // SAFETY: one valid pollfd. (Interrupted: the caller looks again.)
        unsafe { libc::poll(&raw mut fd, 1, -1) };
    }
}

/// What a connection's handlers tell its sound thread, and what wakes it.
struct Control {
    told: Mutex<Told>,
    poke: Poke,
    /// Waves the device hasn't confirmed, as IronRDP counts them: those
    /// it has sent.
    unconfirmed: AtomicUsize,
}

#[derive(Default)]
struct Told {
    /// The device's sound channel started, at this rate; None before
    /// that and once it has stopped.
    rate: Option<u32>,
    /// The recording ended by itself, and why: the sound comes back.
    lost: Option<String>,
    /// The connection is over: the sound comes back and the thread ends.
    ended: bool,
}

impl Control {
    fn tell(&self, change: impl FnOnce(&mut Told)) {
        change(&mut self.told.lock().unwrap());
        self.poke.poke();
    }
}

/// The connection's handler: it tells the sound thread what the sound
/// channel does, and nothing more.
struct Handler {
    formats: Vec<AudioFormat>,
    /// The sound thread's (None: it couldn't start, and sound stays at the
    /// computer).
    control: Option<Arc<Control>>,
    /// What wakes the thread when the box or where the device is changes.
    follower: Option<tokio::task::JoinHandle<()>>,
}

impl Handler {
    fn new(session: &Arc<Session>) -> Handler {
        let mut handler = Handler { formats: formats(), control: None, follower: None };
        let control = match Poke::new() {
            Ok(poke) => Arc::new(Control { told: Mutex::default(), poke, unconfirmed: AtomicUsize::new(0) }),
            Err(e) => {
                eprintln!("olo-remote-desktop: sound stays here: {e}");
                return handler;
            }
        };
        let running = Running::new();
        let (for_thread, weak) = (Arc::clone(&control), Arc::downgrade(session));
        let started = std::thread::Builder::new().name("rd-sound".into()).spawn(move || {
            let _running = running;
            run(&for_thread, &weak);
        });
        if let Err(e) = started {
            eprintln!("olo-remote-desktop: sound stays here: {e}");
            return handler;
        }
        handler.follower = wake_on_changes(session, &control);
        handler.control = Some(control);
        handler
    }

    fn tell(&self, change: impl FnOnce(&mut Told)) {
        if let Some(c) = &self.control {
            c.tell(change);
        }
    }
}

/// What wakes the sound thread when the box is ticked or unticked, or
/// the device reaches the session. It holds no Session: it ends with it,
/// or with the handler.
fn wake_on_changes(session: &Session, control: &Arc<Control>) -> Option<tokio::task::JoinHandle<()>> {
    let runtime = tokio::runtime::Handle::try_current().ok()?;
    let (mut sound, mut place, mut at, control) = (session.sound.subscribe(), session.place.subscribe(), session.sound_at.subscribe(), Arc::clone(control));
    Some(runtime.spawn(async move {
        loop {
            tokio::select! {
                r = sound.changed() => if r.is_err() { return },
                r = place.changed() => if r.is_err() { return },
                r = at.changed() => if r.is_err() { return },
            }
            control.poke.poke();
        }
    }))
}

impl Drop for Handler {
    fn drop(&mut self) {
        if let Some(f) = self.follower.take() {
            f.abort();
        }
        self.tell(|t| t.ended = true);
    }
}

impl std::fmt::Debug for Handler {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Remote Desktop's sound")
    }
}

impl RdpsndServerHandler for Handler {
    fn get_formats(&self) -> &[AudioFormat] {
        &self.formats
    }

    fn choose_format<'a>(&mut self, common: &'a [NegotiatedFormat]) -> Option<&'a NegotiatedFormat> {
        common.first()
    }

    fn start(&mut self, format: &NegotiatedFormat) -> Result<(), Box<dyn RdpsndError>> {
        let rate = format.format().n_samples_per_sec;
        self.tell(|t| t.rate = Some(rate));
        Ok(())
    }

    fn stop(&mut self) {
        self.tell(|t| t.rate = None);
    }

    fn unconfirmed_waves_changed(&mut self, unconfirmed: usize) {
        if let Some(c) = &self.control {
            c.unconfirmed.store(unconfirmed, SeqCst);
        }
    }
}

/// What a connection wants of the sound now.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Want {
    /// Left at the computer.
    Here,
    /// The speakers silent, and sent at this rate once the device's sound
    /// channel has started (None: sent nowhere).
    Silent(Option<u32>),
    /// The connection is over.
    Ended,
}

fn wanted(session: &Session, control: &Control) -> Want {
    let told = control.told.lock().unwrap();
    if told.ended || session.stopping() {
        return Want::Ended;
    }
    let at = *session.sound_at.borrow();
    if session.desktop().is_none() || !*session.sound.borrow() || at == SoundAt::Computer {
        return Want::Here;
    }
    Want::Silent(told.rate.filter(|_| at == SoundAt::Device))
}

/// Tell the service whether the speakers are silent now, for the panel.
fn publish(session: &Weak<Session>, silent: bool) {
    if let Some(s) = session.upgrade() {
        s.speakers_silent.send_if_modified(|now| std::mem::replace(now, silent) != silent);
    }
}

/// The connection's sound thread: the sound where the box and the device
/// want it, until the connection ends; then put back. It holds the
/// Session only while it looks at it.
fn run(control: &Arc<Control>, session: &Weak<Session>) {
    let mut held: Option<Held> = None;
    // Another has the sound: it comes once they have given it back.
    let mut waiting: Option<Waiting> = None;
    // Given up until it's no longer wanted: the sound server lost the
    // output or the recording, or couldn't make them.
    let mut failed = false;
    loop {
        control.poke.take();
        let lost = control.told.lock().unwrap().lost.take();
        let want = session.upgrade().map_or(Want::Ended, |s| wanted(&s, control));
        if want == Want::Ended {
            break;
        }
        if want == Want::Here {
            failed = false;
        }
        if let Some(why) = lost {
            eprintln!("olo-remote-desktop: sound comes back here: {why}");
            failed = true;
        }
        let silent = match want {
            Want::Silent(rate) if !failed => Some(rate),
            _ => None,
        };
        if silent.is_none() {
            if let Some(h) = held.take() {
                h.give_back();
            }
            // (A hold that comes now is let go at once.)
            if waiting.as_ref().is_some_and(|w| w.came().is_some()) {
                waiting = None;
            }
        } else if held.is_none() {
            match hold(&mut waiting, control).and_then(|owner| owner.map_or(Ok(None), |owner| Held::take(owner, control, session))) {
                // (Taking it waits on the sound server: what's wanted is
                // looked at again before a stream moves or a wave is sent.)
                Ok(Some(h)) => {
                    held = Some(h);
                    continue;
                }
                Ok(None) => {}
                Err(e) => {
                    eprintln!("olo-remote-desktop: sound stays here: {e}");
                    failed = true;
                }
            }
        }
        if let (Some(h), Some(rate)) = (&mut held, silent)
            && let Err(e) = h.follow(rate, control, session)
        {
            eprintln!("olo-remote-desktop: sound comes back here: {e}");
            failed = true;
            if let Some(h) = held.take() {
                h.give_back();
            }
        }
        publish(session, held.as_ref().is_some_and(|h| h.silent));
        // Until something changes.
        let changed = match &mut held {
            Some(h) => h.streams.wait_or(control.poke.0.as_fd()).map(|_| ()),
            None => {
                control.poke.wait();
                Ok(())
            }
        };
        if let Err(e) = changed {
            eprintln!("olo-remote-desktop: sound comes back here: {}", sound_server(e));
            failed = true;
            if let Some(h) = held.take() {
                h.give_back();
            }
        }
    }
    if let Some(h) = held {
        h.give_back();
    }
    publish(session, false);
}

/// The sound, taken: the speakers silent until it's given back.
struct Held {
    streams: audio::Streams,
    /// What's on disk.
    marker: Marker,
    /// Remote Desktop's output, by the sound server's number.
    ours: u32,
    /// Every stream was on Remote Desktop's output when last listed.
    silent: bool,
    sending: Option<Sending>,
    /// Kept last: the hold goes once the sound is back.
    _owner: Owner,
}

impl Held {
    /// Take the sound: the marker first (so a crash from here on still
    /// puts it back), then Remote Desktop's output made and made the
    /// default. None if it's no longer wanted once the hold has come.
    fn take(owner: Owner, control: &Control, session: &Weak<Session>) -> Result<Option<Held>, String> {
        if !matches!(session.upgrade().map(|s| wanted(&s, control)), Some(Want::Silent(_))) {
            return Ok(None);
        }
        let mut streams = audio::Streams::open().map_err(sound_server)?;
        let now = default_of(&mut streams).map_err(sound_server)?;
        // (Remote Desktop's output already the default: a restore that
        // failed left it, and the marker it left knows where sound was. A
        // marker left otherwise has streams not yet back where they
        // played: they go back there all the same.)
        let marker = match Marker::load() {
            Some(m) if now == OUTPUT => m,
            kept => Marker { default: if now == OUTPUT { String::new() } else { now }, elsewhere: kept.map(|m| m.elsewhere).unwrap_or_default() },
        };
        marker.save()?;
        let made = (|| {
            audio::remove_output(OUTPUT).map_err(sound_server)?;
            audio::add_output(OUTPUT, olo_kit_base::words::tr("Remote Desktop")).map_err(sound_server)?;
            // (Silent either way: every stream is moved to it.)
            if let Err(e) = audio::make_default_output_for_now(OUTPUT) {
                eprintln!("olo-remote-desktop: Remote Desktop's output isn't the default: {}", sound_server(e));
            }
            streams.output(OUTPUT).map_err(sound_server)?.ok_or_else(|| "Remote Desktop's output didn't come".to_owned())
        })();
        match made {
            Ok(ours) => Ok(Some(Held { streams, marker, ours, silent: false, sending: None, _owner: owner })),
            Err(e) => {
                if audio::Streams::open().and_then(|mut s| put_back(&mut s, &marker, true)).is_ok_and(|back| back) {
                    let _ = std::fs::remove_file(self::marker());
                }
                Err(e)
            }
        }
    }

    /// Every stream on Remote Desktop's output, and sent at `rate` if the
    /// device takes sound: the recording started or stopped, and paused
    /// while nothing plays.
    fn follow(&mut self, rate: Option<u32>, control: &Arc<Control>, session: &Weak<Session>) -> Result<(), String> {
        let playing = self.take_all()?;
        if self.sending.as_ref().map(|s| s.rate) != rate {
            if let Some(s) = self.sending.take() {
                s.stop();
            }
            if let Some(rate) = rate {
                let session = session.upgrade().ok_or("the connection has gone")?;
                let events = session.events.lock().unwrap().clone().ok_or("the connection has gone")?;
                self.sending = Some(Sending::start(rate, control, events, session.sound.subscribe())?);
            }
        }
        if let Some(s) = &mut self.sending
            && s.paused == playing
        {
            s.capture.pause(!playing)?;
            s.paused = !playing;
        }
        Ok(())
    }

    /// Every stream moved to Remote Desktop's output, and whether any
    /// plays. A stream on another output than the default is kept in the
    /// marker first, to go back there; one that ends before it's moved is
    /// passed over. The room is silent once every one is there: one the
    /// sound server won't move (a program can ask for that) still plays
    /// where it is.
    fn take_all(&mut self) -> Result<bool, String> {
        let streams = self.streams.list().map_err(sound_server)?;
        let outputs = self.streams.outputs().map_err(sound_server)?;
        // (Taken away by someone else: the room would play again.)
        if !outputs.iter().any(|(i, n)| *i == self.ours && n == OUTPUT) {
            return Err("Remote Desktop's output went".into());
        }
        // (A stream between two outputs is left until it lands: where it
        // lands is where it played, to go back to.)
        let away: Vec<&audio::Stream> = streams.iter().filter(|s| s.output != self.ours && s.output != NOWHERE).collect();
        let mut elsewhere = self.marker.elsewhere.clone();
        elsewhere.retain(|e| streams.iter().any(|s| s.index == e.stream && s.app == e.app && s.pid == e.pid));
        // (Where it was first seen counts: the session manager may send a
        // stream somewhere else for a moment while it's moved.)
        for s in &away {
            let Some((_, output)) = outputs.iter().find(|(i, _)| *i == s.output) else { continue };
            if *output != self.marker.default && !elsewhere.iter().any(|e| e.stream == s.index) {
                elsewhere.push(Elsewhere { stream: s.index, app: s.app.clone(), pid: s.pid, output: output.clone() });
            }
        }
        if elsewhere != self.marker.elsewhere {
            self.marker.elsewhere = elsewhere;
            self.marker.save()?;
        }
        for s in &away {
            self.streams.move_if_there(s.index, OUTPUT).map_err(sound_server)?;
        }
        // (A stream moved now arrives as a change, and is looked at then.)
        self.silent = away.is_empty();
        Ok(streams.iter().any(|s| s.playing))
    }

    /// The sound put back where it was, and the hold let go.
    fn give_back(mut self) {
        if let Some(s) = self.sending.take() {
            s.stop();
        }
        // (A connection of its own: this one's may be what failed.)
        match audio::Streams::open().and_then(|mut s| put_back(&mut s, &self.marker, true)) {
            Ok(true) => {
                if let Err(e) = std::fs::remove_file(marker())
                    && e.kind() != std::io::ErrorKind::NotFound
                {
                    eprintln!("olo-remote-desktop: {}: {e}", marker().display());
                }
            }
            // (The marker stays, for `--restore-sound` and the next
            // connection.)
            Ok(false) => eprintln!("olo-remote-desktop: not every stream is back where it played: {} stays", marker().display()),
            Err(e) => eprintln!("olo-remote-desktop: sound couldn't be put back: {}", sound_server(e)),
        }
    }
}

/// Remote Desktop's output recorded and sent to the device, until stopped.
struct Sending {
    rate: u32,
    capture: Capture,
    /// Its waves still wanted: false once it stops, so those the
    /// connection hasn't sent yet are dropped.
    on: Arc<AtomicBool>,
    paused: bool,
}

impl Sending {
    /// `sound`: the box, whose untick drops the waves not sent yet at
    /// once, before the sound thread has heard of it.
    fn start(rate: u32, control: &Arc<Control>, events: mpsc::UnboundedSender<ServerEvent>, sound: watch::Receiver<bool>) -> Result<Sending, String> {
        let on = Arc::new(AtomicBool::new(true));
        // A place for each wave queued for the connection and not yet
        // sent, given back as it's sent or dropped.
        let queue = Arc::new(Semaphore::new(UNCONFIRMED));
        let (waves_on, lost_on, counted, told) = (Arc::clone(&on), Arc::clone(&on), Arc::clone(control), Arc::clone(control));
        let mut frames: u64 = 0;
        let got = move |samples: &[f32]| {
            let ts = (frames * 1000 / u64::from(rate)) as u32;
            frames += samples.len() as u64 / 2;
            // (Those queued and those sent count alike, from the moment
            // they are queued.)
            let queued = UNCONFIRMED - queue.available_permits();
            if queued + counted.unconfirmed.load(SeqCst) >= UNCONFIRMED {
                return;
            }
            let Ok(permit) = Arc::clone(&queue).try_acquire_owned() else { return };
            let mut data = Vec::with_capacity(samples.len() * 2);
            for s in samples {
                data.extend_from_slice(&((s.clamp(-1.0, 1.0) * 32767.0) as i16).to_le_bytes());
            }
            let (on, sound) = (Arc::clone(&waves_on), sound.clone());
            let is_current = Box::new(move || on.load(SeqCst) && *sound.borrow());
            let _ = events.send(ServerEvent::RdpsndWithValidity { message: RdpsndServerMessage::Wave(data, ts), permit: Some(permit), is_current });
        };
        // (Its reason speaks of a microphone: not the one given here.)
        let lost = move |_why: String| {
            if lost_on.load(SeqCst) {
                told.tell(|t| {
                    t.lost.get_or_insert_with(|| "the recording of Remote Desktop's output ended".into());
                });
            }
        };
        let monitor = format!("{OUTPUT}.monitor");
        let capture = Capture::start_fixed_for("Olo Remote Desktop", &CaptureStart::default(), &monitor, 2, rate, BLOCK_MS, "Remote Desktop", got, lost)?;
        Ok(Sending { rate, capture, on, paused: false })
    }

    fn stop(self) {
        self.on.store(false, SeqCst);
        drop(self.capture);
    }
}

/// In a private sound server only (`tools/dev/pw-sandbox DIR start`, then
/// `eval "$(tools/dev/pw-sandbox DIR env)"; cargo test -p
/// olo-remote-desktop sound -- --ignored --test-threads=1`).
#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::session::Place;
    use olo_protocol::remote_desktop::Device;
    use olo_system::recording::Player;
    use std::path::Path;

    const HANG_GUARD: Duration = Duration::from_secs(75);

    /// One live sound test at a time, in every file of the crate: they
    /// share the sound server, Remote Desktop's output and its marker.
    static ONE: Mutex<()> = Mutex::new(());

    /// Only in a private sound server, one test at a time: nothing here
    /// touches the person's own sound, or their state.
    pub(crate) fn sandboxed() -> std::sync::MutexGuard<'static, ()> {
        if let Err(e) = audio::sandbox() {
            panic!("{e}");
        }
        ONE.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Wait until the sound server shows `ok` (WirePlumber makes a new
    /// default the default a moment after it's asked).
    fn until(what: &str, ok: impl Fn(&mut audio::Streams) -> bool + Send + 'static) {
        let (done, finished) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let mut streams = audio::Streams::open().unwrap();
            while !ok(&mut streams) {
                streams.wait().unwrap();
            }
            let _ = done.send(());
        });
        finished.recv_timeout(HANG_GUARD).unwrap_or_else(|e| panic!("waiting for {what}: {e}"));
    }

    fn device() -> Device {
        Device { name: "test".into(), network: "Ethernet".into() }
    }

    fn runtime() -> tokio::runtime::Runtime {
        tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap()
    }

    /// The output `index` plays on, by name (None for a moment while
    /// it's moved, or its output taken away).
    fn on(streams: &mut audio::Streams, index: u32) -> Option<String> {
        let output = streams.list().unwrap().into_iter().find(|s| s.index == index)?.output;
        streams.outputs().unwrap().into_iter().find(|(i, _)| *i == output).map(|(_, name)| name)
    }

    /// Design 4.12 and invariant 16: with the box ticked, a device that
    /// asked for no sound still silences the room, a stream playing on
    /// Remote Desktop's output. A restore elsewhere meanwhile (another
    /// copy's start, `--restore-sound`) leaves it alone. Unticked during
    /// the connection, the sound comes back at once: the speakers the
    /// default again, Remote Desktop's output gone.
    #[test]
    #[ignore = "live: a private sound server (tools/dev/pw-sandbox)"]
    fn the_box_silences_the_room_until_it_is_unticked() {
        let _sandbox = sandboxed();
        let mut streams = audio::Streams::open().unwrap();
        let speakers = streams.default_output().unwrap();
        let before: Vec<u32> = streams.list().unwrap().iter().map(|s| s.index).collect();
        // (Longer than the test: the stream stays.)
        let tone: Arc<[f32]> = vec![0.1; 48_000 * 60].into();
        let _playing = Player::start_to(None, vec![tone], 0, 0).unwrap();
        let playing = streams.list().unwrap().into_iter().find(|s| !before.contains(&s.index)).unwrap().index;

        runtime().block_on(async {
            let session = Session::new(device(), true, false).unwrap();
            session.sound_at.send_replace(SoundAt::Nowhere);
            let handler = Handler::new(&session);
            let mut silent = session.speakers_silent.subscribe();
            session.place.send_replace(Place::Desktop(None));
            tokio::time::timeout(HANG_GUARD, silent.wait_for(|s| *s)).await.expect("hit the hang guard waiting for the room to go silent").unwrap();
            until("the stream on Remote Desktop's output, the default", move |s| s.default_output().unwrap() == OUTPUT && on(s, playing).as_deref() == Some(OUTPUT));

            restore().unwrap();
            assert!(marker().exists(), "a restore took a live connection's sound");
            assert_eq!(audio::Streams::open().unwrap().default_output().unwrap(), OUTPUT);

            session.follow(false, false);
            tokio::time::timeout(HANG_GUARD, silent.wait_for(|s| !*s)).await.expect("hit the hang guard waiting for the sound to come back").unwrap();
            let back = speakers.clone();
            until("the speakers the default again", move |s| s.default_output().unwrap() == back && s.output(OUTPUT).unwrap().is_none());
            assert!(!marker().exists());
            drop(handler);
        });
    }

    /// A device whose sound channel has started gets what plays. If
    /// Remote Desktop's output is taken away under it, the sending ends
    /// and the sound comes back to the speakers.
    #[test]
    #[ignore = "live: a private sound server (tools/dev/pw-sandbox)"]
    fn the_device_hears_what_plays_until_the_output_goes() {
        let _sandbox = sandboxed();
        let speakers = audio::Streams::open().unwrap().default_output().unwrap();
        runtime().block_on(async {
            let session = Session::new(device(), true, false).unwrap();
            let (tx, mut events) = mpsc::unbounded_channel();
            *session.events.lock().unwrap() = Some(tx);
            let handler = Handler::new(&session);
            let mut silent = session.speakers_silent.subscribe();
            session.place.send_replace(Place::Desktop(None));
            // (What the channel's start tells it.)
            handler.tell(|t| t.rate = Some(48000));
            tokio::time::timeout(HANG_GUARD, silent.wait_for(|s| *s)).await.expect("hit the hang guard waiting for the room to go silent").unwrap();
            until("Remote Desktop's output the default", |s| s.default_output().unwrap() == OUTPUT);
            let tone: Arc<[f32]> = (0..48_000 * 60).map(|i| 0.3 * (i as f32 / 20.0).sin()).collect();
            let music = Player::start_to(None, vec![tone], 0, 0).unwrap();
            let heard = tokio::time::timeout(HANG_GUARD, async {
                loop {
                    match events.recv().await {
                        Some(ServerEvent::RdpsndWithValidity { message: RdpsndServerMessage::Wave(data, _), is_current, .. }) if is_current() && data.iter().any(|b| *b != 0) => return,
                        Some(_) => {}
                        None => panic!("the events ended"),
                    }
                }
            });
            heard.await.expect("hit the hang guard waiting for sound to reach the device");
            // (Gone before its output: WirePlumber would send the next
            // stream of this program where it sent this one.)
            drop(music);

            audio::remove_output(OUTPUT).unwrap();
            tokio::time::timeout(HANG_GUARD, silent.wait_for(|s| !*s)).await.expect("hit the hang guard waiting for the sound to come back").unwrap();
            let back = speakers.clone();
            until("the speakers the default again", move |s| s.default_output().unwrap() == back);
            assert!(!marker().exists());
            drop(handler);
        });
    }

    /// Unticking the box stops the sound reaching the device at once: a
    /// wave recorded before it and not yet sent is dropped as the box is
    /// unticked, before the sound thread has heard of it.
    #[test]
    #[ignore = "live: a private sound server (tools/dev/pw-sandbox)"]
    fn unticking_the_box_drops_the_waves_not_yet_sent() {
        let _sandbox = sandboxed();
        runtime().block_on(async {
            let session = Session::new(device(), true, false).unwrap();
            let (tx, mut events) = mpsc::unbounded_channel();
            *session.events.lock().unwrap() = Some(tx);
            let handler = Handler::new(&session);
            let mut silent = session.speakers_silent.subscribe();
            session.place.send_replace(Place::Desktop(None));
            handler.tell(|t| t.rate = Some(48000));
            tokio::time::timeout(HANG_GUARD, silent.wait_for(|s| *s)).await.expect("hit the hang guard waiting for the room to go silent").unwrap();
            let tone: Arc<[f32]> = (0..48_000 * 60).map(|i| 0.3 * (i as f32 / 20.0).sin()).collect();
            let music = Player::start_to(None, vec![tone], 0, 0).unwrap();
            let waiting = tokio::time::timeout(HANG_GUARD, async {
                loop {
                    match events.recv().await {
                        Some(ServerEvent::RdpsndWithValidity { message: RdpsndServerMessage::Wave(data, _), is_current, .. }) if is_current() && data.iter().any(|b| *b != 0) => return is_current,
                        Some(_) => {}
                        None => panic!("the events ended"),
                    }
                }
            });
            let still_wanted = waiting.await.expect("hit the hang guard waiting for sound to reach the device");

            // (Nothing awaited in between: the sound thread hasn't heard.)
            session.follow(false, false);
            assert!(!still_wanted(), "a wave recorded before the box was unticked was still to be sent");
            drop(music);
            tokio::time::timeout(HANG_GUARD, silent.wait_for(|s| !*s)).await.expect("hit the hang guard waiting for the sound to come back").unwrap();
            until("Remote Desktop's output gone", |s| s.output(OUTPUT).unwrap().is_none());
            drop(handler);
        });
    }

    /// A program can ask that its stream never be moved. It goes on
    /// playing on the speakers, and the panel isn't told the room is
    /// silent while it does; once it ends, it is.
    #[test]
    #[ignore = "live: a private sound server (tools/dev/pw-sandbox)"]
    fn a_stream_that_wont_move_keeps_the_room_from_being_silent() {
        let _sandbox = sandboxed();
        let mut streams = audio::Streams::open().unwrap();
        let speakers = streams.default_output().unwrap();
        runtime().block_on(async {
            let session = Session::new(device(), true, false).unwrap();
            session.sound_at.send_replace(SoundAt::Nowhere);
            let handler = Handler::new(&session);
            let mut silent = session.speakers_silent.subscribe();
            session.place.send_replace(Place::Desktop(None));
            tokio::time::timeout(HANG_GUARD, silent.wait_for(|s| *s)).await.expect("hit the hang guard waiting for the room to go silent").unwrap();
            until("Remote Desktop's output the default", |s| s.default_output().unwrap() == OUTPUT);

            let before: Vec<u32> = streams.list().unwrap().iter().map(|s| s.index).collect();
            let tone: Arc<[f32]> = vec![0.1; 48_000 * 60].into();
            let pinned = Player::start_pinned_to(&speakers, vec![tone]).unwrap();
            let index = streams.list().unwrap().into_iter().find(|s| !before.contains(&s.index)).unwrap().index;
            tokio::time::timeout(HANG_GUARD, silent.wait_for(|s| !*s)).await.expect("hit the hang guard: the panel says the room is silent while a stream plays on the speakers").unwrap();
            assert_eq!(on(&mut streams, index), Some(speakers.clone()), "the stream that won't move isn't on the speakers");

            drop(pinned);
            tokio::time::timeout(HANG_GUARD, silent.wait_for(|s| *s)).await.expect("hit the hang guard waiting for the room to be silent once the stream ended").unwrap();
            session.follow(false, false);
            tokio::time::timeout(HANG_GUARD, silent.wait_for(|s| !*s)).await.expect("hit the hang guard waiting for the sound to come back").unwrap();
            let back = speakers.clone();
            until("the speakers the default again", move |s| s.default_output().unwrap() == back && s.output(OUTPUT).unwrap().is_none());
            drop(handler);
        });
    }

    /// The other copy of the service still has the sound as a device
    /// comes (the unit, putting it back after its device left): the new
    /// connection waits for it, and silences the room once it has been
    /// given back. (Before, it gave up, and the sound stayed here for the
    /// whole connection.)
    #[test]
    #[ignore = "live: a private sound server (tools/dev/pw-sandbox)"]
    fn a_connection_gets_the_sound_once_the_other_copy_gives_it_back() {
        let _sandbox = sandboxed();
        // The other copy's hold: the lock, on a descriptor of its own.
        let (other, path) = Owner::open().unwrap();
        // SAFETY: flock on our own descriptor.
        assert_eq!(unsafe { libc::flock(other.as_raw_fd(), libc::LOCK_EX) }, 0);
        let tried = Closed::watch(&path);
        runtime().block_on(async {
            let session = Session::new(device(), true, false).unwrap();
            session.sound_at.send_replace(SoundAt::Nowhere);
            let handler = Handler::new(&session);
            let mut silent = session.speakers_silent.subscribe();
            session.place.send_replace(Place::Desktop(None));
            // (A try at the lock that finds it taken closes the file again.)
            tokio::task::spawn_blocking(move || tried.wait("the connection's try at the sound")).await.unwrap();
            assert!(!*silent.borrow());

            drop(other);
            tokio::time::timeout(HANG_GUARD, silent.wait_for(|s| *s)).await.expect("hit the hang guard waiting for the room to go silent once the sound was given back").unwrap();
            assert!(marker().exists());
            session.follow(false, false);
            tokio::time::timeout(HANG_GUARD, silent.wait_for(|s| !*s)).await.expect("hit the hang guard waiting for the sound to come back").unwrap();
            until("Remote Desktop's output gone", |s| s.output(OUTPUT).unwrap().is_none());
            assert!(!marker().exists());
            drop(handler);
        });
    }

    /// A give back that couldn't put a stream on the output it played on
    /// (the sound server refused the move, or sent it somewhere else)
    /// keeps the marker. The next restore (`--restore-sound`, a service's
    /// start) puts the stream back there, and then the marker goes.
    #[test]
    #[ignore = "live: a private sound server (tools/dev/pw-sandbox)"]
    fn the_next_restore_puts_back_a_stream_left_elsewhere() {
        const OTHER: &str = "olo.test-other";
        let _sandbox = sandboxed();
        let mut streams = audio::Streams::open().unwrap();
        let speakers = streams.default_output().unwrap();
        audio::add_output(OTHER, "Other").unwrap();
        let before: Vec<u32> = streams.list().unwrap().iter().map(|s| s.index).collect();
        let tone: Arc<[f32]> = vec![0.1; 48_000 * 60].into();
        let music = Player::start_to(Some(OTHER), vec![tone], 0, 0).unwrap();
        let stream = streams.list().unwrap().into_iter().find(|s| !before.contains(&s.index)).unwrap();
        let index = stream.index;
        until("the stream on the other output", move |s| on(s, index).as_deref() == Some(OTHER));
        // Where a give back that went wrong left it: on the speakers, and
        // in the marker it kept.
        streams.move_to(index, &speakers).unwrap();
        let there = speakers.clone();
        until("the stream on the speakers", move |s| on(s, index) == Some(there.clone()));
        Marker { default: speakers, elsewhere: vec![Elsewhere { stream: index, app: stream.app, pid: stream.pid, output: OTHER.into() }] }.save().unwrap();

        restore().unwrap();
        until("the stream back on the output it played on", move |s| on(s, index).as_deref() == Some(OTHER));
        assert!(!marker().exists(), "the marker outlived the restore that put everything back");
        drop(music);
        audio::remove_output(OTHER).unwrap();
    }

    /// Closes of a file opened to write: a try at the sound's lock that
    /// finds it taken opens the lock's file and closes it again.
    struct Closed(OwnedFd);

    impl Closed {
        fn watch(path: &Path) -> Closed {
            use std::os::unix::ffi::OsStrExt as _;
            // SAFETY: inotify_init1 makes a descriptor, owned from here on.
            let fd = unsafe { libc::inotify_init1(libc::IN_CLOEXEC) };
            assert!(fd >= 0, "{}", std::io::Error::last_os_error());
            // SAFETY: the descriptor inotify_init1 made.
            let fd = unsafe { OwnedFd::from_raw_fd(fd) };
            let name = std::ffi::CString::new(path.as_os_str().as_bytes()).unwrap();
            // SAFETY: our own inotify descriptor and a NUL-ended path.
            assert!(unsafe { libc::inotify_add_watch(fd.as_raw_fd(), name.as_ptr(), libc::IN_CLOSE_WRITE) } >= 0, "{}", std::io::Error::last_os_error());
            Closed(fd)
        }

        fn wait(self, what: &str) {
            let mut fd = libc::pollfd { fd: self.0.as_raw_fd(), events: libc::POLLIN, revents: 0 };
            loop {
                // SAFETY: one valid pollfd.
                match unsafe { libc::poll(&raw mut fd, 1, HANG_GUARD.as_millis() as libc::c_int) } {
                    1 => return,
                    0 => panic!("hit the hang guard waiting for {what}"),
                    _ if std::io::Error::last_os_error().kind() == std::io::ErrorKind::Interrupted => {}
                    _ => panic!("{}", std::io::Error::last_os_error()),
                }
            }
        }
    }
}
