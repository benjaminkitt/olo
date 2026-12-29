//! Sound callbacks only enqueue frames. The worker owns both streams and
//! the private take, including the last complete frame on input loss.

use crate::audio::{Clip, Envelope, MAX_BYTES, Peak, Result, Take};
use hound::{SampleFormat, WavSpec};
use olo_kit::tr;
use olo_preview::audio::LiveSink;
use olo_system::{
    audio::{self, Stream, Streams},
    recording::{Capture, CaptureStart, RATE},
};
use std::{
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicI8, Ordering},
        mpsc::{self, SyncSender},
    },
    time::Duration,
};

#[derive(Clone, Default, PartialEq, Eq)]
pub enum Source {
    #[default]
    Default,
    Microphone(String),
    Desktop(String),
    Application(String, Stream),
}

impl Source {
    pub fn mic(&self) -> bool {
        matches!(self, Source::Default | Source::Microphone(_))
    }

    /// A paused application can resume on the same stream. Reusing a
    /// stream index in another process is a different recording source.
    fn same_port(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Application(output, a), Self::Application(other, b)) => output == other && a.index == b.index && a.output == b.output && a.pid == b.pid && a.app == b.app,
            _ => self == other,
        }
    }
}

#[derive(Clone, Default)]
pub struct Setup {
    pub source: Source,
    pub gain: i8,
    pub stereo: bool,
    pub headphones: Option<String>,
}

#[derive(Default)]
pub struct Devices {
    pub inputs: Vec<(String, Source)>,
    pub outputs: Vec<(String, String)>,
}

impl Devices {
    pub fn index(&self, source: &Source) -> Option<usize> {
        self.inputs.iter().position(|(_, s)| s.same_port(source))
    }

    pub fn available(&self, source: &Source) -> bool {
        *source == Source::Default || self.index(source).is_some()
    }

    pub fn label(&self, source: &Source) -> &str {
        if let Some(i) = self.index(source) {
            &self.inputs[i].0
        } else if *source == Source::Default {
            tr!("Default microphone")
        } else {
            tr!("Input unavailable")
        }
    }
}

pub fn devices() -> Result<Devices> {
    let devices = audio::devices().map_err(|e| e.to_string())?;
    let mut choices = Devices::default();
    choices.inputs.push((tr!("Default microphone").into(), Source::Default));
    for mic in devices.inputs {
        choices.inputs.push((mic.description, Source::Microphone(mic.name)));
    }
    for output in devices.outputs {
        if output.name == audio::NO_OUTPUT {
            continue;
        }
        choices.inputs.push((tr!("Desktop · {}", output.description), Source::Desktop(format!("{}.monitor", output.name))));
        if output.private {
            choices.outputs.push((output.description, output.name));
        }
    }
    let mut server = Streams::open().map_err(|e| e.to_string())?;
    let outputs = server.outputs().map_err(|e| e.to_string())?;
    for stream in server.list().map_err(|e| e.to_string())? {
        if stream.pid == Some(std::process::id()) || stream.app.is_empty() {
            continue;
        }
        if let Some((_, sink)) = outputs.iter().find(|(i, _)| *i == stream.output) {
            choices.inputs.push((format!("{} · #{}", stream.app, stream.index), Source::Application(format!("{sink}.monitor"), stream)));
        }
    }
    Ok(choices)
}

enum Fragment {
    Sound(Vec<f32>),
    Lost(String),
    Pause(bool),
    Stop,
}

#[derive(Clone)]
pub(super) struct Input {
    start: CaptureStart,
    send: SyncSender<Fragment>,
    full: Arc<AtomicBool>,
}

impl Input {
    fn put(&self, fragment: Fragment) {
        if self.start.is_cancelled() || self.full.load(Ordering::Acquire) {
            return;
        }
        if self.send.try_send(fragment).is_err() {
            self.full.store(true, Ordering::Release);
        }
    }

    pub(super) fn samples(&self, samples: &[f32]) {
        self.put(Fragment::Sound(samples.to_vec()));
    }

    pub(super) fn lost(self, why: String) {
        self.put(Fragment::Lost(why));
    }
}

#[derive(Default, Clone, Copy)]
pub struct Levels {
    pub peak: [f32; 2],
    pub clipped: [bool; 2],
    pub paused: bool,
}

#[derive(Clone)]
struct Shared {
    start: CaptureStart,
    latest: Arc<Mutex<Option<Clip>>>,
    levels: Arc<Mutex<Levels>>,
    gain: Arc<AtomicI8>,
}

pub struct Stop {
    shared: Shared,
    sender: SyncSender<Fragment>,
}

impl Stop {
    pub fn request(&self) {
        self.shared.start.cancel();
        let _ = self.sender.try_send(Fragment::Stop);
    }

    pub fn requested(&self) -> bool {
        self.shared.start.is_cancelled()
    }

