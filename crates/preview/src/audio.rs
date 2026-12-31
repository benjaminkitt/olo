//! Playing audio in a preview: symphonia decodes, and samples go to the
//! sound server over the PulseAudio native protocol (spoken by PipeWire
//! too), implemented in Rust, so nothing outside the process is involved.

use olo_sync::Mutex;
use std::{
    ffi::CString,
    io::BufReader,
    os::unix::net::UnixStream,
    sync::{
        Arc, OnceLock,
        atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering},
        mpsc,
    },
};

use pulseaudio::protocol;
use symphonia::core::{
    audio::SampleBuffer,
    codecs::{CODEC_TYPE_NULL, CODEC_TYPE_OPUS, Decoder, DecoderOptions},
    formats::{FormatOptions, FormatReader, SeekMode, SeekTo},
    io::MediaSourceStream,
    meta::MetadataOptions,
    probe::Hint,
    units::Time,
};

use crate::input::{self, Input};

#[derive(Default)]
pub struct State {
    /// Playback position in milliseconds.
    pub position_ms: AtomicU64,
    pub duration_ms: AtomicU64,
    pub playing: AtomicBool,
    pub finished: AtomicBool,
    pub error: Mutex<Option<String>>,
    /// Loudness in thousandths (1000 as recorded), applied to the samples.
    pub volume: AtomicU32,
    /// How fast it plays, in thousandths (1000 as recorded; 1500: 1.5×),
    /// its pitch kept (`stretch`).
    pub rate: AtomicU32,
    /// Its first sound was sent (playing or paused as asked), or it
    /// failed: until then a transport shown is drawn again as it opens.
    pub started: AtomicBool,
}

/// The output a sound will play to, as the sound server says: its
/// volume (1.0 full, on the volume's own scale: what a slider shows),
/// whether it's muted, and whether that volume is the card's own (a
/// mixer control, headphones' own: turned down after the sound has left
/// the sound server as whole numbers, so a stream made louder than its
/// samples' room clips on the way).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Output {
    pub level: f32,
    pub muted: bool,
    pub hardware: bool,
}

/// How loud a sound's own stream plays, the output being as it is (1.0
/// as recorded; none: not at all): asked as it starts and again whenever
/// the output changes while it plays, so a sound of a set loudness (the
/// start-up chime) comes out as loud whatever the person's volume is,
/// which is left as it is.
pub type Loudness = Arc<dyn Fn(Output) -> Option<f32> + Send + Sync>;

/// How long an output is waited for (the first sound of a session can
/// come before the sound server has its cards), and how often it's
/// asked after meanwhile.
const OUTPUT_WITHIN: std::time::Duration = std::time::Duration::from_secs(5);
const OUTPUT_ASKED: std::time::Duration = std::time::Duration::from_millis(250);

enum Ev {
    Output(Output),
    Play,
    Pause,
    Seek(f64),
    Rate(f64),
    Stop,
    Server(u32, Box<protocol::Command>),
    Timing(protocol::PlaybackLatency),
    Gone,
}

pub struct Player {
    tx: mpsc::Sender<Ev>,
    pub state: Arc<State>,
}

impl Player {
    /// Start playing `input` at once.
    pub fn start(input: &Input) -> Player {
        Player::start_with(input, true)
    }

    /// Start playing `input` at once, its own stream as loud as
    /// `loudness` says for the output it plays to (not at all if it says
    /// none: finished at once, nothing sent).
    pub fn start_at(input: &Input, loudness: Loudness) -> Player {
        Player::start_as(input, true, Some(loudness))
    }

    /// Start `input`, playing or paused at the beginning.
    pub fn start_with(input: &Input, playing: bool) -> Player {
        Player::start_as(input, playing, None)
    }

    fn start_as(input: &Input, playing: bool, loudness: Option<Loudness>) -> Player {
        let (tx, rx) = mpsc::channel();
        let state = Arc::new(State { volume: AtomicU32::new(1000), rate: AtomicU32::new(1000), ..Default::default() });
        let (input, st, tx2) = (input.clone(), state.clone(), tx.clone());
        std::thread::Builder::new()
            .name("audio".into())
            .spawn(move || {
                if let Err(e) = run(&input, playing, loudness, &st, tx2, rx) {
                    tracing::warn!("audio {}: {e}", input.name);
                    *st.error.lock().unwrap() = Some(e);
                }
                st.playing.store(false, Ordering::Relaxed);
                st.started.store(true, Ordering::Release);
            })
            .ok();
        Player { tx, state }
    }

    /// Still opening: its first sound not yet sent (`playing` says
    /// false until it is, whatever it was asked).
    pub fn opening(&self) -> bool {
        !self.state.started.load(Ordering::Acquire)
    }

    pub fn toggle(&self) {
        let playing = self.state.playing.load(Ordering::Relaxed);
        if self.state.finished.load(Ordering::Relaxed) {
            self.state.finished.store(false, Ordering::Relaxed);
            let _ = self.tx.send(Ev::Seek(0.0));
            let _ = self.tx.send(Ev::Play);
        } else {
            let _ = self.tx.send(if playing { Ev::Pause } else { Ev::Play });
        }
    }

    pub fn set_playing(&self, on: bool) {
        let _ = self.tx.send(if on { Ev::Play } else { Ev::Pause });
    }

    pub fn seek(&self, secs: f64) {
        self.state.finished.store(false, Ordering::Relaxed);
        let _ = self.tx.send(Ev::Seek(secs));
    }

    /// From 0 (silent) to 1 (as recorded); takes effect within the
    /// server's short buffer.
    pub fn set_volume(&self, volume: f64) {
        self.state.volume.store((volume.clamp(0.0, 1.0) * 1000.0).round() as u32, Ordering::Relaxed);
    }

    /// Play at `rate` (0.25 to 2: a quarter as fast to twice), the
    /// pitch as recorded; at once, from where it's heard.
    pub fn set_rate(&self, rate: f64) {
        let rate = rate.clamp(MIN_RATE, MAX_RATE);
        self.state.rate.store((rate * 1000.0).round() as u32, Ordering::Relaxed);
        let _ = self.tx.send(Ev::Rate(rate));
    }

    /// How fast it plays (1: as recorded).
    pub fn rate(&self) -> f64 {
        f64::from(self.state.rate.load(Ordering::Relaxed)) / 1000.0
    }
}

/// The slowest and fastest sound and video play (Viewer and Quick Look's
/// Playback Speed).
pub const MIN_RATE: f64 = 0.25;
pub const MAX_RATE: f64 = 2.0;

/// The length of `input`'s sound in seconds (0 when unknown).
pub fn probe(input: &Input) -> Result<f64, String> {
    Source::open(input).map(|(_, _, d)| d)
}

impl Drop for Player {
    fn drop(&mut self) {
        let _ = self.tx.send(Ev::Stop);
    }
}

