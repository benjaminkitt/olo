//! Short game sounds, mixed on one worker per audible window. PulseAudio
//! asks for each block. Between cues the worker sleeps with no open stream.

use std::{
    ffi::CString,
    fs::OpenOptions,
    io::{BufReader, Read as _},
    os::unix::{fs::OpenOptionsExt as _, net::UnixStream},
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
        mpsc::{self, Receiver, SyncSender},
    },
    time::{Duration, Instant},
};

use anyhow::{Result, ensure};
use otalk_runtime::{MAX_TONES, Tone};
use pulseaudio::protocol::{self as pulse, Command, Prop};

const RATE: u32 = 48_000;
const MS: usize = RATE as usize / 1000;
const QUEUE: usize = 4;
const VOICES: usize = 2 * MAX_TONES;
const STALE: Duration = Duration::from_millis(200);
const TIMEOUT: Duration = Duration::from_millis(500);

#[derive(Default)]
pub(crate) struct Player {
    port: Option<Port>,
}

struct Port {
    send: SyncSender<Batch>,
    epoch: Arc<AtomicU64>,
}

struct Batch {
    epoch: u64,
    at: Instant,
    tones: Vec<Tone>,
}

impl Player {
    pub(crate) fn play(&mut self, mut tones: Vec<Tone>) {
        if Tone::voices(&tones) > MAX_TONES || tones.iter().any(|t| t.validate().is_err()) {
            return;
        }
        if let Some(at) = tones.iter().rposition(|t| t.wave == "quiet") {
            self.stop();
            tones.drain(..=at);
        }
        tones.retain(|t| t.volume > 0.);
        if tones.is_empty() {
            return;
        }
        if self.port.is_none() {
            let (send, receive) = mpsc::sync_channel(QUEUE);
            let epoch = Arc::new(AtomicU64::new(0));
            let current = epoch.clone();
            if std::thread::Builder::new().name("otalk-sound".into()).spawn(move || worker(receive, current)).is_err() {
                return;
            }
            self.port = Some(Port { send, epoch });
        }
        let port = self.port.as_ref().unwrap();
        // Drop a whole cue on overload. Never wait for the sound server
        // or play a growing backlog of events after the game moves on.
        let batch = Batch { epoch: port.epoch.load(Ordering::Acquire), at: Instant::now(), tones };
        if let Err(mpsc::TrySendError::Disconnected(_)) = port.send.try_send(batch) {
            self.port = None;
        }
    }

    pub(crate) fn stop(&mut self) {
        // A stop must work even with a full queue.
        if let Some(port) = &self.port {
            port.epoch.fetch_add(1, Ordering::Release);
        }
    }
}

impl Drop for Player {
    fn drop(&mut self) {
        self.stop();
    }
}

enum Wave {
    Sine,
    Triangle,
    Square,
    Noise,
    Reed,
}

struct Voice {
    wave: Wave,
    wait: usize,
    age: usize,
    length: usize,
    attack: f64,
    release: f64,
    level: f64,
    phase: f64,
    step: f64,
    ratio: f64,
    seed: u32,
    breath: f64,
}

impl Voice {
    fn new(tone: Tone, wait: usize, seed: u32) -> Self {
        let length = tone.length_ms as usize * MS;
        let wave = match tone.wave.as_str() {
            "triangle" => Wave::Triangle,
            "square" => Wave::Square,
            "noise" => Wave::Noise,
            "reed" => Wave::Reed,
            _ => Wave::Sine,
        };
        Self {
            wave,
            wait: wait + tone.delay_ms as usize * MS,
            age: 0,
            length,
            attack: (length / 5).min(3 * MS) as f64,
            release: (length / 3).min(14 * MS) as f64,
            level: tone.volume * 0.38,
            phase: 0.,
            step: tone.from / f64::from(RATE),
            // Equal steps in pitch, with continuous phase through the glide.
            ratio: (tone.to / tone.from).powf(1. / (length - 1) as f64),
            seed,
            breath: 0.,
        }
    }

    fn noise(&mut self, step: f64) -> f64 {
        self.seed ^= self.seed << 13;
        self.seed ^= self.seed >> 17;
        self.seed ^= self.seed << 5;
        let white = f64::from(self.seed as i32) / 2147483648.;
        let speed = std::f64::consts::TAU * step;
        let alpha = speed / (1. + speed);
        self.breath += alpha * (white - self.breath);
        self.breath / alpha.sqrt()
    }

