//! The PipeWire side: the processed source ([`NODE`]), and while something
//! records from it, the microphone it listens to and (for echo
//! cancellation) what the speakers play. All on one thread: PipeWire's
//! loop; the sound itself on PipeWire's real-time thread.
//!
//! The source keeps its node across microphone and settings changes and
//! when a capture is repaired. Captures run while a recording app is
//! linked to the source.
//!
//! Nothing waits that needn't (Ben, 2026-11-07, of 40 ms: "we need that to
//! be way more optimized so that it is not introducing any kind of
//! noticeable lag"), as PipeWire's own echo-cancel does it: the captures
//! and the source are one group (`node.group`: one driver, one clock, so
//! nothing drifts), the source is triggered (`StreamFlags::TRIGGER`) from
//! the microphone's process once its frames are done, and for calls the
//! graph runs a frame a cycle (`node.force-quantum` 480, while something
//! records), so nothing is held back for the frames' fit. With a quantum
//! that doesn't fit the frames (another program forcing its own) only its
//! misfit is held (`misfit`), exactly, from the start.
//!
//! Triggered, the source gives each cycle's frames in that cycle: an app
//! that records through Pulse (Chrome's, every call app's: scheduled in
//! the cycle) gets the voice 0 ms behind the microphone with the
//! processing off, the noise model's own delay with it on (10 ms the
//! low-delay one, 30 DeepFilterNet3). Only a client PipeWire schedules
//! asynchronously (pw-record) reads it a cycle late, as it reads any
//! source that isn't a device. Measured by tools/dev/voice-latency (a
//! synchronous probe, speech cross-correlated; 2026-11-07): 0.0, 10.0
//! and 30.0 ms. (An earlier pw-record probe had said 10 ms more of each,
//! and so had this service.)

use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet, VecDeque};
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering::Relaxed};
use std::time::{Duration, Instant};

use olo_protocol::voice::{Mode, NODE, Settings, gain};
use olo_sync::Mutex;
use olo_voice::{FRAME, RATE, SpeechLevel, Voice};
use pipewire as pw;
use pw::{properties::properties, spa};

/// What the engine does.
#[derive(Debug, Clone, PartialEq)]
pub struct Config {
    /// The microphone's node name.
    pub microphone: String,
    /// What the microphone is called ("AirPods"): the source is named
    /// after it (`description`), so it's told apart from the microphone
    /// itself wherever devices are listed.
    pub label: String,
    /// The speakers' node name, when echo is to be cancelled.
    pub speakers: Option<String>,
    pub settings: Settings,
    /// The microphone's boost (dB; `olo_protocol::voice::Boosts`).
    pub boost_db: f32,
}

impl Config {
    /// The source's name: "AirPods Pro Microphone (Voice Processing)", as
    /// programs list it (`olo_system::audio::listed_name`: an AirPods one
    /// joined, so Chrome shows it whole).
    pub fn description(&self) -> String {
        let label = if self.label.trim().is_empty() { "Microphone" } else { self.label.trim() };
        olo_system::audio::listed_name(&format!("{label} (Voice Processing)"))
    }

    /// The buffering around the processing: the graph's quantum asked for
    /// (samples), whether it's forced (calls: a frame a cycle), and what
    /// the source keeps ahead beyond what the quantum's fit needs.
    fn buffering(&self) -> (u32, bool, usize) {
        match self.settings.mode {
            Mode::Calls => (FRAME as u32, true, 0),
            // (Not to the millisecond: a long quantum, a margin of frames.)
            Mode::Recording => (2048, false, 4 * FRAME),
        }
    }

    fn latency(&self) -> String {
        format!("{}/{RATE}", self.buffering().0)
    }
}

/// What the source must hold back for `quantum` samples a cycle when
/// frames of `FRAME` come as the microphone's samples make them, so it
/// never runs dry, which is what it delays the sound by: nothing when
/// the frames fit the quantum (a multiple), else the most a frame can be
/// short of done at a cycle's end, `FRAME - gcd(quantum, FRAME)` (448
/// samples for any power of two). Held from the start (silence before
/// the sound), the frames done never fall short of a quantum: each cycle
/// adds a quantum and takes one, so what's held stays, and the samples
/// not yet a frame are at most that.
fn misfit(quantum: usize) -> usize {
    let q = quantum.max(1);
    if q % FRAME == 0 { 0 } else { FRAME - gcd(q, FRAME) }
}