struct Source {
    format: Box<dyn FormatReader>,
    decoder: Box<dyn Decoder>,
    track: u32,
    channels: usize,
    /// Interleaved S16LE bytes decoded but not yet sent.
    pending: Vec<u8>,
    eof: bool,
}

impl Source {
    fn open(input: &Input) -> Result<(Source, u32, f64), String> {
        let (reader, size) = input.open()?;
        let mss = MediaSourceStream::new(Box::new(input::Source { reader, size }), Default::default());
        let mut hint = Hint::new();
        if !input.ext.is_empty() {
            hint.with_extension(&input.ext);
        }
        let probed = symphonia::default::get_probe()
            .format(&hint, mss, &FormatOptions { enable_gapless: true, ..Default::default() }, &MetadataOptions::default())
            .map_err(|_| "This audio format can't be played.".to_string())?;
        let format = probed.format;
        // The first track we can decode (a video's picture track may come
        // first).
        let tracks: Vec<_> = format.tracks().iter().filter(|t| t.codec_params.codec != CODEC_TYPE_NULL).collect();
        if tracks.is_empty() {
            return Err("There is no sound in this file.".into());
        }
        let (track, decoder) = tracks.iter().find_map(|t| crate::opus::codecs().make(&t.codec_params, &DecoderOptions::default()).ok().map(|d| (*t, d))).ok_or("This audio codec can't be played.")?;
        // The decoder's parameters: it may fill in what the container left out.
        let params = decoder.codec_params().clone();
        // Opus always decodes at 48 kHz; its header's rate is the original's.
        let rate = if params.codec == CODEC_TYPE_OPUS { 48_000 } else { params.sample_rate.ok_or("Unknown sample rate.")? };
        let channels = params.channels.map(|c| c.count()).unwrap_or(2).clamp(1, 2);
        let duration = match (params.n_frames, params.time_base) {
            (Some(n), Some(tb)) => {
                let t = tb.calc_time(n);
                t.seconds as f64 + t.frac
            }
            (Some(n), None) => n as f64 / rate as f64,
            _ => 0.0,
        };
        let id = track.id;
        Ok((Source { format, decoder, track: id, channels, pending: Vec::new(), eof: false }, rate, duration))
    }

    /// Fill `out` with up to `want` bytes; fewer only at the end.
    fn read(&mut self, want: usize, out: &mut Vec<u8>) {
        out.clear();
        while out.len() < want {
            if self.pending.is_empty() && !self.decode_next() {
                break;
            }
            let n = (want - out.len()).min(self.pending.len());
            out.extend(self.pending.drain(..n));
        }
    }

    fn decode_next(&mut self) -> bool {
        if self.eof {
            return false;
        }
        loop {
            let packet = match self.format.next_packet() {
                Ok(p) => p,
                Err(_) => {
                    self.eof = true;
                    return false;
                }
            };
            if packet.track_id() != self.track {
                continue;
            }
            let Ok(decoded) = self.decoder.decode(&packet) else { continue };
            let spec = *decoded.spec();
            let src_channels = spec.channels.count();
            let mut sb = SampleBuffer::<i16>::new(decoded.capacity() as u64, spec);
            sb.copy_interleaved_ref(decoded);
            // Down-mix anything wider than stereo by keeping the front pair;
            // a mono stream the container called stereo plays in both.
            for frame in sb.samples().chunks(src_channels.max(1)) {
                for c in 0..self.channels {
                    let s = frame[c.min(frame.len() - 1)];
                    self.pending.extend_from_slice(&s.to_le_bytes());
                }
            }
            return true;
        }
    }

    fn seek(&mut self, secs: f64) {
        let t = Time::new(secs.max(0.0) as u64, secs.max(0.0).fract());
        let _ = self.format.seek(SeekMode::Coarse, SeekTo::Time { time: t, track_id: Some(self.track) });
        self.decoder.reset();
        self.pending.clear();
        self.eof = false;
    }
}

const SEQ_CREATE: u32 = 10;
const SEQ_TIMING: u32 = 20;
const SEQ_DRAIN: u32 = 30;
const SEQ_OTHER: u32 = 40;
const SEQ_OUTPUT: u32 = 50;

/// A level (1.0 as it is; above, louder) as every channel's volume.
fn stream_volume(level: f32, channels: u8) -> protocol::ChannelVolume {
    let norm = protocol::Volume::NORM.as_u32() as f64;
    let raw = (f64::from(level.max(0.0)) * norm).round().min(f64::from(u32::MAX / 2)) as u32;
    let mut volume = protocol::ChannelVolume::empty();
    for _ in 0..channels.max(1) {
        volume.push(protocol::Volume::from_u32_clamped(raw));
    }
    volume
}

/// What the sound server says of an output.
fn output_of(s: &protocol::SinkInfo) -> Output {
    let ch = s.cvolume.channels();
    let level = if ch.is_empty() { 0.0 } else { ch.iter().map(|v| v.as_u32() as f32).sum::<f32>() / ch.len() as f32 / protocol::Volume::NORM.as_u32() as f32 };
    Output { level, muted: s.muted, hardware: s.flags.contains(protocol::SinkFlags::HW_VOLUME_CTRL) }
}

/// A connection for asking after the output and setting its volume.
struct Asker {
    sock: UnixStream,
    reader: BufReader<UnixStream>,
    version: u16,
    _closer: Closer,
}

impl Asker {
    fn connect() -> Result<Asker, String> {
        Self::connected(connect_with_timeout(Some(OUTPUT_WITHIN))?)
    }

    fn connected((sock, version): (UnixStream, u16)) -> Result<Asker, String> {
        let clone = |s: &UnixStream| s.try_clone().map_err(|e| e.to_string());
        Ok(Asker { reader: BufReader::new(clone(&sock)?), _closer: Closer(clone(&sock)?), sock, version })
    }

    /// The output named `name` (the one sounds play to, with none), a
    /// session's first waited for (`within`).
    fn sink(&mut self, name: Option<&CString>, within: std::time::Duration) -> Result<protocol::SinkInfo, String> {
        wait_for_output(&mut self.sock, &mut self.reader, self.version, name, within)
    }

    fn set_volume(&mut self, index: u32, volume: protocol::ChannelVolume) -> Result<(), String> {
        let set = protocol::SetDeviceVolumeParams { device_index: Some(index), device_name: None, volume };
        protocol::write_command_message(&mut self.sock, SEQ_OTHER, &protocol::Command::SetSinkVolume(set), self.version).map_err(|e| e.to_string())?;
        protocol::read_ack_message(&mut self.reader).map(|_| ()).map_err(|e| e.to_string())
    }
}

/// A socket timeout applies to one read. Keep the same deadline when
/// a setup reply comes in pieces or another output query follows it.
struct OutputReply<'a> {
    reader: &'a mut BufReader<UnixStream>,
    until: Option<std::time::Instant>,
}