    fn next(&mut self) -> f64 {
        let (phase, step) = (self.phase, self.step);
        let angle = std::f64::consts::TAU * phase;
        let age = self.age as f64;
        let fraction = age / self.length as f64;
        let env = ease(age / self.attack) * ease((self.length - self.age - 1) as f64 / self.release);
        let mut stride = step;
        let wave = match self.wave {
            Wave::Sine => angle.sin(),
            Wave::Triangle => 1. - 4. * ((phase + 0.25).fract() - 0.5).abs(),
            Wave::Square => {
                // Smooth each edge over two samples (polyBLEP).
                let square = if phase < 0.5 { 1. } else { -1. };
                0.68 * (square + edge(phase, step) - edge((phase + 0.5).fract(), step))
            }
            Wave::Noise => self.noise(step) * (1. - 0.65 * fraction),
            Wave::Reed => {
                // A voiced attack with a little breath and pitch variation.
                // Roll the third harmonic off before it reaches Nyquist.
                let breath = self.noise(step * 1.5);
                stride *= 1. + 0.07 * breath;
                let (s, c) = angle.sin_cos();
                let third = s * (3. - 4. * s * s) * ease((0.16 - step).max(0.) / 0.04);
                (0.8 * s + 0.7 * s * c + 0.22 * third + 0.24 * breath) * (1. - 0.55 * fraction)
            }
        };
        self.phase = (phase + stride).fract();
        self.step *= self.ratio;
        self.age += 1;
        wave * self.level * env
    }
}

fn ease(x: f64) -> f64 {
    let x = x.min(1.);
    x * x * (3. - 2. * x)
}

fn edge(p: f64, step: f64) -> f64 {
    if p < step {
        -(1. - p / step).powi(2)
    } else if p > 1. - step {
        (1. - (1. - p) / step).powi(2)
    } else {
        0.
    }
}

#[derive(Default)]
struct Mixer {
    voices: Vec<Voice>,
    seed: u32,
}

impl Mixer {
    fn add(&mut self, tones: Vec<Tone>, wait: usize) {
        if self.voices.len() + tones.len() > VOICES {
            return;
        }
        for tone in tones {
            self.seed = self.seed.wrapping_add(0x9e37_79b9);
            self.voices.push(Voice::new(tone, wait, self.seed));
        }
    }

    fn render(&mut self, out: &mut [u8]) -> usize {
        let mut written = 0;
        for sample in out.as_chunks_mut::<2>().0 {
            if self.voices.is_empty() {
                break;
            }
            let mut mix: f64 = 0.;
            self.voices.retain_mut(|v| {
                if v.wait != 0 {
                    v.wait -= 1;
                    return true;
                }
                mix += v.next();
                v.age < v.length
            });
            // Quiet notes stay linear. Loud chords approach 95% of full scale.
            let over = mix.abs() - 0.65;
            let level = if over > 0. { (0.65 + 0.30 * over / (0.30 + over)).copysign(mix) } else { mix };
            sample.copy_from_slice(&((level * f64::from(i16::MAX)).round() as i16).to_le_bytes());
            written += 2;
        }
        written
    }
}

fn worker(rx: Receiver<Batch>, epoch: Arc<AtomicU64>) {
    // Unit tests exercise the protocol on socket pairs only.
    if cfg!(test) {
        return;
    }
    let Ok(runtime) = tokio::runtime::Builder::new_current_thread().enable_io().enable_time().build() else { return };
    let mut retry = Instant::now();
    let mut next = None;
    while let Some(batch) = next.take().or_else(|| rx.recv().ok()) {
        if batch.epoch != epoch.load(Ordering::Acquire) || batch.at.elapsed() > STALE || Instant::now() < retry {
            continue;
        }
        match Stream::connect(&runtime).and_then(|stream| stream.play(batch, &rx, &epoch)) {
            Ok(pending) => next = pending,
            Err(_) => retry = Instant::now() + TIMEOUT,
        }
    }
}

struct Stream {
    io: BufReader<UnixStream>,
    version: u16,
    channel: u32,
    requested: u32,
}