fn gcd(a: usize, b: usize) -> usize {
    if b == 0 { a } else { gcd(b, a % b) }
}

/// The source, to trigger from the microphone's process once its frames
/// are done (null until it's made).
type Trigger = Arc<std::sync::atomic::AtomicPtr<pw::sys::pw_stream>>;

/// What the engine has been doing, for the state file.
#[derive(Debug, Default)]
pub struct Stats {
    pub ready: AtomicBool,
    pub active: AtomicBool,
    pub frames: AtomicU64,
    pub frame_ns: AtomicU64,
    pub dropouts: AtomicU64,
    /// What it delays the sound by in all: the processing's, and what the
    /// source holds for the quantum it runs at.
    pub latency_samples: AtomicU32,
    /// The graph's quantum, as the source last ran (samples; 0 not yet).
    pub quantum: AtomicU32,
    /// How loud a voice comes in from the microphone, before the boost
    /// (`SpeechLevel`), with which microphone it was: [`speech`]'s packing
    /// (0 until one was heard). One word, so a level is never read with
    /// another microphone's name.
    pub speech: AtomicU64,
}

impl Stats {
    /// The voice's level (dB of full scale) heard from `microphone`, if
    /// one was.
    pub fn speech_db(&self, microphone: &str) -> Option<f32> {
        let packed = self.speech.load(Relaxed);
        (packed != 0 && (packed >> 32) as u32 == tag(microphone)).then(|| f32::from_bits(packed as u32))
    }
}

/// A microphone's name, shortened to a word (FNV-1a; never 0) for
/// [`Stats::speech`].
fn tag(microphone: &str) -> u32 {
    microphone.bytes().fold(0x811c_9dc5u32, |h, b| (h ^ b as u32).wrapping_mul(0x0100_0193)) | 1
}

/// `db` heard from the microphone tagged `tag`, as [`Stats::speech`] keeps it.
fn speech(tag: u32, db: f32) -> u64 {
    (tag as u64) << 32 | db.to_bits() as u64
}

pub enum Message {
    Reconfigure(Box<Config>),
    Quit,
}

pub enum Notice {
    Changed,
    Exited(String),
}

pub struct Engine {
    tx: pw::channel::Sender<Message>,
    thread: Option<std::thread::JoinHandle<()>>,
    pub stats: Arc<Stats>,
}

impl Engine {
    pub fn start(config: Config, notify: impl Fn(Notice) + Send + 'static) -> Engine {
        let (tx, rx) = pw::channel::channel();
        let stats = Arc::new(Stats::default());
        let s = stats.clone();
        let thread = std::thread::Builder::new()
            .name("pipewire".into())
            .spawn(move || {
                let notify = Rc::new(notify);
                if let Err(e) = run(config, rx, s, {
                    let notify = notify.clone();
                    move || notify(Notice::Changed)
                }) {
                    tracing::warn!("voice: {e}");
                    notify(Notice::Exited(e));
                }
            })
            .expect("thread");
        Engine { tx, thread: Some(thread), stats }
    }

    pub fn reconfigure(&self, config: Config) {
        let _ = self.tx.send(Message::Reconfigure(Box::new(config)));
    }
}