    pub fn pause(&self, pause: bool) -> bool {
        self.sender.try_send(Fragment::Pause(pause)).is_ok()
    }

    pub fn set_gain(&self, db: i8) {
        self.shared.gain.store(db.clamp(-36, 24), Ordering::Relaxed);
    }

    pub fn levels(&self) -> Levels {
        *self.shared.levels.lock().unwrap()
    }

    pub fn reset_clip(&self) {
        self.shared.levels.lock().unwrap().clipped = [false; 2];
    }

    pub fn preview(&self) -> Option<Clip> {
        self.shared.latest.lock().unwrap().take()
    }
}

impl Drop for Stop {
    fn drop(&mut self) {
        self.request();
    }
}

pub struct Finished {
    pub clip: Option<Clip>,
    pub error: Option<String>,
}

/// The audio server distinguishes a whole output from a single stream
/// on that output. Never substitute the monitor if a stream has ended.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum Port {
    Default,
    Fixed(String),
    Stream(String, u32),
}

pub(super) type Monitor = Box<dyn Fn(&[i16])>;

fn open(start: &CaptureStart, input: Input, port: Port, channels: u8) -> Result<impl Fn(bool) -> Result<()> + use<>> {
    let lost = input.clone();
    let got = move |samples: &[f32]| input.samples(samples);
    let lost = move |why| lost.lost(why);
    let capture = match port {
        Port::Default => Capture::start_default(start, channels, "Sound Recorder", got, lost),
        Port::Fixed(name) => Capture::start_fixed(start, &name, channels, "Sound Recorder", got, lost),
        Port::Stream(monitor, index) => Capture::start_stream(start, &monitor, index, channels, "Sound Recorder", got, lost),
    }?;
    Ok(move |paused| capture.pause(paused))
}

fn headphones(input: Input, sink: &str, channels: u8) -> Result<Monitor> {
    let sink = LiveSink::start_pinned(RATE, channels, sink, move || input.lost(tr!("Headphones disconnected.").into()))?;
    sink.set_volume(0.5);
    Ok(Box::new(move |samples| sink.push(samples)))
}

pub(super) fn connect<Stream>(
    setup: Setup,
    start: &CaptureStart,
    input: Input,
    list: impl Fn() -> Result<Devices>,
    open: impl FnOnce(&CaptureStart, Input, Port, u8) -> Result<Stream>,
    listen: impl FnOnce(Input, &str, u8) -> Result<Monitor>,
) -> Result<(Stream, Option<Monitor>)> {
    let channels = if setup.stereo { 2 } else { 1 };
    let active = || if start.is_cancelled() { Err(tr!("Cancelled").to_owned()) } else { Ok(()) };
    active()?;
    let monitor = if let Some(sink) = setup.headphones.filter(|_| setup.source.mic()) {
        if !list()?.outputs.iter().any(|(_, id)| *id == sink) {
            return Err(tr!("Headphones disconnected.").into());
        }
        active()?;
        Some(listen(input.clone(), &sink, channels)?)
    } else {
        None
    };
    if matches!(setup.source, Source::Application(..)) && !list()?.available(&setup.source) {
        return Err(tr!("That playback stream has ended. Refresh the inputs.").into());
    }
    let port = match setup.source {
        Source::Default => Port::Default,
        Source::Desktop(name) | Source::Microphone(name) => Port::Fixed(name),
        Source::Application(monitor, selected) => Port::Stream(monitor, selected.index),
    };
    active()?;
    Ok((open(start, input, port, channels)?, monitor))
}

/// The native Record button is the only route to the audio devices.
pub fn start(setup: Setup, preview: impl Fn() + Send + 'static, finished: impl FnOnce(Finished) + Send + 'static) -> Result<Stop> {
    start_with(setup.clone(), move |start, input| connect(setup, start, input, devices, open, headphones), preview, finished)
}

pub(super) fn start_with<Stream: Fn(bool) -> Result<()>>(
    setup: Setup,
    open: impl FnOnce(&CaptureStart, Input) -> Result<(Stream, Option<Monitor>)> + Send + 'static,
    preview: impl Fn() + Send + 'static,
    finished: impl FnOnce(Finished) + Send + 'static,
) -> Result<Stop> {
    let shared = Shared { start: CaptureStart::default(), latest: Default::default(), levels: Default::default(), gain: Arc::new(AtomicI8::new(setup.gain)) };
    let (sender, rx) = mpsc::sync_channel(20);
    let stop = Stop { shared: shared.clone(), sender: sender.clone() };
    std::thread::Builder::new()
        .name("sound-recorder".into())
        .spawn(move || {
            let result = record(&shared, setup, sender, rx, open, |clip| {
                if shared.latest.lock().unwrap().replace(clip).is_none() {
                    preview();
                }
            });
            finished(result.unwrap_or_else(|why| Finished { clip: None, error: (!shared.start.is_cancelled()).then_some(why) }));
        })
        .map_err(|e| e.to_string())?;
    Ok(stop)
}