impl Stream {
    fn connect(runtime: &tokio::runtime::Runtime) -> Result<Self> {
        let path = if let Some(server) = std::env::var_os("PULSE_SERVER") {
            // Respect an explicitly isolated session, even if its server is down.
            server.to_str().and_then(|s| s.strip_prefix("unix:")).map(std::path::PathBuf::from)
        } else {
            pulseaudio::socket_path_from_env()
        };
        let Some(path) = path.filter(|p| p.is_absolute()) else { anyhow::bail!("No local sound server.") };
        let socket = runtime.block_on(async { tokio::time::timeout(TIMEOUT, tokio::net::UnixStream::connect(path)).await })??.into_std()?;
        socket.set_nonblocking(false)?;
        socket.set_read_timeout(Some(TIMEOUT))?;
        socket.set_write_timeout(Some(TIMEOUT))?;
        let mut io = BufReader::new(socket);
        // PipeWire expects 256 bytes even on a new account with no cookie.
        let mut cookie = Vec::new();
        if let Some(path) = pulseaudio::cookie_path_from_env()
            && let Ok(file) = OpenOptions::new().read(true).custom_flags(libc::O_NONBLOCK | libc::O_NOFOLLOW).open(path)
            && file.metadata().is_ok_and(|m| m.is_file())
        {
            let _ = file.take(257).read_to_end(&mut cookie);
        }
        if cookie.len() != 256 {
            cookie = vec![0; 256];
        }
        let auth = pulse::AuthParams { version: pulse::MAX_VERSION, supports_shm: false, supports_memfd: false, cookie };
        pulse::write_command_message(io.get_mut(), 0, &Command::Auth(auth), pulse::MAX_VERSION)?;
        let (_, reply) = pulse::read_reply_message::<pulse::AuthReply>(&mut io, pulse::MAX_VERSION)?;
        let version = reply.version.min(pulse::MAX_VERSION);
        let mut client = pulse::Props::new();
        client.set(Prop::ApplicationName, c"OTalk");
        client.set(Prop::ApplicationIconName, c"otalk");
        client.set(Prop::ApplicationProcessId, CString::new(std::process::id().to_string())?);
        client.set(Prop::ApplicationProcessBinary, c"otalk");
        if let Ok(name) = std::env::var("USER") {
            client.set(Prop::ApplicationProcessUser, CString::new(name)?);
        }
        if let Ok(name) = std::fs::read_to_string("/proc/sys/kernel/hostname") {
            client.set(Prop::ApplicationProcessHost, CString::new(name.trim())?);
        }
        pulse::write_command_message(io.get_mut(), 1, &Command::SetClientName(client), version)?;
        pulse::read_reply_message::<pulse::SetClientNameReply>(&mut io, version)?;
        let bytes = |ms| ms * (2 * RATE / 1000);
        let mut props = pulse::Props::new();
        props.set(Prop::MediaName, c"Game sounds");
        props.set(Prop::MediaRole, c"game");
        let params = pulse::PlaybackStreamParams {
            sample_spec: pulse::SampleSpec { format: pulse::SampleFormat::S16Le, channels: 1, sample_rate: RATE },
            channel_map: pulse::ChannelMap::mono(),
            cvolume: Some(pulse::ChannelVolume::norm(1)),
            sink_name: Some(pulse::DEFAULT_SINK.to_owned()),
            buffer_attr: pulse::stream::BufferAttr { max_length: u32::MAX, target_length: bytes(24), pre_buffering: bytes(1), minimum_request_length: bytes(6), fragment_size: u32::MAX },
            flags: pulse::stream::StreamFlags { adjust_latency: true, ..Default::default() },
            props,
            ..Default::default()
        };
        pulse::write_command_message(io.get_mut(), 2, &Command::CreatePlaybackStream(params), version)?;
        let (_, info) = pulse::read_reply_message::<pulse::CreatePlaybackStreamReply>(&mut io, version)?;
        Ok(Self { io, version, channel: info.channel, requested: info.requested_bytes })
    }