impl Drop for Engine {
    fn drop(&mut self) {
        let _ = self.tx.send(Message::Quit);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

/// The processing between the captures and the source.
struct Processing {
    voice: Voice,
    /// Samples not yet a whole frame.
    mic: Vec<f32>,
    far: Vec<f32>,
    /// Processed, waiting for the source.
    out: VecDeque<f32>,
    /// What the source keeps ahead beyond its quantum's fit (recording's
    /// margin).
    extra: usize,
    /// The quantum the source last ran at (0: to find out, and hold
    /// back for), and what it holds back for it (`misfit`).
    quantum: usize,
    hold: usize,
    /// The microphone's boost, as a gain (1: none).
    gain: f32,
    /// How loud a voice comes in from it ([`Stats::speech`]), and its tag.
    speech: SpeechLevel,
    tag: u32,
}

impl Processing {
    fn new(config: &Config) -> Result<Processing, String> {
        let mut settings = config.settings;
        settings.echo_cancellation &= config.speakers.is_some();
        let voice = Voice::new(settings)?;
        Ok(Processing {
            voice,
            mic: Vec::with_capacity(4096),
            far: Vec::with_capacity(4096),
            out: VecDeque::with_capacity(16384),
            extra: config.buffering().2,
            quantum: 0,
            hold: 0,
            gain: gain(config.boost_db),
            speech: SpeechLevel::default(),
            tag: tag(&config.microphone),
        })
    }

    fn reset(&mut self) {
        self.voice.reset_peak_limits();
        self.mic.clear();
        self.far.clear();
        self.out.clear();
        self.quantum = 0;
    }

    /// What it delays the sound by, in samples: the processing's, and
    /// what the source holds for its quantum (as an app recording through
    /// Pulse gets it: in the cycle the microphone's frames came in).
    fn latency(&self) -> u32 {
        (self.voice.latency_samples() + self.hold + self.extra) as u32
    }
}

/// The quantum the source forces on the graph while something records
/// from it: calls a frame a cycle, so nothing waits; "0" forces none.
fn force_quantum(config: &Config) -> String {
    let (quantum, force, _) = config.buffering();
    if force { quantum.to_string() } else { "0".into() }
}

/// One group for the captures and the source: one driver, one clock (so
/// nothing drifts and the source can be fed in the cycle its frames came
/// in), and never linked to each other.
const GROUP: &str = "olo-voice";

fn format_param() -> Result<Vec<u8>, String> {
    let mut info = spa::param::audio::AudioInfoRaw::new();
    info.set_format(spa::param::audio::AudioFormat::F32LE);
    info.set_rate(RATE);
    info.set_channels(1);
    let mut position = [0; spa::param::audio::MAX_CHANNELS];
    position[0] = spa::sys::SPA_AUDIO_CHANNEL_MONO;
    info.set_position(position);
    Ok(pw::spa::pod::serialize::PodSerializer::serialize(
        std::io::Cursor::new(Vec::new()),
        &pw::spa::pod::Value::Object(pw::spa::pod::Object { type_: spa::sys::SPA_TYPE_OBJECT_Format, id: spa::sys::SPA_PARAM_EnumFormat, properties: info.into() }),
    )
    .map_err(|e| format!("{e:?}"))?
    .0
    .into_inner())
}

/// A buffer's bytes as samples (PipeWire's buffers are aligned for them).
fn samples(bytes: &[u8]) -> &[f32] {
    // SAFETY: f32 has no invalid bit patterns.
    let (head, s, _) = unsafe { bytes.align_to::<f32>() };
    debug_assert!(head.is_empty());
    s
}

fn samples_mut(bytes: &mut [u8]) -> &mut [f32] {
    // SAFETY: as above.
    let (head, s, _) = unsafe { bytes.align_to_mut::<f32>() };
    debug_assert!(head.is_empty());
    s
}

struct CaptureFactory {
    core: pw::core::CoreRc,
    processing: Arc<Mutex<Processing>>,
    stats: Arc<Stats>,
    trigger: Trigger,
    changed: Rc<Cell<bool>>,
}

struct CaptureLink {
    active: Rc<Cell<bool>>,
    _listener: pw::link::LinkListener,
    _proxy: pw::link::Link,
}

struct CaptureStream {
    links: HashMap<u32, CaptureLink>,
    _listener: pw::stream::StreamListener<()>,
    stream: pw::stream::StreamRc,
}

/// Give the policy manager time to make a link or finish a profile change.
const LINK_GRACE: Duration = Duration::from_secs(1);
const MAX_RETRY: Duration = Duration::from_secs(8);

struct Capture {
    target: String,
    monitor: bool,
    stream: Option<CaptureStream>,
    retry_at: Option<Instant>,
    retry_delay: Duration,
}

impl Capture {
    fn open(&mut self, factory: &CaptureFactory, config: &Config, active: bool) {
        match capture(factory, &self.target, self.monitor, &config.latency()) {
            Ok(stream) => {
                if active {
                    let _ = stream.stream.set_active(true);
                }
                self.stream = Some(stream);
            }
            Err(e) => tracing::warn!("voice: capture from {}: {e}", self.target),
        }
    }

    fn reset_retry(&mut self) {
        self.retry_at = None;
        self.retry_delay = LINK_GRACE;
    }

    fn check(&mut self, factory: &CaptureFactory, config: &Config, active: bool, now: Instant) -> Option<Instant> {
        if !active {
            return None;
        }
        let linked = self.stream.as_ref().is_some_and(|s| s.links.values().any(|l| l.active.get()) && matches!(s.stream.state(), pw::stream::StreamState::Streaming));
        if linked {
            self.reset_retry();
            return None;
        }

        let deadline = *self.retry_at.get_or_insert(now + self.retry_delay);
        if now >= deadline {
            // Drop the node and its links before asking WirePlumber to link
            // the replacement. Discard any partial frame from the old route.
            self.stream = None;
            {
                let mut processing = factory.processing.lock().unwrap();
                if self.monitor {
                    processing.far.clear();
                } else {
                    processing.reset();
                }
            }
            tracing::debug!("voice: reopening capture from {}", self.target);
            self.open(factory, config, true);
            self.retry_delay = (2 * self.retry_delay).min(MAX_RETRY);
            self.retry_at = Some(Instant::now() + self.retry_delay);
        }
        self.retry_at
    }
}

fn capture(factory: &CaptureFactory, target: &str, monitor: bool, latency: &str) -> Result<CaptureStream, String> {
    let name = if monitor { "Olo Voice: echo reference" } else { "Olo Voice: microphone" };
    let mut props = properties! {
        *pw::keys::MEDIA_TYPE => "Audio",
        *pw::keys::MEDIA_CATEGORY => "Capture",
        *pw::keys::MEDIA_ROLE => "Communication",
        *pw::keys::NODE_NAME => if monitor { "olo_voice.echo_reference" } else { "olo_voice.microphone" },
        *pw::keys::NODE_LATENCY => latency,
        *pw::keys::NODE_GROUP => GROUP,
        *pw::keys::NODE_LINK_GROUP => GROUP,
        *pw::keys::TARGET_OBJECT => target,
        // Ours alone: not something for the person to move about.
        "node.dont-reconnect" => "true",
        "node.dont-fallback" => "true",
        "stream.dont-remix" => "false",
    };
    if monitor {
        props.insert("stream.capture.sink", "true");
    }
    let stream = pw::stream::StreamRc::new(factory.core.clone(), name, props).map_err(|e| e.to_string())?;
    let (processing, stats) = (factory.processing.clone(), factory.stats.clone());
    let trigger = (!monitor).then(|| factory.trigger.clone());
    let listener = stream
        .add_local_listener_with_user_data(())
        .state_changed({
            let changed = factory.changed.clone();
            move |_, _, _, _| changed.set(true)
        })
        .process(move |stream, _| {
            let Some(mut buffer) = stream.dequeue_buffer() else { return };
            let data = &mut buffer.datas_mut()[0];
            let size = data.chunk().size() as usize;
            let offset = data.chunk().offset() as usize;
            let Some(bytes) = data.data() else { return };
            let end = (offset + size).min(bytes.len());
            let input = samples(&bytes[offset.min(end)..end]);
            {
                let mut p = processing.lock().unwrap();
                let p = &mut *p;
                if monitor {
                    p.far.extend_from_slice(input);
                    let whole = p.far.len() / FRAME * FRAME;
                    for f in p.far[..whole].as_chunks::<FRAME>().0 {
                        p.voice.render(f);
                    }
                    p.far.drain(..whole);
                } else {
                    // The processing's thread on a fast core while it works
                    // (once: it is PipeWire's realtime thread, for good).
                    thread_local!(static FAST: std::cell::Cell<bool> = const { std::cell::Cell::new(false) });
                    if !FAST.replace(true) {
                        let _ = olo_system::priority::util_min_self(olo_protocol::performance::AUDIO_UTIL_MIN);
                    }
                    p.mic.extend_from_slice(input);
                    let whole = p.mic.len() / FRAME * FRAME;
                    let mut out = [0f32; FRAME];
                    for f in p.mic[..whole].as_chunks::<FRAME>().0 {
                        let started = std::time::Instant::now();
                        // Measured as it comes; then brought up, if it's
                        // a quiet one, before anything else.
                        p.speech.add(f);
                        p.voice.capture_with_gain(f, p.gain, &mut out);
                        stats.frame_ns.fetch_add(started.elapsed().as_nanos() as u64, Relaxed);
                        stats.frames.fetch_add(1, Relaxed);
                        p.out.extend(out);
                    }
                    p.mic.drain(..whole);
                    if whole > 0
                        && let Some(db) = p.speech.speech_db()
                    {
                        stats.speech.store(speech(p.tag, db), Relaxed);
                    }
                }
            }
            // The source given this cycle's frames now (it takes the lock).
            if let Some(t) = &trigger {
                let source = t.load(std::sync::atomic::Ordering::Acquire);
                if !source.is_null() {
                    // SAFETY: the source outlives the captures (made before
                    // them, gone after: `run`), and this is the data loop's
                    // thread, where its process runs.
                    unsafe { pw::sys::pw_stream_trigger_process(source) };
                }
            }
        })
        .register()
        .map_err(|e| e.to_string())?;
    let format = format_param()?;
    let mut params = [pw::spa::pod::Pod::from_bytes(&format).ok_or("format")?];
    stream
        .connect(
            spa::utils::Direction::Input,
            None,
            pw::stream::StreamFlags::AUTOCONNECT | pw::stream::StreamFlags::MAP_BUFFERS | pw::stream::StreamFlags::RT_PROCESS | pw::stream::StreamFlags::INACTIVE,
            &mut params,
        )
        .map_err(|e| e.to_string())?;
    Ok(CaptureStream { links: HashMap::new(), _listener: listener, stream })
}

fn captures(factory: &CaptureFactory, config: &Config, active: bool) -> Vec<Capture> {
    let microphone = (&config.microphone, false);
    let monitor = config.speakers.as_ref().filter(|_| config.settings.echo_cancellation).map(|speakers| (speakers, true));
    std::iter::once(microphone)
        .chain(monitor)
        .map(|(target, monitor)| {
            let mut c = Capture { target: target.clone(), monitor, stream: None, retry_at: None, retry_delay: LINK_GRACE };
            c.open(factory, config, active);
            c
        })
        .collect()
}

struct PendingCoreSync {
    seq: spa::utils::result::AsyncSeq,
    deadline: Instant,
    error: String,
}

fn run(config: Config, rx: pw::channel::Receiver<Message>, stats: Arc<Stats>, changed: impl Fn() + 'static) -> Result<(), String> {
    pw::init();
    let mainloop = pw::main_loop::MainLoopRc::new(None).map_err(|e| e.to_string())?;
    let context = pw::context::ContextRc::new(&mainloop, None).map_err(|e| e.to_string())?;
    let core = context.connect_rc(None).map_err(|e| format!("can't reach PipeWire: {e}"))?;
    let exit = Rc::new(Cell::new(None));
    let pending_sync = Rc::new(RefCell::new(None::<PendingCoreSync>));
    let _core_listener = core
        .add_listener_local()
        .error({
            let (core, exit, pending_sync) = (core.clone(), exit.clone(), pending_sync.clone());
            move |id, _, result, error| {
                if id != pw::core::PW_ID_CORE {
                    return;
                }
                if result == -libc::EPIPE {
                    exit.set(Some(Err(format!("PipeWire: {error}"))));
                    return;
                }
                // A node or link can vanish before a queued request reaches
                // it. Check whether the core can still answer after an error.
                let mut pending = pending_sync.borrow_mut();
                if pending.is_none() {
                    match core.sync(0) {
                        Ok(seq) => *pending = Some(PendingCoreSync { seq, deadline: Instant::now() + Duration::from_secs(2), error: error.into() }),
                        Err(e) => exit.set(Some(Err(format!("PipeWire: {error} ({e})")))),
                    }
                }
            }
        })
        .done({
            let pending_sync = pending_sync.clone();
            move |id, seq| {
                let mut pending = pending_sync.borrow_mut();
                if id == pw::core::PW_ID_CORE && pending.as_ref().is_some_and(|p| seq == p.seq) {
                    *pending = None;
                }
            }
        })
        .register();

    let processing = Arc::new(Mutex::new(Processing::new(&config)?));
    stats.latency_samples.store(processing.lock().unwrap().latency(), Relaxed);
    let trigger: Trigger = Arc::new(std::sync::atomic::AtomicPtr::new(std::ptr::null_mut()));

    let source = pw::stream::StreamRc::new(
        core.clone(),
        "Olo Voice",
        properties! {
            *pw::keys::MEDIA_CLASS => "Audio/Source",
            *pw::keys::MEDIA_TYPE => "Audio",
            *pw::keys::MEDIA_CATEGORY => "Capture",
            *pw::keys::MEDIA_ROLE => "Communication",
            *pw::keys::NODE_NAME => NODE,
            *pw::keys::NODE_DESCRIPTION => config.description(),
            *pw::keys::AUDIO_CHANNELS => "1",
            *pw::keys::NODE_LATENCY => config.latency(),
            *pw::keys::NODE_FORCE_QUANTUM => force_quantum(&config),
            *pw::keys::NODE_GROUP => GROUP,
            *pw::keys::NODE_LINK_GROUP => GROUP,
            "device.icon-name" => "audio-input-microphone",
            // Its mute and volume are the microphone's (main.rs, `follow`):
            // none of its own for WirePlumber to keep and put back (a
            // source once muted came back muted at every start, while
            // the microphone Olo shows was not).
            "state.restore-props" => "false",
        },
    )
    .map_err(|e| e.to_string())?;
    // (The captures, made after it, trigger it; it goes after them.)
    trigger.store(source.as_raw_ptr(), std::sync::atomic::Ordering::Release);
    let factory = Rc::new(CaptureFactory { core: core.clone(), processing: processing.clone(), stats: stats.clone(), trigger, changed: Rc::default() });
    let current = Rc::new(RefCell::new((config.clone(), captures(&factory, &config, false))));
    let changed = Rc::new(changed);
    // Recording or not: the captures (and so the microphone) on only while
    // something records from the source.
    let recording = Rc::new({
        let (current, processing, stats, changed, capture_changed) = (current.clone(), processing.clone(), stats.clone(), changed.clone(), factory.changed.clone());
        move |on: bool| {
            if stats.active.load(Relaxed) == on {
                return;
            }
            if on {
                processing.lock().unwrap().reset();
            }
            for c in &mut current.borrow_mut().1 {
                if !on {
                    c.reset_retry();
                }
                if let Some(s) = &c.stream {
                    let _ = s.stream.set_active(on);
                }
            }
            stats.active.store(on, Relaxed);
            capture_changed.set(true);
            changed();
        }
    });
    let _source_listener = source
        .add_local_listener_with_user_data(())
        .state_changed({
            use pw::stream::StreamState;
            let (exit, stats) = (exit.clone(), stats.clone());
            move |_, _, _, new| match new {
                StreamState::Paused | StreamState::Streaming if !stats.ready.swap(true, Relaxed) => changed(),
                StreamState::Error(error) => exit.set(Some(Err(format!("processed source: {error}")))),
                StreamState::Unconnected => exit.set(Some(Err("processed source disconnected".into()))),
                _ => {}
            }
        })
        .process({
            let (processing, stats) = (processing.clone(), stats.clone());
            move |stream, _| {
                let Some(mut buffer) = stream.dequeue_buffer() else { return };
                let requested = buffer.requested() as usize;
                let data = &mut buffer.datas_mut()[0];
                let n = if let Some(bytes) = data.data() {
                    let out = samples_mut(bytes);
                    let n = if requested == 0 { out.len() } else { requested.min(out.len()) };
                    let out = &mut out[..n];
                    let mut p = processing.lock().unwrap();
                    let p = &mut *p;
                    // The quantum it runs at: what it holds back for it
                    // (`misfit`: the delay), held from now exactly, with
                    // silence before the sound to make it up (starting) or
                    // the oldest let go. Each cycle then adds a quantum and
                    // takes one: what's held stays, and never runs dry.
                    if n != p.quantum {
                        p.quantum = n;
                        p.hold = misfit(n);
                        let (want, have) = (p.hold + p.extra + n, p.mic.len() + p.out.len());
                        if have < want {
                            for _ in have..want {
                                p.out.push_front(0.0);
                            }
                        } else {
                            let extra = (have - want).min(p.out.len());
                            p.out.drain(..extra);
                        }
                        stats.quantum.store(n as u32, Relaxed);
                        stats.latency_samples.store(p.latency(), Relaxed);
                    }
                    if p.out.len() < n {
                        // Ran dry (it shouldn't): count it, silence, and
                        // held again next cycle.
                        stats.dropouts.fetch_add(1, Relaxed);
                        out.fill(0.0);
                        p.quantum = 0;
                    } else {
                        // (Its volume, an app's gain control's, is
                        // PipeWire's to apply after: main.rs, `follow`.)
                        for (o, s) in out.iter_mut().zip(p.out.drain(..n)) {
                            *o = s;
                        }
                        // Never more than a frame beyond what's held (should
                        // a capture's clock run a hair fast).
                        let most = p.hold + p.extra + FRAME;
                        let held = p.mic.len() + p.out.len();
                        if held > most {
                            let extra = (held - most).min(p.out.len());
                            p.out.drain(..extra);
                        }
                    }
                    n
                } else {
                    0
                };
                let chunk = data.chunk_mut();
                *chunk.offset_mut() = 0;
                *chunk.stride_mut() = 4;
                *chunk.size_mut() = (n * 4) as u32;
            }
        })
        .register()
        .map_err(|e| e.to_string())?;
    let format = format_param()?;
    let mut params = [pw::spa::pod::Pod::from_bytes(&format).ok_or("format")?];
    // (Triggered by the microphone's process: `TRIGGER`.)
    source
        .connect(spa::utils::Direction::Output, None, pw::stream::StreamFlags::MAP_BUFFERS | pw::stream::StreamFlags::RT_PROCESS | pw::stream::StreamFlags::TRIGGER, &mut params)
        .map_err(|e| e.to_string())?;

    // What records from the source: the links from it. Its state alone
    // doesn't say: it's one group with the captures (one driver), so once
    // they run, it runs whether anything reads it or not, and it never
    // paused again after the first call, the microphone open and the noise
    // model running for good.
    let registry = core.get_registry_rc().map_err(|e| e.to_string())?;
    let readers: Rc<RefCell<HashSet<u32>>> = Rc::default();
    let _links = registry
        .add_listener_local()
        .global({
            let (readers, recording, source) = (readers.clone(), recording.clone(), source.downgrade());
            let (registry, current, capture_changed) = (registry.clone(), current.clone(), factory.changed.clone());
            move |g| {
                if g.type_ != pw::types::ObjectType::Link {
                    return;
                }
                let Some(props) = g.props else { return };
                let from = props.get("link.output.node").and_then(|n| n.parse::<u32>().ok());
                if from.is_some() && from == source.upgrade().map(|s| s.node_id()) {
                    readers.borrow_mut().insert(g.id);
                    recording(true);
                }
                let Some(to) = props.get("link.input.node").and_then(|n| n.parse::<u32>().ok()) else { return };
                let mut cur = current.borrow_mut();
                if let Some(capture) = cur.1.iter_mut().filter_map(|c| c.stream.as_mut()).find(|s| s.stream.node_id() == to)
                    && let Ok(link) = registry.bind::<pw::link::Link, _>(g)
                {
                    let active = Rc::new(Cell::new(false));
                    let listener = link
                        .add_listener_local()
                        .info({
                            let (active, capture_changed) = (active.clone(), capture_changed.clone());
                            move |info| {
                                let linked = matches!(info.state(), pw::link::LinkState::Active);
                                if active.replace(linked) != linked {
                                    capture_changed.set(true);
                                }
                            }
                        })
                        .register();
                    capture.links.insert(g.id, CaptureLink { active, _listener: listener, _proxy: link });
                    capture_changed.set(true);
                }
            }
        })
        .global_remove({
            let (readers, recording) = (readers.clone(), recording.clone());
            let (current, capture_changed) = (current.clone(), factory.changed.clone());
            move |id| {
                let mut r = readers.borrow_mut();
                if r.remove(&id) && r.is_empty() {
                    drop(r);
                    recording(false);
                }
                for s in current.borrow_mut().1.iter_mut().filter_map(|c| c.stream.as_mut()) {
                    if s.links.remove(&id).is_some() {
                        capture_changed.set(true);
                    }
                }
            }
        })
        .register();

    let _rx = rx.attach(mainloop.loop_(), {
        let (factory, current, stats, source, exit) = (factory.clone(), current.clone(), stats.clone(), source.downgrade(), exit.clone());
        let processing = processing.clone();
        move |message| match message {
            Message::Quit => exit.set(Some(Ok(()))),
            Message::Reconfigure(config) => {
                let mut cur = current.borrow_mut();
                if cur.0 == *config {
                    return;
                }
                if cur.0.settings != config.settings || cur.0.speakers != config.speakers {
                    match Processing::new(&config) {
                        Ok(mut p) => {
                            stats.latency_samples.store(p.latency(), Relaxed);
                            let mut old = processing.lock().unwrap();
                            // (What was heard of the microphone stays its.)
                            if old.tag == p.tag {
                                p.speech = std::mem::take(&mut old.speech);
                            }
                            *old = p;
                        }
                        Err(e) => tracing::warn!("voice: {e}"),
                    }
                }
                {
                    let mut p = processing.lock().unwrap();
                    p.gain = gain(config.boost_db);
                    // Another microphone: heard afresh.
                    if p.tag != tag(&config.microphone) {
                        p.voice.reset_peak_limits();
                        p.speech = SpeechLevel::default();
                        p.tag = tag(&config.microphone);
                    }
                }
                // Drop the old captures before making the new.
                cur.1.clear();
                cur.1 = captures(&factory, &config, stats.active.load(Relaxed));
                factory.changed.set(true);
                // Named after the microphone it listens to now, and at the
                // mode's quantum.
                if (cur.0.description() != config.description() || cur.0.settings.mode != config.settings.mode)
                    && let Some(s) = source.upgrade()
                {
                    let props = properties! {
                        *pw::keys::NODE_DESCRIPTION => config.description(),
                        *pw::keys::NODE_LATENCY => config.latency(),
                        *pw::keys::NODE_FORCE_QUANTUM => force_quantum(&config),
                    };
                    // SAFETY: the stream is alive (upgraded), on its own
                    // loop's thread; PipeWire copies the dictionary.
                    unsafe { pw::sys::pw_stream_update_properties(s.as_raw_ptr(), props.dict().as_raw()) };
                }
                cur.0 = *config;
            }
        }
    });
    tracing::info!("voice: source {NODE}, listening to {}", config.microphone);
    let mut deadline = None;
    loop {
        if let Some(result) = exit.take() {
            return result;
        }
        let now = Instant::now();
        let core_deadline = {
            let pending = pending_sync.borrow();
            if let Some(p) = pending.as_ref().filter(|p| now >= p.deadline) {
                return Err(format!("PipeWire stopped responding after: {}", p.error));
            }
            pending.as_ref().map(|p| p.deadline)
        };
        if factory.changed.replace(false) || deadline.is_some_and(|t| now >= t) {
            let (config, captures) = &mut *current.borrow_mut();
            let active = stats.active.load(Relaxed);
            deadline = captures.iter_mut().filter_map(|c| c.check(&factory, config, active, now)).min();
        }
        let next = deadline.into_iter().chain(core_deadline).min();
        let wait = next.map_or(pw::loop_::Timeout::Infinite, |at| pw::loop_::Timeout::Finite(at.saturating_duration_since(Instant::now()).max(Duration::from_millis(1))));
        let result = mainloop.loop_().iterate(wait);
        if result < 0 && result != -libc::EINTR {
            return Err(format!("PipeWire loop: {}", std::io::Error::from_raw_os_error(-result)));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The processed source is named after the microphone it listens to,
    /// so it's never mistaken for it.
    #[test]
    fn named_after_its_microphone() {
        let c = |label: &str| Config { microphone: "m".into(), label: label.into(), speakers: None, settings: Settings::default(), boost_db: 0.0 };
        assert_eq!(c("AirPods").description(), "Air\u{2060}Pods (Voice Processing)");
        assert_eq!(c("Ben’s AirPods Pro Microphone").description(), "Air\u{2060}Pods Pro Microphone (Voice Processing)");
        assert_eq!(c("MacBook Pro Microphone").description(), "MacBook Pro Microphone (Voice Processing)");
        assert_eq!(c(" ").description(), "Microphone (Voice Processing)");
    }

    /// What the source holds back for each quantum: nothing for one the
    /// frames fit (a call's, a frame a cycle), else the most a frame can
    /// be short of done; and run through, it never runs dry.
    #[test]
    fn what_the_source_holds_for_its_quantum() {
        assert_eq!(misfit(480), 0);
        assert_eq!(misfit(960), 0);
        for q in [128, 256, 512, 1024, 2048] {
            assert_eq!(misfit(q), 448, "{q}");
        }
        assert_eq!(misfit(100), 460);
        assert_eq!(misfit(240), 240);
        for q in [32, 64, 100, 128, 160, 192, 240, 256, 300, 441, 480, 512, 640, 960, 1000, 1024, 2048] {
            let hold = misfit(q);
            let (mut mic, mut out) = (0usize, 0usize);
            for cycle in 0..20_000 {
                mic += q;
                out += mic / FRAME * FRAME;
                mic %= FRAME;
                if cycle == 0 {
                    // (Held from the start: silence before the sound.)
                    out += hold + q - (mic + out).min(hold + q);
                }
                assert!(out >= q, "{q}: dry at cycle {cycle}");
                out -= q;
                // (What's held stays the same: the delay.)
                assert_eq!(mic + out, hold, "{q} at cycle {cycle}");
            }
        }
    }
}