impl OutputReply<'_> {
    fn before_read(&self) -> std::io::Result<()> {
        if let Some(until) = self.until
            && self.reader.buffer().is_empty()
        {
            let left = until.saturating_duration_since(std::time::Instant::now());
            if left.is_zero() {
                return Err(std::io::ErrorKind::TimedOut.into());
            }
            self.reader.get_ref().set_read_timeout(Some(left))?;
        }
        Ok(())
    }
}

impl std::io::Read for OutputReply<'_> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        self.before_read()?;
        std::io::Read::read(self.reader, buf)
    }
}

impl std::io::BufRead for OutputReply<'_> {
    fn fill_buf(&mut self) -> std::io::Result<&[u8]> {
        self.before_read()?;
        std::io::BufRead::fill_buf(self.reader)
    }

    fn consume(&mut self, n: usize) {
        std::io::BufRead::consume(self.reader, n);
    }
}

fn wait_for_output(sock: &mut UnixStream, reader: &mut BufReader<UnixStream>, version: u16, name: Option<&CString>, within: std::time::Duration) -> Result<protocol::SinkInfo, String> {
    // Restoring a lent volume asks once for the named output. No retries
    // still allows that first answer to arrive.
    let until = std::time::Instant::now() + if within.is_zero() { OUTPUT_WITHIN } else { within };
    let mut reply = OutputReply { reader, until: Some(until) };
    let q = protocol::GetSinkInfo { index: None, name: Some(name.cloned().unwrap_or_else(|| protocol::DEFAULT_SINK.to_owned())) };
    let command = protocol::Command::GetSinkInfo(q);
    loop {
        let left = until.saturating_duration_since(std::time::Instant::now());
        if left.is_zero() {
            return Err("Timed out waiting for a sound output.".into());
        }
        sock.set_write_timeout(Some(left)).map_err(|e| e.to_string())?;
        protocol::write_command_message(sock, SEQ_OUTPUT, &command, version).map_err(|e| e.to_string())?;
        match protocol::read_reply_message::<protocol::SinkInfo>(&mut reply, version) {
            Ok((_, sink)) => {
                sock.set_read_timeout(Some(OUTPUT_WITHIN)).map_err(|e| e.to_string())?;
                sock.set_write_timeout(Some(OUTPUT_WITHIN)).map_err(|e| e.to_string())?;
                return Ok(sink);
            }
            Err(protocol::ProtocolError::ServerError(_)) if !within.is_zero() => std::thread::sleep(OUTPUT_ASKED.min(until.saturating_duration_since(std::time::Instant::now()))),
            Err(e) => return Err(format!("No output to play to: {e}")),
        }
    }
}

/// The output sounds play to now, asked of the sound server (nothing
/// played, nothing changed); a session's first waited for a little.
pub fn output() -> Result<Output, String> {
    Asker::connect()?.sink(None, OUTPUT_WITHIN).map(|s| output_of(&s))
}

/// An output's volume lent to a sound: set to `level` now, and put back
/// as it was (each channel's own) when this is dropped, unless it was
/// changed meanwhile (the person's own change stays). For a sound of a
/// set loudness on an output whose volume is the card's own and too low
/// for the sound's stream to make up cleanly (`Output::hardware`); any
/// other output's volume needn't be touched.
pub struct Lent {
    // A replacement server can reuse both the name and the index.
    server: Asker,
    index: u32,
    name: CString,
    was: protocol::ChannelVolume,
    set: protocol::ChannelVolume,
}

/// The volume of the output sounds play to now, lent at `level`.
pub fn lend_output(level: f32) -> Result<Lent, String> {
    let mut a = Asker::connect()?;
    let sink = a.sink(None, OUTPUT_WITHIN)?;
    a.lend(sink, level)
}

/// Choose a temporary level from the output that will receive it. A
/// new default can have a different volume or be muted.
pub fn lend_output_if(choose: impl FnOnce(Output) -> Option<f32>) -> Result<Option<Lent>, String> {
    let mut a = Asker::connect()?;
    let sink = a.sink(None, OUTPUT_WITHIN)?;
    choose(output_of(&sink)).map(|level| a.lend(sink, level)).transpose()
}

/// Prepare the first sound of a session while the server starts.
pub fn lend_first_output_if(choose: impl FnOnce(Output) -> Option<f32>) -> Result<Option<Lent>, String> {
    // A missing socket or a stale socket left by the last server can
    // precede its first output. Spend the same five seconds on both.
    let end = std::time::Instant::now() + OUTPUT_WITHIN;
    let sock = loop {
        if let Some(path) = pulseaudio::socket_path_from_env() {
            match open_sound_socket(&path, Some(end)) {
                Ok(sock) => break sock,
                Err(e) if matches!(e.kind(), std::io::ErrorKind::NotFound | std::io::ErrorKind::ConnectionRefused) => {}
                Err(_) => return Err("The sound server can't be reached.".into()),
            }
        }
        let left = end.saturating_duration_since(std::time::Instant::now());
        if left.is_zero() {
            return Err("No sound server is running.".into());
        }
        std::thread::sleep(OUTPUT_ASKED.min(left));
    };
    let mut a = Asker::connected(handshake(sock, Some(end), Some(OUTPUT_WITHIN))?)?;
    let left = end.saturating_duration_since(std::time::Instant::now());
    if left.is_zero() {
        return Err("Timed out waiting for a sound output.".into());
    }
    let sink = a.sink(None, left)?;
    choose(output_of(&sink)).map(|level| a.lend(sink, level)).transpose()
}

impl Asker {
    fn lend(mut self, sink: protocol::SinkInfo, level: f32) -> Result<Lent, String> {
        let set = stream_volume(level, sink.cvolume.channels().len() as u8);
        self.set_volume(sink.index, set)?;
        tracing::info!(output = ?sink.name, was = output_of(&sink).level, level, "the output's volume lent to a sound");
        Ok(Lent { server: self, index: sink.index, name: sink.name, was: sink.cvolume, set })
    }
}

impl Drop for Lent {
    fn drop(&mut self) {
        let mut back = || -> Result<bool, String> {
            let now = self.server.sink(Some(&self.name), std::time::Duration::ZERO)?;
            let same = |x: &protocol::ChannelVolume, y: &protocol::ChannelVolume| x.channels().iter().map(|v| v.as_u32()).eq(y.channels().iter().map(|v| v.as_u32()));
            if now.index != self.index || now.name != self.name || !same(&now.cvolume, &self.set) {
                return Ok(false);
            }
            self.server.set_volume(self.index, self.was).map(|()| true)
        };
        match back() {
            Ok(true) => tracing::info!(output = ?self.name, "the output's volume put back"),
            Ok(false) => tracing::info!(output = ?self.name, "the output's volume was changed meanwhile: left as it is"),
            Err(e) => tracing::warn!(output = ?self.name, "the output's volume couldn't be put back: {e}"),
        }
    }
}