    fn play(mut self, batch: Batch, rx: &Receiver<Batch>, current: &AtomicU64) -> Result<Option<Batch>> {
        let (epoch, since) = (batch.epoch, batch.at);
        if since.elapsed() > STALE {
            return Ok(None);
        }
        let mut mixer = Mixer::default();
        mixer.add(batch.tones, 0);
        let mut frames = 0;
        let mut bytes = [0; 2 * 10 * MS];
        let mut pending = None;
        let mut draining = false;
        loop {
            if current.load(Ordering::Acquire) != epoch {
                pulse::write_command_message(self.io.get_mut(), 4, &Command::FlushPlaybackStream(self.channel), self.version)?;
                return Ok(pending);
            }
            if self.requested > 0 && !draining {
                for _ in 0..QUEUE {
                    let Ok(next) = rx.try_recv() else { break };
                    if next.epoch != epoch {
                        pending = Some(next);
                        break;
                    }
                    if next.at.elapsed() <= STALE {
                        let at = (next.at.duration_since(since).as_secs_f64() * f64::from(RATE)).round() as usize;
                        mixer.add(next.tones, at.saturating_sub(frames));
                    }
                }
                if pending.is_some() {
                    continue;
                }
                let n = (self.requested as usize).min(bytes.len());
                ensure!(n >= 2, "Invalid sample request.");
                let made = mixer.render(&mut bytes[..n]);
                if current.load(Ordering::Acquire) != epoch {
                    continue;
                }
                pulse::write_memblock(self.io.get_mut(), self.channel, &bytes[..made], 0)?;
                self.requested -= made as u32;
                frames += made / 2;
                if !mixer.voices.is_empty() {
                    continue;
                }
                pulse::write_command_message(self.io.get_mut(), 3, &Command::DrainPlaybackStream(self.channel), self.version)?;
                draining = true;
            }
            match pulse::read_command_message(&mut self.io, self.version)? {
                (3, Command::Reply) if draining => return Ok(None),
                (_, Command::Request(req)) if req.channel == self.channel => self.requested = req.length,
                (_, Command::Error(_)) => anyhow::bail!("The sound server closed this stream."),
                _ => {}
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tone(wave: &str, length_ms: i64) -> Tone {
        Tone { wave: wave.into(), from: 400., to: 400., length_ms, volume: 1., delay_ms: 0 }
    }

    fn samples(tones: Vec<Tone>, block: usize) -> Vec<i16> {
        let mut mixer = Mixer::default();
        mixer.add(tones, 0);
        let mut bytes = vec![0; block * 2];
        let mut pcm = Vec::new();
        loop {
            let n = mixer.render(&mut bytes);
            if n == 0 {
                return pcm;
            }
            pcm.extend(bytes[..n].as_chunks::<2>().0.iter().map(|b| i16::from_le_bytes(*b)));
        }
    }

    #[test]
    fn each_wave_starts_and_ends_at_zero_and_keeps_phase_across_requests() {
        let mut distinct = std::collections::HashSet::new();
        for wave in ["sine", "triangle", "square", "noise", "reed"] {
            let note = Tone { from: 180., to: 550., delay_ms: 7, ..tone(wave, 45) };
            let pcm = samples(vec![note.clone()], 73);
            assert_eq!(pcm.len(), 52 * MS);
            assert!(pcm[..=7 * MS].iter().all(|v| *v == 0));
            assert_eq!(pcm.last(), Some(&0));
            assert!(pcm.iter().any(|v| v.abs() > 1500));
            assert_eq!(pcm, samples(vec![note], 4096));
            assert!(distinct.insert(pcm));
            let shortest = samples(vec![Tone { from: 35., to: 8000., ..tone(wave, 1) }], 9);
            assert_eq!(shortest.len(), MS);
            assert_eq!((shortest[0], shortest[MS - 1]), (0, 0));
        }
    }

    #[test]
    fn pitch_reaches_the_requested_frequency_in_both_directions() {
        for (from, to) in [(200., 1200.), (1200., 200.)] {
            let mut voice = Voice::new(Tone { from, to, ..tone("sine", 500) }, 0, 1);
            assert_eq!(voice.step, from / f64::from(RATE));
            for _ in 1..voice.length {
                voice.next();
            }
            assert!((voice.step * f64::from(RATE) - to).abs() < 0.0001);
        }
    }

    #[test]
    fn chords_share_one_clock_and_loud_unison_keeps_headroom() {
        let mut second = tone("sine", 20);
        second.delay_ms = 10;
        let first = samples(vec![tone("sine", 20)], 480);
        let both = samples(vec![tone("sine", 20), second], 197);
        assert_eq!(both.len(), 30 * MS);
        assert_eq!(both[..10 * MS], first[..10 * MS]);
        assert_eq!(both[20 * MS..], first[10 * MS..]);
        assert!(both.iter().map(|s| s.abs()).max() > first.iter().map(|s| s.abs()).max());
        let mut mixer = Mixer::default();
        for _ in 0..4 {
            mixer.add(vec![tone("square", 20); MAX_TONES], 0);
        }
        assert_eq!(mixer.voices.len(), VOICES);
        let peak = samples(vec![tone("square", 20); VOICES], 181).into_iter().map(i16::abs).max().unwrap();
        assert!((28000..31200).contains(&peak));
    }

    #[test]
    fn bad_or_silent_batches_do_not_start_a_worker() {
        let mut player = Player::default();
        player.play(vec![tone("sine", 20); MAX_TONES + 1]);
        player.play(vec![tone("sine", 20), tone("bad", 20)]);
        player.play(vec![Tone { to: f64::NAN, ..tone("reed", 20) }]);
        player.play(vec![Tone { volume: 0., ..tone("noise", 20) }]);
        assert!(player.port.is_none());
    }

    #[test]
    fn stop_bypasses_a_full_queue_and_quiet_preserves_the_new_notes() {
        let (send, rx) = mpsc::sync_channel(1);
        let epoch = Arc::new(AtomicU64::new(0));
        let mut player = Player { port: Some(Port { send, epoch: epoch.clone() }) };
        player.play(vec![tone("sine", 40)]);
        player.play(vec![tone("square", 40)]);
        player.stop();
        assert_ne!(rx.try_recv().unwrap().epoch, epoch.load(Ordering::Acquire));
        let stop = Tone { wave: "quiet".into(), from: 0., to: 0., length_ms: 0, volume: 0., delay_ms: 0 };
        player.play(vec![tone("noise", 20), stop, tone("reed", 80)]);
        let current = rx.try_recv().unwrap();
        assert_eq!(current.tones, [tone("reed", 80)]);
        assert_eq!(current.epoch, 2);
        let mut chord = vec![Tone { wave: "quiet".into(), from: 0., to: 0., length_ms: 0, volume: 0., delay_ms: 0 }];
        chord.extend(vec![tone("sine", 20); MAX_TONES]);
        player.play(chord);
        let latest = rx.try_recv().unwrap();
        assert_eq!(latest.tones.len(), MAX_TONES);
        drop(player);
        assert_ne!(epoch.load(Ordering::Acquire), latest.epoch);
    }

    fn pair() -> (Stream, BufReader<UnixStream>) {
        let (client, server) = UnixStream::pair().unwrap();
        for socket in [&client, &server] {
            socket.set_read_timeout(Some(TIMEOUT)).unwrap();
            socket.set_write_timeout(Some(TIMEOUT)).unwrap();
        }
        (Stream { io: BufReader::new(client), version: pulse::MAX_VERSION, channel: 7, requested: 8 * MS as u32 }, BufReader::new(server))
    }

    #[test]
    fn pulse_requests_only_receive_the_queued_samples_then_drain() -> Result<()> {
        let (stream, mut server) = pair();
        let (_tx, rx) = mpsc::sync_channel(1);
        let request = Command::Request(pulse::Request { channel: 7, length: 16 * MS as u32 });
        pulse::write_command_message(server.get_mut(), u32::MAX, &request, pulse::MAX_VERSION)?;
        pulse::write_ack_message(server.get_mut(), 3)?;
        let batch = Batch { at: Instant::now(), epoch: 0, tones: vec![tone("triangle", 10)] };
        assert!(stream.play(batch, &rx, &AtomicU64::new(0))?.is_none());
        let mut pcm = Vec::new();
        for count in [4, 6] {
            let header = pulse::read_descriptor(&mut server)?;
            assert_eq!((header.channel, header.length), (7, (count * MS * 2) as u32));
            let mut chunk = vec![0; header.length as usize];
            server.read_exact(&mut chunk)?;
            pcm.extend(chunk);
        }
        let expected: Vec<_> = samples(vec![tone("triangle", 10)], 123).into_iter().flat_map(i16::to_le_bytes).collect();
        assert_eq!(pcm, expected);
        assert!(matches!(pulse::read_command_message(&mut server, pulse::MAX_VERSION)?, (3, Command::DrainPlaybackStream(7))));
        Ok(())
    }

    #[test]
    fn blur_discards_an_already_delivered_cue_before_the_first_sample() -> Result<()> {
        let (stream, mut server) = pair();
        let (_tx, rx) = mpsc::sync_channel(1);
        let batch = Batch { at: Instant::now(), epoch: 0, tones: vec![tone("reed", 90)] };
        assert!(stream.play(batch, &rx, &AtomicU64::new(1))?.is_none());
        assert!(matches!(pulse::read_command_message(&mut server, pulse::MAX_VERSION)?, (4, Command::FlushPlaybackStream(7))));
        Ok(())
    }
}
