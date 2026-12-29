//! The sound server's thread only hands off samples. A separate worker
//! writes each fragment and keeps the take if the microphone disappears.

use std::{
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
        mpsc::{self, SyncSender},
    },
    time::Duration,
};

use hound::{SampleFormat, WavSpec};
use olo_kit::tr;
use olo_system::recording::{Capture, CaptureStart, RATE};

use crate::audio::{Clip, Envelope, MAX_BYTES, Peak, Result, Take};

enum Fragment {
    Sound(Vec<f32>),
    Lost(String),
    Stop,
}

/// Both callbacks run on the sound server's thread. If the worker falls
/// behind, finish the take at the gap instead of joining unrelated audio.
#[derive(Clone)]
pub(super) struct Input {
    send: SyncSender<Fragment>,
    full: Arc<AtomicBool>,
}

impl Input {
    pub(super) fn samples(&self, samples: &[f32]) {
        if self.send.try_send(Fragment::Sound(samples.to_vec())).is_err() {
            self.full.store(true, Ordering::Relaxed);
        }
    }

    pub(super) fn lost(self, why: String) {
        if self.send.try_send(Fragment::Lost(why)).is_err() {
            self.full.store(true, Ordering::Relaxed);
        }
    }
}

pub struct Stop {
    start: CaptureStart,
    sender: SyncSender<Fragment>,
    latest: Arc<Mutex<Option<Clip>>>,
}

impl Stop {
    pub fn request(&self) {
        self.start.cancel();
        let _ = self.sender.try_send(Fragment::Stop);
    }

    pub fn requested(&self) -> bool {
        self.start.is_cancelled()
    }

    pub fn preview(&self) -> Option<Clip> {
        self.latest.lock().unwrap().take()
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

/// Only the native Record button calls this. The editor can cancel even
/// while the sound server is opening the stream.
pub fn start(preview: impl Fn() + Send + 'static, finished: impl FnOnce(Finished) + Send + 'static) -> Result<Stop> {
    start_with(
        |start, input| {
            let loss = input.clone();
            Capture::start_default(start, 1, "Sound Recorder", move |samples| input.samples(samples), move |why| loss.lost(why))
        },
        preview,
        finished,
    )
}

pub(super) fn start_with<Stream>(
    open: impl FnOnce(&CaptureStart, Input) -> Result<Stream> + Send + 'static,
    preview: impl Fn() + Send + 'static,
    finished: impl FnOnce(Finished) + Send + 'static,
) -> Result<Stop> {
    let start = CaptureStart::default();
    let latest = Arc::new(Mutex::new(None));
    let (sender, rx) = mpsc::sync_channel(20);
    let stop = Stop { start: start.clone(), sender: sender.clone(), latest: latest.clone() };
    std::thread::Builder::new()
        .name("sound-recorder".into())
        .spawn(move || {
            let result = record(&start, sender, rx, open, |clip| {
                if latest.lock().unwrap().replace(clip).is_none() {
                    preview();
                }
            });
            let done = result.unwrap_or_else(|why| Finished { clip: None, error: (!start.is_cancelled()).then_some(why) });
            finished(done);
        })
        .map_err(|e| e.to_string())?;
    Ok(stop)
}

fn record<Stream>(
    start: &CaptureStart,
    sender: SyncSender<Fragment>,
    rx: mpsc::Receiver<Fragment>,
    open: impl FnOnce(&CaptureStart, Input) -> Result<Stream>,
    preview: impl Fn(Clip),
) -> Result<Finished> {
    let take = Take::new(WavSpec { channels: 1, sample_rate: RATE, bits_per_sample: 16, sample_format: SampleFormat::Int })?;
    let full = Arc::new(AtomicBool::new(false));
    let capture = open(start, Input { send: sender, full: full.clone() })?;
    let mut waveform = Envelope::new(64);
    let mut bytes = Vec::new();
    let mut next = 0;
    let error = loop {
        if start.is_cancelled() {
            break None;
        }
        if full.load(Ordering::Relaxed) {
            break Some(tr!("Recording stopped because the audio could not be written fast enough.").to_owned());
        }
        let samples = match rx.recv_timeout(Duration::from_secs(5)) {
            Ok(Fragment::Sound(samples)) => samples,
            Ok(Fragment::Stop) => break None,
            Ok(Fragment::Lost(why)) => break Some(why),
            Err(_) => break Some(tr!("The microphone stopped sending audio.").to_owned()),
        };
        let n = samples.len().min(MAX_BYTES / 2 - waveform.frames);
        bytes.clear();
        bytes.extend(samples[..n].iter().flat_map(|s| ((s * 32768.0).round() as i16).to_le_bytes()));
        if let Err(e) = take.append(&bytes) {
            break Some(e.to_string());
        }
        for frame in bytes.as_chunks::<2>().0 {
            let x = i16::from_le_bytes(*frame) as f32 / 32768.0;
            let peak = Peak { low: x, high: x };
            waveform.push(peak);
        }
        if waveform.frames >= MAX_BYTES / 2 {
            break Some(tr!("Recording stopped at 256 MiB. Save this take before starting another.").to_owned());
        }
        if waveform.frames > next {
            preview(Clip { take: take.clone(), waveform: waveform.preview() });
            next = waveform.frames + RATE as usize / 10;
        }
    };
    drop(capture);
    Ok(Finished { clip: (waveform.frames != 0).then_some(Clip { take, waveform }), error })
}