fn ask_output(sock: &mut UnixStream, version: u16) -> Result<(), String> {
    let q = protocol::GetSinkInfo { index: None, name: Some(protocol::DEFAULT_SINK.to_owned()) };
    protocol::write_command_message(sock, SEQ_OUTPUT, &protocol::Command::GetSinkInfo(q), version).map_err(|e| e.to_string())
}

/// How this process appears in the sound server's list of what's
/// playing: a name and an icon name, set once as the app starts.
static IDENTITY: OnceLock<(String, String)> = OnceLock::new();

/// Name this process to the sound server ("Viewer", "olo-viewer").
/// Until it's called, sound plays as "Olo".
pub fn set_identity(name: &str, icon: &str) {
    let _ = IDENTITY.set((name.into(), icon.into()));
}

/// PipeWire rejects an empty AUTH cookie. A new account may have no file
/// yet, so send 256 zero bytes in that case, as the system audio client does.
fn write_auth(w: &mut UnixStream, path: Option<&std::path::Path>) -> Result<(), protocol::ProtocolError> {
    use std::io::Read;

    const SIZE: usize = 256;
    let mut cookie = Vec::with_capacity(SIZE + 1);
    // One extra byte distinguishes an oversized file from a valid cookie.
    let n = path.and_then(|p| crate::load::open_regular_file_io(p).ok()).and_then(|(f, _)| f.take((SIZE + 1) as u64).read_to_end(&mut cookie).ok());
    if n != Some(SIZE) {
        cookie.clear();
        cookie.resize(SIZE, 0);
    }
    let auth = protocol::AuthParams { version: protocol::MAX_VERSION, supports_shm: false, supports_memfd: false, cookie };
    protocol::write_command_message(w, 0, &protocol::Command::Auth(auth), protocol::MAX_VERSION)
}

fn connect() -> Result<(UnixStream, u16), String> {
    connect_with_timeout(None)
}

// Set up the request and reply socket before the first output query.
fn setup_replies(reader: &mut BufReader<UnixStream>, until: Option<std::time::Instant>) -> std::io::Result<impl std::io::BufRead + '_> {
    if let Some(end) = until {
        let left = end.saturating_duration_since(std::time::Instant::now());
        if left.is_zero() {
            return Err(std::io::ErrorKind::TimedOut.into());
        }
        reader.get_ref().set_write_timeout(Some(left))?;
    }
    Ok(OutputReply { reader, until })
}

fn open_sound_socket(path: &std::path::Path, until: Option<std::time::Instant>) -> std::io::Result<UnixStream> {
    // The server's queue can fill before it accepts our connection.
    match until {
        Some(end) => olo_protocol::UnixDeadlineStream::connect_until(path, end).map(olo_protocol::UnixDeadlineStream::into_stream),
        None => UnixStream::connect(path),
    }
}

fn connect_with_timeout(timeout: Option<std::time::Duration>) -> Result<(UnixStream, u16), String> {
    let path = pulseaudio::socket_path_from_env().ok_or("No sound server is running.")?;
    let until = timeout.map(|wait| std::time::Instant::now() + wait);
    let sock = open_sound_socket(&path, until).map_err(|_| "The sound server can't be reached.".to_string())?;
    handshake(sock, until, timeout)
}

fn handshake(sock: UnixStream, until: Option<std::time::Instant>, timeout: Option<std::time::Duration>) -> Result<(UnixStream, u16), String> {
    let mut reader = BufReader::new(sock.try_clone().map_err(|e| e.to_string())?);
    let mut r = setup_replies(&mut reader, until).map_err(|e| e.to_string())?;
    let mut w = sock;
    let err = |e: protocol::ProtocolError| e.to_string();
    write_auth(&mut w, pulseaudio::cookie_path_from_env().as_deref()).map_err(err)?;
    let (_, reply) = protocol::read_reply_message::<protocol::AuthReply>(&mut r, protocol::MAX_VERSION).map_err(err)?;
    let version = protocol::MAX_VERSION.min(reply.version);
    let mut props = protocol::Props::new();
    let (name, icon) = IDENTITY.get().map_or(("Olo", "olo"), |(n, i)| (n.as_str(), i.as_str()));
    props.set(protocol::Prop::ApplicationName, CString::new(name).unwrap_or_default());
    props.set(protocol::Prop::ApplicationIconName, CString::new(icon).unwrap_or_default());
    // Who is playing, as libpulse says (and the crate's own client): the
    // sound server puts it on the stream's node. Without it, Fedora's
    // uresourced, which follows the programs playing sound by their
    // process, crashed at every Olo login on the start-up sound's stream
    // (a null process id), and Olo's own streams couldn't be told apart.
    props.set(protocol::Prop::ApplicationProcessId, CString::new(std::process::id().to_string()).unwrap_or_default());
    if let Some(binary) = std::env::current_exe().ok().and_then(|e| e.file_name().map(|n| n.to_string_lossy().trim_end_matches(" (deleted)").to_owned())) {
        props.set(protocol::Prop::ApplicationProcessBinary, CString::new(binary).unwrap_or_default());
    }
    if let Ok(user) = std::env::var("USER") {
        props.set(protocol::Prop::ApplicationProcessUser, CString::new(user).unwrap_or_default());
    }
    if let Ok(host) = std::fs::read_to_string("/proc/sys/kernel/hostname") {
        props.set(protocol::Prop::ApplicationProcessHost, CString::new(host.trim()).unwrap_or_default());
    }
    protocol::write_command_message(&mut w, 1, &protocol::Command::SetClientName(props), version).map_err(err)?;
    protocol::read_reply_message::<protocol::SetClientNameReply>(&mut r, version).map_err(err)?;
    // Give the following stream setup its original socket timeout.
    if timeout.is_some() {
        w.set_read_timeout(timeout).map_err(|e| e.to_string())?;
        w.set_write_timeout(timeout).map_err(|e| e.to_string())?;
    }
    Ok((w, version))
}

/// Shuts a socket down when dropped.
struct Closer(UnixStream);

impl Drop for Closer {
    fn drop(&mut self) {
        let _ = self.0.shutdown(std::net::Shutdown::Both);
    }
}