fn record<Stream: Fn(bool) -> Result<()>>(
    shared: &Shared,
    setup: Setup,
    sender: SyncSender<Fragment>,
    rx: mpsc::Receiver<Fragment>,
    open: impl FnOnce(&CaptureStart, Input) -> Result<(Stream, Option<Monitor>)>,
    preview: impl Fn(Clip),
) -> Result<Finished> {
    let channels = if setup.stereo { 2 } else { 1 };
    let take = Take::new(WavSpec { channels, sample_rate: RATE, bits_per_sample: 16, sample_format: SampleFormat::Int })?;
    let full = Arc::new(AtomicBool::new(false));
    let input = Input { start: shared.start.clone(), send: sender, full: full.clone() };
    let (capture, mut monitor) = open(&shared.start, input)?;
    let mut capture = Some(capture);
    let mut waveform = Envelope::new(32);
    let mut bytes = Vec::new();
    let mut out = Vec::new();
    let mut next = 0;
    let mut paused = false;
    let stride = channels as usize;
    let mut meter = [0f32; 2];
    let error = loop {
        // Stop cuts off new input immediately. Drain frames the server
        // already delivered, even if the stop marker did not fit.
        let event = if shared.start.is_cancelled() || full.load(Ordering::Acquire) {
            capture.take();
            monitor.take();
            match rx.try_recv() {
                Ok(event) => Some(event),
                Err(_) => break full.load(Ordering::Acquire).then(|| tr!("Recording stopped because the audio could not be written fast enough.").to_owned()),
            }
        } else if paused {
            rx.recv().ok()
        } else {
            rx.recv_timeout(Duration::from_secs(5)).ok()
        };
        let samples = match event {
            Some(Fragment::Pause(on)) => {
                if let Some(pause) = &capture
                    && let Err(e) = pause(on)
                {
                    break Some(e);
                }
                paused = on;
                meter = [0.; 2];
                {
                    let mut state = shared.levels.lock().unwrap();
                    state.paused = on;
                    state.peak = meter;
                }
                preview(Clip { take: take.clone(), waveform: waveform.preview() });
                continue;
            }
            Some(Fragment::Sound(_)) if paused => continue,
            Some(Fragment::Sound(samples)) => samples,
            Some(Fragment::Stop) => break None,
            Some(Fragment::Lost(why)) => break Some(why),
            None => break Some(tr!("The microphone stopped sending audio.").to_owned()),
        };
        let available = MAX_BYTES / (2 * stride) - waveform.frames;
        let gain = 10f32.powf(shared.gain.load(Ordering::Relaxed) as f32 / 20.);
        bytes.clear();
        out.clear();
        let mut peaks = [0f32; 2];
        for frame in samples.chunks_exact(stride).take(available) {
            for (c, sample) in frame.iter().enumerate() {
                let s = sample * gain;
                peaks[c] = peaks[c].max(s.abs());
                let pcm = (s * 32768.).round() as i16;
                bytes.extend(pcm.to_le_bytes());
                if monitor.is_some() {
                    out.push(pcm);
                }
            }
        }
        if let Err(e) = take.append(&bytes) {
            break Some(e.to_string());
        }
        if let Some(sink) = &monitor
            && !shared.start.is_cancelled()
        {
            sink(&out);
        }
        for frame in bytes.chunks_exact(stride * 2) {
            let mut peak = [Peak::default(); 2];
            for (channel, raw) in frame.as_chunks::<2>().0.iter().enumerate() {
                let x = i16::from_le_bytes(*raw) as f32 / 32768.0;
                peak[channel] = Peak::default().merge(Peak { low: x, high: x });
            }
            if stride == 1 {
                peak[1] = peak[0]
            }
            waveform.push(peak);
        }
        if waveform.frames >= MAX_BYTES / (2 * stride) {
            break Some(tr!("Recording stopped at 256 MiB. Save this take before starting another.").to_owned());
        }
        // Latch overloads for every recorded fragment. A pause can
        // silence the meter between two waveform updates.
        let publish = waveform.frames > next;
        {
            let mut state = shared.levels.lock().unwrap();
            for (channel, peak) in peaks.into_iter().enumerate() {
                meter[channel] = meter[channel].max(peak);
                state.clipped[channel] |= peak >= 1.;
                if publish {
                    state.peak[channel] = meter[channel].max(state.peak[channel] * 0.6);
                }
            }
        }
        if publish {
            preview(Clip { take: take.clone(), waveform: waveform.preview() });
            meter = [0.; 2];
            next = waveform.frames + RATE as usize / 10;
        }
    };
    drop(capture);
    Ok(Finished { clip: (waveform.frames != 0).then_some(Clip { take, waveform }), error })
}