fn run(input: &Input, playing: bool, loudness: Option<Loudness>, st: &State, tx: mpsc::Sender<Ev>, rx: mpsc::Receiver<Ev>) -> Result<(), String> {
    let (mut src, rate, duration) = Source::open(input)?;
    st.duration_ms.store((duration * 1000.0) as u64, Ordering::Relaxed);
    let (mut sock, version) = connect_with_timeout(loudness.as_ref().map(|_| OUTPUT_WITHIN))?;
    // However this ends, the connection closes: its reader thread holds a
    // clone of the socket and would otherwise keep it (and itself) alive.
    let _closer = Closer(sock.try_clone().map_err(|e| e.to_string())?);
    let err = |e: protocol::ProtocolError| e.to_string();
    let mut reader = BufReader::new(sock.try_clone().map_err(|e| e.to_string())?);
    // A sound of a set loudness: how loud its stream is, for the output
    // as it is now (waited for a little: a session's first sound can
    // come before the sound server has its cards), and told of the
    // output's changes from here on.
    let mut level = 1.0;
    if let Some(loudness) = &loudness {
        let output = output_of(&wait_for_output(&mut sock, &mut reader, version, None, OUTPUT_WITHIN)?);
        let Some(at) = loudness(output) else {
            tracing::info!(?output, "a sound of a set loudness: not played");
            st.finished.store(true, Ordering::Relaxed);
            return Ok(());
        };
        tracing::info!(?output, stream = at, "a sound of a set loudness");
        level = at;
        protocol::write_command_message(&mut sock, SEQ_OTHER, &protocol::Command::Subscribe(protocol::SubscriptionMask::SINK | protocol::SubscriptionMask::SERVER), version).map_err(err)?;
        protocol::read_ack_message(&mut reader).map_err(err)?;
    }
    let bps = rate as u64 * src.channels as u64 * 2;
    let params = protocol::PlaybackStreamParams {
        sample_spec: protocol::SampleSpec { format: protocol::SampleFormat::S16Le, channels: src.channels as u8, sample_rate: rate },
        channel_map: if src.channels == 1 { protocol::ChannelMap::mono() } else { protocol::ChannelMap::stereo() },
        cvolume: Some(stream_volume(level, src.channels as u8)),
        sink_name: Some(protocol::DEFAULT_SINK.to_owned()),
        // A short buffer, so pause and seek answer quickly.
        buffer_attr: protocol::stream::BufferAttr { max_length: u32::MAX, target_length: (bps / 5) as u32, pre_buffering: u32::MAX, minimum_request_length: u32::MAX, fragment_size: u32::MAX },
        flags: protocol::stream::StreamFlags { start_corked: !playing, ..Default::default() },
        ..Default::default()
    };
    protocol::write_command_message(&mut sock, SEQ_CREATE, &protocol::Command::CreatePlaybackStream(params), version).map_err(err)?;
    // (An output's change can come before the answer: passed over, and
    // asked after once the stream is there.)
    let info = loop {
        match protocol::read_command_message(&mut reader, version).map_err(err)? {
            (seq, protocol::Command::Reply) if seq == SEQ_CREATE => break protocol::TagStructReader::new(&mut reader, version).read::<protocol::CreatePlaybackStreamReply>().map_err(err)?,
            (seq, protocol::Command::Error(e)) if seq == SEQ_CREATE => return Err(protocol::ProtocolError::ServerError(e).to_string()),
            _ => {}
        }
    };
    let channel = info.channel;
    let (stream, channels) = (info.stream_index, src.channels as u8);
    if loudness.is_some() {
        ask_output(&mut sock, version)?;
        // A paused stream can be quiet indefinitely.
        sock.set_read_timeout(None).map_err(|e| e.to_string())?;
        sock.set_write_timeout(None).map_err(|e| e.to_string())?;
    }
    // Opened (the file read and probed, at its nice): from here this
    // thread only decodes what the server asks for, a fifth of a second
    // ahead, and under load at its nice it missed that.
    olo_xdg::realtime::promote_if_wanted(olo_xdg::realtime::SOUND_PRIORITY, "a player's sound");

    // Server messages arrive on their own thread and join the UI's
    // controls in one queue.
    {
        let tx = tx.clone();
        std::thread::Builder::new()
            .name("audio-server".into())
            .spawn(move || {
                loop {
                    match protocol::read_command_message(&mut reader, version) {
                        Ok((seq, protocol::Command::Reply)) if seq == SEQ_TIMING => {
                            let mut ts = protocol::TagStructReader::new(&mut reader, version);
                            match ts.read::<protocol::PlaybackLatency>() {
                                Ok(t) => {
                                    if tx.send(Ev::Timing(t)).is_err() {
                                        return;
                                    }
                                }
                                Err(_) => break,
                            }
                        }
                        Ok((seq, protocol::Command::Reply)) if seq == SEQ_OUTPUT => {
                            let mut ts = protocol::TagStructReader::new(&mut reader, version);
                            match ts.read::<protocol::SinkInfo>() {
                                Ok(s) => {
                                    if tx.send(Ev::Output(output_of(&s))).is_err() {
                                        return;
                                    }
                                }
                                Err(_) => break,
                            }
                        }
                        Ok((seq, cmd)) => {
                            if tx.send(Ev::Server(seq, Box::new(cmd))).is_err() {
                                return;
                            }
                        }
                        Err(_) => break,
                    }
                }
                let _ = tx.send(Ev::Gone);
            })
            .map_err(|e| e.to_string())?;
    }

    let mut buf = Vec::new();
    let (mut raw, mut samples) = (Vec::new(), Vec::new());
    // Bytes sent since the stream began, and where the read index was
    // reset by the last seek (the flush moves it to the write index).
    let mut written: i64 = 0;
    let mut base_bytes: i64 = 0;
    let mut base_secs = 0.0;
    let mut draining = false;
    // How fast it plays, and (at any rate but 1) what makes its samples
    // so, its pitch kept.
    let mut speed = 1.0;
    let mut stretch: Option<crate::stretch::Stretch> = None;
    let mut send_chunk = |src: &mut Source, stretch: &mut Option<crate::stretch::Stretch>, sock: &mut UnixStream, len: usize, written: &mut i64, draining: &mut bool| -> Result<(), String> {
        if *draining {
            return Ok(());
        }
        match stretch {
            None => src.read(len, &mut buf),
            Some(s) => {
                let frame = src.channels * 2;
                let want = len / frame;
                while s.available() < want && !s.done() {
                    src.read(((want as f64 * s.rate()) as usize + 1024) * frame, &mut raw);
                    if raw.is_empty() {
                        s.finish();
                        break;
                    }
                    samples.clear();
                    samples.extend(raw.as_chunks::<2>().0.iter().map(|b| i16::from_le_bytes(*b)));
                    s.push(&samples);
                }
                samples.clear();
                s.take(want, &mut samples);
                buf.clear();
                buf.extend(samples.iter().flat_map(|v| v.to_le_bytes()));
            }
        }
        let volume = st.volume.load(Ordering::Relaxed);
        if volume < 1000 {
            for s in buf.as_chunks_mut::<2>().0 {
                *s = ((i16::from_le_bytes(*s) as i32 * volume as i32 / 1000) as i16).to_le_bytes();
            }
        }
        if buf.is_empty() {
            protocol::write_command_message(sock, SEQ_DRAIN, &protocol::Command::DrainPlaybackStream(channel), version).map_err(err)?;
            *draining = true;
        } else {
            protocol::write_memblock(sock, channel, &buf, 0).map_err(err)?;
            *written += buf.len() as i64;
        }
        Ok(())
    };
    send_chunk(&mut src, &mut stretch, &mut sock, info.requested_bytes as usize, &mut written, &mut draining)?;
    st.playing.store(playing, Ordering::Relaxed);
    st.started.store(true, Ordering::Release);

    let cork = |sock: &mut UnixStream, cork: bool| {
        protocol::write_command_message(sock, SEQ_OTHER, &protocol::Command::CorkPlaybackStream(protocol::CorkStreamParams { channel, cork }), version).map_err(err)
    };
    for ev in rx {
        match ev {
            Ev::Stop | Ev::Gone => break,
            // The output changed under a sound of a set loudness (its
            // volume, or which one it is): its stream follows, so it
            // comes out as loud. (Muted meanwhile: the output's own
            // mute silences it.)
            Ev::Server(_, cmd) if loudness.is_some() && matches!(*cmd, protocol::Command::SubscribeEvent(_)) => ask_output(&mut sock, version)?,
            Ev::Output(output) => {
                if let Some(at) = loudness.as_ref().and_then(|l| l(output))
                    && (at - level).abs() > 0.0005
                {
                    level = at;
                    tracing::info!(?output, stream = at, "a sound of a set loudness: the output changed");
                    let volume = protocol::SetStreamVolumeParams { index: stream, volume: stream_volume(at, channels) };
                    protocol::write_command_message(&mut sock, SEQ_OTHER, &protocol::Command::SetSinkInputVolume(volume), version).map_err(err)?;
                }
            }
            Ev::Play => {
                cork(&mut sock, false)?;
                st.playing.store(true, Ordering::Relaxed);
            }
            Ev::Pause => {
                cork(&mut sock, true)?;
                st.playing.store(false, Ordering::Relaxed);
            }
            Ev::Seek(secs) => {
                let secs = secs.clamp(0.0, duration.max(0.0));
                src.seek(secs);
                stretch = (speed != 1.0).then(|| crate::stretch::Stretch::new(rate, src.channels, speed));
                protocol::write_command_message(&mut sock, SEQ_OTHER, &protocol::Command::FlushPlaybackStream(channel), version).map_err(err)?;
                base_bytes = written;
                base_secs = secs;
                draining = false;
                st.position_ms.store((secs * 1000.0) as u64, Ordering::Relaxed);
            }
            // Another speed: what the server holds was made at the old
            // one, so from where it's heard now, at the new.
            Ev::Rate(r) => {
                if r == speed {
                    continue;
                }
                speed = r;
                stretch = (speed != 1.0).then(|| crate::stretch::Stretch::new(rate, src.channels, speed));
                if !st.finished.load(Ordering::Relaxed) {
                    let at = st.position_ms.load(Ordering::Relaxed) as f64 / 1000.0;
                    src.seek(at);
                    protocol::write_command_message(&mut sock, SEQ_OTHER, &protocol::Command::FlushPlaybackStream(channel), version).map_err(err)?;
                    base_bytes = written;
                    base_secs = at;
                    draining = false;
                }
            }
            Ev::Server(_, cmd) if matches!(*cmd, protocol::Command::Request(protocol::Request { channel: c, .. }) if c == channel) => {
                let protocol::Command::Request(protocol::Request { length, .. }) = *cmd else { continue };
                send_chunk(&mut src, &mut stretch, &mut sock, length as usize, &mut written, &mut draining)?;
                protocol::write_command_message(&mut sock, SEQ_TIMING, &protocol::Command::GetPlaybackLatency(protocol::LatencyParams { channel, now: std::time::SystemTime::now() }), version)
                    .map_err(err)?;
            }
            Ev::Server(seq, cmd) if matches!(*cmd, protocol::Command::Reply) && seq == SEQ_DRAIN && draining => {
                st.finished.store(true, Ordering::Relaxed);
                st.playing.store(false, Ordering::Relaxed);
                st.position_ms.store((duration * 1000.0) as u64, Ordering::Relaxed);
                cork(&mut sock, true)?;
            }
            Ev::Server(_, cmd) if matches!(*cmd, protocol::Command::Error(_)) => return Err(format!("Sound server error: {cmd:?}")),
            Ev::Timing(t) => {
                // (Heard at `speed`: that much more of the recording.)
                let played = (t.read_offset - base_bytes).max(0) as f64 / bps as f64 * speed;
                if !st.finished.load(Ordering::Relaxed) {
                    st.position_ms.store(((base_secs + played) * 1000.0) as u64, Ordering::Relaxed);
                }
            }
            Ev::Server(..) => {}
        }
    }
    Ok(())
}

/// Sound that arrives as it happens (a call's other end): the owner
/// pushes 16-bit samples as they come, and the server takes them with a
/// short buffer. When too few have come it plays silence, and when too
/// many have piled up it drops the oldest, so the delay stays short.
pub struct LiveSink {
    shared: Arc<LiveShared>,
    sock: Option<UnixStream>,
}

struct LiveShared {
    queue: Mutex<std::collections::VecDeque<i16>>,
    volume: AtomicU32,
    stop: AtomicBool,
    rate: u32,
    channels: u8,
}

/// What the server keeps buffered, and the most we hold before dropping.
const LIVE_TARGET_MS: u64 = 60;
const LIVE_MAX_MS: u64 = 200;

impl LiveSink {
    /// Start a stream of `channels` interleaved channels at `rate`.
    pub fn start(rate: u32, channels: u8) -> Result<LiveSink, String> {
        Self::open(rate, channels.clamp(1, 2), None, || {})
    }

    /// Play only through the selected device. Call `lost` if it disappears
    /// or the sound server moves the stream. Dropping the sink stops playback.
    pub fn start_pinned(rate: u32, channels: u8, sink: &str, lost: impl FnOnce() + Send + 'static) -> Result<Self, String> {
        if sink.is_empty() || sink.starts_with('@') || !(1..=2).contains(&channels) || rate == 0 {
            return Err("Select a sound output and a supported format.".into());
        }
        Self::open(rate, channels, Some(CString::new(sink).map_err(|e| e.to_string())?), lost)
    }

    fn open(rate: u32, channels: u8, sink: Option<CString>, lost: impl FnOnce() + Send + 'static) -> Result<Self, String> {
        let pinned = sink.is_some();
        let (mut sock, version) = connect_with_timeout(pinned.then_some(std::time::Duration::from_secs(5)))?;
        let err = |e: protocol::ProtocolError| e.to_string();
        let bytes = |ms: u64| (rate as u64 * channels as u64 * 2 * ms / 1000) as u32;
        let params = protocol::PlaybackStreamParams {
            sample_spec: protocol::SampleSpec { format: protocol::SampleFormat::S16Le, channels, sample_rate: rate },
            channel_map: if channels == 1 { protocol::ChannelMap::mono() } else { protocol::ChannelMap::stereo() },
            cvolume: Some(protocol::ChannelVolume::norm(channels)),
            sink_name: Some(sink.clone().unwrap_or_else(|| protocol::DEFAULT_SINK.to_owned())),
            buffer_attr: protocol::stream::BufferAttr {
                max_length: u32::MAX,
                target_length: bytes(LIVE_TARGET_MS),
                pre_buffering: bytes(10),
                minimum_request_length: bytes(10),
                fragment_size: u32::MAX,
            },
            flags: protocol::stream::StreamFlags { no_move: pinned, adjust_latency: true, ..Default::default() },
            ..Default::default()
        };
        let spec = params.sample_spec;
        let map = params.channel_map;
        protocol::write_command_message(&mut sock, SEQ_CREATE, &protocol::Command::CreatePlaybackStream(params), version).map_err(err)?;
        let mut reader = BufReader::new(sock.try_clone().map_err(|e| e.to_string())?);
        let (_, info) = protocol::read_reply_message::<protocol::CreatePlaybackStreamReply>(&mut reader, version).map_err(err)?;
        if pinned {
            if info.sink_name != sink || info.sample_spec != spec || info.channel_map != map {
                return Err("The selected sound output is unavailable.".into());
            }
            sock.set_read_timeout(None).map_err(|e| e.to_string())?;
        }
        let shared = Arc::new(LiveShared { queue: Mutex::new(std::collections::VecDeque::new()), volume: AtomicU32::new(1000), stop: AtomicBool::new(false), rate, channels });
        let (sh, mut w) = (shared.clone(), sock.try_clone().map_err(|e| e.to_string())?);
        let channel = info.channel;
        std::thread::Builder::new()
            .name("live-sound".into())
            .spawn(move || {
                olo_xdg::realtime::promote_if_wanted(olo_xdg::realtime::SOUND_PRIORITY, "live sound");
                let mut out = Vec::new();
                let mut send = |w: &mut UnixStream, length: usize| {
                    sh.take(length, &mut out);
                    protocol::write_memblock(w, channel, &out, 0)
                };
                let sent = send(&mut w, info.requested_bytes as usize).is_ok();
                while sent && !sh.stop.load(Ordering::Relaxed) {
                    match protocol::read_command_message(&mut reader, version) {
                        Ok((_, protocol::Command::Request(protocol::Request { channel: c, length }))) if c == channel => {
                            if send(&mut w, length as usize).is_err() {
                                break;
                            }
                        }
                        Ok((_, protocol::Command::PlaybackStreamKilled(_))) if pinned => break,
                        Ok((_, protocol::Command::PlaybackStreamMoved(event))) if pinned && sink.as_ref() != Some(&event.device_name) => break,
                        Ok((_, protocol::Command::Error(e))) => {
                            tracing::warn!("live sound: {e:?}");
                            break;
                        }
                        Ok(_) => {}
                        Err(_) => break,
                    }
                }
                if !sh.stop.load(Ordering::Relaxed) {
                    lost();
                }
            })
            .map_err(|e| e.to_string())?;
        Ok(LiveSink { shared, sock: Some(sock) })
    }

    /// Queue interleaved samples to play.
    pub fn push(&self, samples: &[i16]) {
        let mut q = self.shared.queue.lock().unwrap();
        q.extend(samples);
        let max = (self.shared.rate as u64 * self.shared.channels as u64 * LIVE_MAX_MS / 1000) as usize;
        if q.len() > max {
            let keep = (self.shared.rate as u64 * self.shared.channels as u64 * LIVE_TARGET_MS / 1000) as usize;
            let drop = (q.len() - keep) / self.shared.channels as usize * self.shared.channels as usize;
            q.drain(..drop);
        }
    }

    /// From 0 (silent) to 1 (as sent).
    pub fn set_volume(&self, volume: f64) {
        self.shared.volume.store((volume.clamp(0.0, 1.0) * 1000.0).round() as u32, Ordering::Relaxed);
    }
}

impl LiveShared {
    /// `length` bytes of what's queued, padded with silence.
    fn take(&self, length: usize, out: &mut Vec<u8>) {
        out.clear();
        let frame = self.channels as usize * 2;
        let want = length / frame * frame / 2;
        let volume = self.volume.load(Ordering::Relaxed) as i32;
        let mut q = self.queue.lock().unwrap();
        let n = want.min(q.len());
        for s in q.drain(..n) {
            let s = if volume < 1000 { (s as i32 * volume / 1000) as i16 } else { s };
            out.extend_from_slice(&s.to_le_bytes());
        }
        out.resize(want * 2, 0);
    }
}

impl Drop for LiveSink {
    fn drop(&mut self) {
        self.shared.stop.store(true, Ordering::Relaxed);
        if let Some(s) = self.sock.take() {
            let _ = s.shutdown(std::net::Shutdown::Both);
        }
    }
}

/// A microphone being listened to: 16-bit samples go to a callback as
/// the server sends them, about every 10 ms, until it's dropped.
pub struct Recorder {
    sock: UnixStream,
}

impl Recorder {
    /// Record from `source` (the server's name for it; the default one
    /// when None) at `rate` with `channels` interleaved channels.
    pub fn start(source: Option<&str>, rate: u32, channels: u8, mut heard: impl FnMut(&[i16]) + Send + 'static) -> Result<Recorder, String> {
        let channels = channels.clamp(1, 2);
        let (mut sock, version) = connect()?;
        let err = |e: protocol::ProtocolError| e.to_string();
        let source_name = match source {
            Some(s) => CString::new(s).map_err(|e| e.to_string())?,
            None => protocol::DEFAULT_SOURCE.to_owned(),
        };
        let params = protocol::RecordStreamParams {
            sample_spec: protocol::SampleSpec { format: protocol::SampleFormat::S16Le, channels, sample_rate: rate },
            channel_map: if channels == 1 { protocol::ChannelMap::mono() } else { protocol::ChannelMap::stereo() },
            source_name: Some(source_name),
            buffer_attr: protocol::stream::BufferAttr {
                max_length: u32::MAX,
                target_length: u32::MAX,
                pre_buffering: u32::MAX,
                minimum_request_length: u32::MAX,
                fragment_size: rate * channels as u32 * 2 / 100,
            },
            flags: protocol::stream::StreamFlags { adjust_latency: true, ..Default::default() },
            ..Default::default()
        };
        protocol::write_command_message(&mut sock, SEQ_CREATE, &protocol::Command::CreateRecordStream(params), version).map_err(err)?;
        let mut reader = BufReader::new(sock.try_clone().map_err(|e| e.to_string())?);
        let (_, info) = protocol::read_reply_message::<protocol::CreateRecordStreamReply>(&mut reader, version).map_err(err)?;
        let channel = info.channel;
        std::thread::Builder::new()
            .name("recorder".into())
            .spawn(move || {
                olo_xdg::realtime::promote_if_wanted(olo_xdg::realtime::SOUND_PRIORITY, "a recorder's sound");
                use std::io::Read;
                let mut payload = Vec::new();
                let mut samples = Vec::new();
                // A byte left over when a block ends mid-sample.
                let mut odd: Option<u8> = None;
                while let Ok(desc) = protocol::read_descriptor(&mut reader) {
                    payload.resize(desc.length as usize, 0);
                    if reader.read_exact(&mut payload).is_err() {
                        break;
                    }
                    if desc.channel == channel {
                        samples.clear();
                        let mut bytes = &payload[..];
                        if let Some(b) = odd.take()
                            && let Some((&first, rest)) = bytes.split_first()
                        {
                            samples.push(i16::from_le_bytes([b, first]));
                            bytes = rest;
                        }
                        let (pairs, rest) = bytes.as_chunks::<2>();
                        samples.extend(pairs.iter().map(|p| i16::from_le_bytes(*p)));
                        odd = rest.first().copied();
                        heard(&samples);
                    } else if desc.channel == u32::MAX
                        && let Ok((_, protocol::Command::Error(e))) = protocol::Command::read_tag_prefixed(&mut std::io::Cursor::new(&payload[..]), version)
                    {
                        tracing::warn!("recorder: {e:?}");
                        break;
                    }
                }
            })
            .map_err(|e| e.to_string())?;
        Ok(Recorder { sock })
    }
}

impl Drop for Recorder {
    fn drop(&mut self) {
        let _ = self.sock.shutdown(std::net::Shutdown::Both);
    }
}

#[cfg(all(test, target_os = "linux"))]
#[path = "../../../tools/dev/test_dir.rs"]
mod sound_test_dir;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_pinned_sink_never_falls_back_to_the_default_device() {
        for name in ["", "@DEFAULT_SINK@", "headset\0phone"] {
            assert!(LiveSink::start_pinned(48_000, 2, name, || panic!()).is_err());
        }
        assert!(LiveSink::start_pinned(48_000, 3, "headset", || panic!()).is_err());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_full_sound_socket_queue_cannot_hold_startup() {
        use std::{
            os::{fd::AsRawFd as _, unix::net::UnixListener},
            time::{Duration, Instant},
        };

        let dir = sound_test_dir::with_limit("sound-", 107 - "/socket".len());
        let path = dir.path().join("socket");
        let server = UnixListener::bind(&path).unwrap();
        // SAFETY: the listener is open. Linux queues one connection with
        // a backlog of zero.
        assert_eq!(unsafe { libc::listen(server.as_raw_fd(), 0) }, 0);
        let connect = || open_sound_socket(&path, Some(Instant::now() + Duration::from_secs(2))).unwrap();
        let ordinary = connect();
        server.set_nonblocking(true).unwrap();
        let (mut peer, _) = server.accept().unwrap();
        peer.set_write_timeout(Some(Duration::from_secs(2))).unwrap();
        ordinary.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        let version = protocol::MAX_VERSION;
        protocol::write_reply_message(&mut peer, 1, &protocol::SetClientNameReply { client_id: 7 }, version).unwrap();
        let (_, reply) = protocol::read_reply_message::<protocol::SetClientNameReply>(&mut BufReader::new(ordinary), version).unwrap();
        assert_eq!(reply.client_id, 7);

        let _pending = connect();
        let (tx, rx) = mpsc::channel();
        std::thread::scope(|s| {
            s.spawn(move || {
                let until = Instant::now() + Duration::from_millis(100);
                let _ = tx.send(open_sound_socket(&path, Some(until)));
            });
            let result = rx.recv_timeout(Duration::from_secs(2));
            // Close the listener before joining even if connect blocked.
            drop(server);
            let error = result.expect("startup is still waiting for room on the socket").unwrap_err();
            assert_eq!(error.kind(), std::io::ErrorKind::TimedOut);
        });
    }

    #[test]
    fn a_slow_sound_server_cannot_hold_the_client_name_reply() {
        use std::{io::Write as _, time::Duration};

        // Only the client name exchange on a private socket pair.
        let (mut sock, peer) = UnixStream::pair().unwrap();
        let version = protocol::MAX_VERSION;
        for stream in [&sock, &peer] {
            stream.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
            stream.set_write_timeout(Some(Duration::from_secs(2))).unwrap();
        }
        let mut reply = Vec::new();
        protocol::write_reply_message(&mut reply, 1, &protocol::SetClientNameReply { client_id: 7 }, version).unwrap();
        let result = std::thread::scope(|s| {
            let client = s.spawn(move || {
                let mut reader = BufReader::new(sock.try_clone().unwrap());
                let mut r = setup_replies(&mut reader, Some(std::time::Instant::now() + Duration::from_millis(200))).unwrap();
                protocol::write_command_message(&mut sock, 1, &protocol::Command::SetClientName(protocol::Props::new()), version).unwrap();
                protocol::read_reply_message::<protocol::SetClientNameReply>(&mut r, version)
            });
            let mut peer = BufReader::new(peer);
            let (_, command) = protocol::read_command_message(&mut peer, version).unwrap();
            assert!(matches!(command, protocol::Command::SetClientName(_)));
            // Every byte arrives well within one socket timeout. The
            // complete reply would take longer than the setup budget.
            for byte in &reply[..8] {
                if peer.get_mut().write_all(std::slice::from_ref(byte)).is_err() {
                    break;
                }
                std::thread::sleep(Duration::from_millis(40));
            }
            let _ = peer.get_mut().write_all(&reply[8..]);
            drop(peer);
            client.join().unwrap()
        });
        assert!(result.is_err(), "accepted a client name reply past the setup deadline");
    }

    #[test]
    fn a_partial_sound_reply_cannot_hold_the_startup_output_query() {
        use std::{io::Write as _, time::Duration};

        // Private sockets, starting at the first output query.
        let (sock, mut peer) = UnixStream::pair().unwrap();
        let mut asker = Asker { reader: BufReader::new(sock.try_clone().unwrap()), _closer: Closer(sock.try_clone().unwrap()), sock, version: protocol::MAX_VERSION };
        peer.write_all(&[0, 0]).unwrap();
        let (tx, rx) = mpsc::channel();
        std::thread::scope(|s| {
            s.spawn(move || {
                let _ = tx.send(asker.sink(None, Duration::from_millis(75)).is_err());
            });
            let reply = rx.recv_timeout(Duration::from_secs(2));
            // Even a failed check releases the reader before joining it.
            drop(peer);
            assert!(reply.expect("the startup output query waited past its deadline"));
        });
    }

    #[test]
    fn the_sound_server_gets_a_full_cookie_even_on_a_new_account() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("cookie");
        let sent = || {
            let (mut client, server) = UnixStream::pair().unwrap();
            write_auth(&mut client, Some(&path)).unwrap();
            drop(client);
            let (_, protocol::Command::Auth(auth)) = protocol::read_command_message(&mut BufReader::new(server), protocol::MAX_VERSION).unwrap() else {
                panic!("expected AUTH");
            };
            auth.cookie
        };

        assert_eq!(sent(), vec![0; 256]);
        for len in [0, 255, 256, 257] {
            std::fs::write(&path, vec![7; len]).unwrap();
            assert_eq!(sent(), vec![if len == 256 { 7 } else { 0 }; 256]);
        }
    }
}
