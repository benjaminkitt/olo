//! A take holds interleaved samples in a private file. Playback and Save As
//! read the same frame range, with a new WAV header for that range.

use std::{
    io::{self, BufReader, Cursor, Read, Seek, SeekFrom, Write},
    ops::Range,
    os::unix::fs::FileExt,
    path::Path,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};

use hound::{Sample, SampleFormat, WavReader, WavSpec, WavWriter};
use olo_kit::{
    files::{
        Identity,
        entry::{Entry, Refused, System},
    },
    tr,
};
use olo_preview::input::Input;
use serde_json::{Value, json};
use tempfile::{Builder, NamedTempFile, TempPath};

// Leave room for other applications in the desktop's runtime directory.
// At 48 kHz, 16-bit mono this holds a little over 46 minutes.
pub const MAX_BYTES: usize = 256 * 1024 * 1024;

// A mix turns even a mono recording into 32-bit stereo. A full 16-bit
// mono take still fits when rendered at eight bytes per frame.
pub const MIX_FRAMES: usize = crate::timeline::PROJECT_BYTES / 8;

pub fn frame_limit(spec: WavSpec) -> usize {
    if spec.sample_format == SampleFormat::Float { MIX_FRAMES } else { MAX_BYTES / stride(spec) }
}

const BLOCK: usize = 8192;
pub type Result<T> = std::result::Result<T, String>;

fn error(e: impl std::fmt::Display) -> String {
    e.to_string()
}

fn wav_error(e: hound::Error) -> String {
    // The decoder also reports short WAV headers as an I/O error. Keep
    // the OS reason for actual read failures on the underlying file.
    match e {
        hound::Error::IoError(reason) if reason.raw_os_error().is_some() => reason.to_string(),
        _ => tr!("Choose a mono or stereo PCM or 32-bit float WAV file.").to_owned(),
    }
}

pub fn stride(spec: WavSpec) -> usize {
    usize::from(spec.channels * (spec.bits_per_sample / 8))
}

pub fn validate(spec: WavSpec) -> Result<()> {
    if !(1..=2).contains(&spec.channels)
        || !(1..=384_000).contains(&spec.sample_rate)
        || !matches!((spec.sample_format, spec.bits_per_sample), (SampleFormat::Int, 8 | 16 | 24 | 32) | (SampleFormat::Float, 32))
    {
        return Err(tr!("Choose a mono or stereo PCM or 32-bit float WAV file.").to_owned());
    }
    Ok(())
}

pub struct Take {
    file: NamedTempFile,
    pub spec: WavSpec,
}

fn prefix() -> String {
    format!(".olo-recorder-{}-", std::process::id())
}

impl Take {
    pub fn new(spec: WavSpec) -> Result<Arc<Self>> {
        validate(spec)?;
        let file = Builder::new().prefix(&prefix()).rand_bytes(24).tempfile_in(olo_xdg::runtime_dir()).map_err(error)?;
        Ok(Arc::new(Self { file, spec }))
    }

    pub fn append(&self, bytes: &[u8]) -> io::Result<()> {
        self.file.as_file().write_all(bytes)
    }

    /// The process keeps its PID across exec. A normal app launch has
    /// no authority to recover a take from a previous process.
    pub fn stamp(&self) -> Result<[u8; 24]> {
        self.file
            .path()
            .file_name()
            .and_then(|name| name.to_str())
            .and_then(|id| id.strip_prefix(&prefix()))
            .and_then(|suffix| suffix.as_bytes().try_into().ok())
            .ok_or_else(|| tr!("The recording could not be restored.").to_owned())
    }

    pub fn handoff(&self) -> Value {
        let spec = self.spec;
        json!({
            "id": self.file.path().file_name().and_then(|name| name.to_str()),
            "channels": spec.channels, "rate": spec.sample_rate,
            "bits": spec.bits_per_sample, "float": spec.sample_format == SampleFormat::Float
        })
    }

    fn recover(saved: &Value) -> Result<Arc<Self>> {
        let invalid = || tr!("The recording could not be restored.").to_owned();
        let id = saved["id"].as_str().ok_or_else(invalid)?;
        if !id.strip_prefix(&prefix()).is_some_and(|tail| tail.len() == 24 && tail.bytes().all(|c| c.is_ascii_alphanumeric())) {
            return Err(invalid());
        }
        let spec = WavSpec {
            channels: saved["channels"].as_u64().and_then(|n| n.try_into().ok()).ok_or_else(invalid)?,
            sample_rate: saved["rate"].as_u64().and_then(|n| n.try_into().ok()).ok_or_else(invalid)?,
            bits_per_sample: saved["bits"].as_u64().and_then(|n| n.try_into().ok()).ok_or_else(invalid)?,
            sample_format: if saved["float"] == true { SampleFormat::Float } else { SampleFormat::Int },
        };
        validate(spec)?;
        let entry = Entry::leaf(&olo_xdg::runtime_dir(), id.as_ref()).map_err(error)?;
        let file = entry.read_file().map_err(error)?;
        let path = TempPath::try_from_path(entry.path()).map_err(error)?;
        Ok(Arc::new(Self { file: NamedTempFile::from_parts(file, path), spec }))
    }

    pub fn input(self: &Arc<Self>, frames: Range<usize>) -> Input {
        let take = self.clone();
        Input::new("wav", "Sound Recorder", move || {
            let stream = Segment::new(take.clone(), frames.clone())?;
            let len = stream.len();
            Ok((Box::new(stream), len))
        })
    }

    pub fn waveform(self: &Arc<Self>, frames: usize, progress: impl FnMut(usize, usize) -> Result<()>) -> Result<Envelope> {
        let source = Segment::new(self.clone(), 0..frames).map_err(error)?;
        analyse(WavReader::new(BufReader::new(source)).map_err(error)?, None, progress)
    }

    pub fn read_at(&self, bytes: &mut [u8], offset: usize) -> io::Result<()> {
        self.file.as_file().read_exact_at(bytes, offset as u64)
    }

    pub fn save(self: &Arc<Self>, frames: Range<usize>, path: &Path, replacing: Option<Identity>, stop: &AtomicBool, mut progress: impl FnMut(usize, usize) -> Result<()>) -> Result<()> {
        let mut source = Segment::new(self.clone(), frames).map_err(error)?;
        publish(path, replacing, stop, |output| {
            let mut buf = vec![0; BLOCK * 8];
            let total = source.len() as usize;
            while source.position < total as u64 {
                progress(source.position as usize, total)?;
                // Segment returns the WAV header separately. After that,
                // read whole float samples even when the file gives a short
                // read. Limit only the final output, never the project take.
                let n = if self.spec.sample_format == SampleFormat::Float && source.position >= source.header.len() as u64 {
                    let n = (total - source.position as usize).min(buf.len());
                    source.read_exact(&mut buf[..n]).map_err(error)?;
                    for sample in buf[..n].as_chunks_mut::<4>().0 {
                        let value = f32::from_le_bytes(*sample);
                        if value.abs() > 1. {
                            *sample = value.clamp(-1., 1.).to_le_bytes();
                        }
                    }
                    n
                } else {
                    source.read(&mut buf).map_err(error)?
                };
                if n == 0 {
                    return Err(tr!("The recording ended before all the samples could be saved.").to_owned());
                }
                output.write_all(&buf[..n]).map_err(error)?;
            }
            progress(total, total)
        })
        .map(|_| ())
    }
}

pub fn publish(path: &Path, replacing: Option<Identity>, stop: &AtomicBool, write: impl FnOnce(&mut std::fs::File) -> Result<()>) -> Result<Identity> {
    let dest = Entry::open(path).map_err(error)?.ok_or_else(|| tr!("Choose another name for the recording."))?;
    // Permission to exchange names in this folder does not imply
    // permission to write the file. A long save can outlast a change.
    let check_write = || -> Result<()> {
        if replacing.is_some() && (!dest.writable() || dest.mode().map_err(error)?.is_some_and(|mode| mode & 0o222 == 0)) {
            return Err(tr!("This file is read-only. Use Save As to choose another file.").to_owned());
        }
        Ok(())
    };
    check_write()?;
    let mut draft = dest.draft(0o600).map_err(error)?;
    write(&mut draft.file().try_clone().map_err(error)?)?;
    let id = draft.seal(None).map_err(error)?;
    check_write()?;
    // Sealing can outlast the final progress callback. Stop may still
    // withdraw the draft until we hand it to the filesystem.
    if stop.load(Ordering::Acquire) {
        return Err(String::new());
    }
    match replacing {
        Some(id) => dest.replace(draft, &id, &System),
        None => dest.put_new(draft, &System),
    }
    .map(|_| id)
    .map_err(|reason| match reason {
        Refused::Failed { error, .. } => error.to_string(),
        Refused::Unfinished { displaced, .. } => tr!("Check the files in this folder. A copy remains under “{}”.", displaced.to_string_lossy()),
        _ => tr!("The destination changed. Choose the file again.").to_owned(),
    })
}

pub fn header(spec: WavSpec, bytes: u64) -> io::Result<Vec<u8>> {
    if bytes > (u32::MAX - 128) as u64 {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    let mut header = Cursor::new(Vec::new());
    WavWriter::new(&mut header, spec).and_then(WavWriter::finalize).map_err(io::Error::other)?;
    let mut header = header.into_inner();
    let n = header.len();
    header[4..8].copy_from_slice(&((n - 8) as u32 + bytes as u32 + (bytes % 2) as u32).to_le_bytes());
    header[n - 4..].copy_from_slice(&(bytes as u32).to_le_bytes());
    Ok(header)
}

/// Read a WAV header followed by exactly the samples in the selection.
/// Independent file offsets let a preview seek without copying the audio.
struct Segment {
    take: Arc<Take>,
    header: Vec<u8>,
    start: u64,
    bytes: u64,
    position: u64,
}

impl Segment {
    fn new(take: Arc<Take>, frames: Range<usize>) -> io::Result<Self> {
        let width = stride(take.spec);
        if frames.is_empty() || frames.end > frame_limit(take.spec) {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        let bytes = (frames.len() * width) as u64;
        let header = header(take.spec, bytes)?;
        Ok(Self { take, header, start: (frames.start * width) as u64, bytes, position: 0 })
    }

    fn len(&self) -> u64 {
        self.header.len() as u64 + self.bytes + self.bytes % 2
    }
}

impl Read for Segment {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if self.position >= self.len() || buf.is_empty() {
            return Ok(0);
        }
        let n = if self.position < self.header.len() as u64 {
            (&self.header[self.position as usize..]).read(buf)?
        } else {
            let at = self.position - self.header.len() as u64;
            if at == self.bytes {
                buf[0] = 0; // RIFF pads odd chunks to the next word.
                1
            } else {
                let n = buf.len().min((self.bytes - at) as usize);
                self.take.file.as_file().read_at(&mut buf[..n], self.start + at)?
            }
        };
        self.position += n as u64;
        Ok(n)
    }
}

impl Seek for Segment {
    fn seek(&mut self, pos: SeekFrom) -> io::Result<u64> {
        self.position = match pos {
            SeekFrom::Start(p) => Some(p),
            SeekFrom::End(d) => self.len().checked_add_signed(d),
            SeekFrom::Current(d) => self.position.checked_add_signed(d),
        }
        .ok_or(io::ErrorKind::InvalidInput)?;
        Ok(self.position)
    }
}

/// Both channels contribute to the extrema. Opposite phases must not
/// cancel in the display.
#[derive(Clone, Copy, Default)]
pub struct Peak {
    pub low: f32,
    pub high: f32,
}

impl Peak {
    pub fn merge(self, other: Self) -> Self {
        Self { low: self.low.min(other.low), high: self.high.max(other.high) }
    }
}

fn merge_stereo(a: [Peak; 2], b: [Peak; 2]) -> [Peak; 2] {
    [a[0].merge(b[0]), a[1].merge(b[1])]
}

#[derive(Clone)]
pub struct Envelope {
    pub frames: usize,
    step: usize,
    peaks: Vec<[Peak; 2]>,
}

impl Envelope {
    pub fn ready(&self) -> bool {
        !self.peaks.is_empty()
    }

    pub fn new(step: usize) -> Self {
        Self { frames: 0, step: step.max(1), peaks: Vec::new() }
    }

    pub fn push(&mut self, frame: [Peak; 2]) {
        if self.frames.is_multiple_of(self.step) {
            if self.peaks.len() == 65_536 {
                for i in 0..self.peaks.len() / 2 {
                    self.peaks[i] = merge_stereo(self.peaks[2 * i], self.peaks[2 * i + 1]);
                }
                self.peaks.truncate(self.peaks.len() / 2);
                self.step *= 2;
            }
            self.peaks.push(frame);
        } else if let Some(last) = self.peaks.last_mut() {
            *last = merge_stereo(*last, frame);
        }
        self.frames += 1;
    }

    pub fn peak(&self, range: Range<usize>) -> Peak {
        let [l, r] = self.stereo(range);
        l.merge(r)
    }

    pub fn stereo(&self, range: Range<usize>) -> [Peak; 2] {
        let first = (range.start / self.step).min(self.peaks.len());
        let end = range.end.div_ceil(self.step).min(self.peaks.len());
        self.peaks[first..end].iter().copied().fold([Peak::default(); 2], merge_stereo)
    }

    pub fn preview(&self) -> Self {
        let width = self.peaks.len().div_ceil(2048).max(1);
        let peaks = self.peaks.chunks(width).map(|chunk| chunk.iter().copied().fold([Peak::default(); 2], merge_stereo)).collect();
        Self { frames: self.frames, step: self.step * width, peaks }
    }
}

#[derive(Clone)]
pub struct Clip {
    pub take: Arc<Take>,
    pub waveform: Envelope,
}

impl Clip {
    pub fn read(reader: impl Read, progress: impl FnMut(usize, usize) -> Result<()>) -> Result<Self> {
        let reader = WavReader::new(BufReader::new(reader.take(crate::timeline::PROJECT_BYTES as u64 + 1_048_576))).map_err(wav_error)?;
        let take = Take::new(reader.spec())?;
        let waveform = analyse(reader, Some(&take), progress)?;
        Ok(Self { take, waveform })
    }

    pub fn open(path: &Path, progress: impl FnMut(usize, usize) -> Result<()>) -> Result<Self> {
        let file = Entry::open_to_read(path).map_err(error)?.ok_or_else(|| tr!("This file no longer exists."))?.read_file().map_err(error)?;
        let before = Identity::of(&file.metadata().map_err(error)?);
        // Bound skipped RIFF chunks as well as the audio data.
        let clip = Self::read(&file, progress)?;
        if before != Identity::of(&file.metadata().map_err(error)?) {
            return Err(tr!("This file changed while it was opening. Choose it again.").to_owned());
        }
        Ok(clip)
    }

    pub fn restore(saved: &Value, progress: impl FnMut(usize, usize) -> Result<()>) -> Result<Self> {
        let take = Take::recover(saved)?;
        let len = take.file.as_file().metadata().map_err(error)?.len();
        if len > (frame_limit(take.spec) * stride(take.spec)) as u64 {
            return Err(tr!("The recording is too large to restore.").to_owned());
        }
        let frames = len as usize / stride(take.spec);
        let waveform = match take.waveform(frames, progress) {
            Ok(wave) => wave,
            // Cancel stops rebuilding the display. Keep the complete
            // recording available for playback and saving.
            Err(why) if why.is_empty() => Envelope { frames, step: 1, peaks: vec![] },
            Err(why) => return Err(why),
        };
        Ok(Self { take, waveform })
    }
}

fn analyse(reader: WavReader<impl Read>, copy: Option<&Take>, mut progress: impl FnMut(usize, usize) -> Result<()>) -> Result<Envelope> {
    let frames = reader.duration() as usize;
    let spec = reader.spec();
    if frames == 0 {
        return Err(tr!("The WAV file contains no audio.").to_owned());
    }
    if frames > frame_limit(spec) {
        return Err(if spec.sample_format == SampleFormat::Float { tr!("The file is too large.").into() } else { tr!("Choose a WAV file with up to 256 MiB of audio.").into() });
    }
    let mut wave = Envelope::new(frames.div_ceil(65_536));
    let mut bytes = Vec::with_capacity(BLOCK * stride(spec));
    let mut frame = [Peak::default(); 2];
    let mut sample = |i: usize, x: f32, bytes: &mut Vec<u8>| -> Result<()> {
        if !x.is_finite() {
            return Err(tr!("This WAV file contains invalid samples.").to_owned());
        }
        let channel = i % spec.channels as usize;
        frame[channel] = Peak::default().merge(Peak { low: x, high: x });
        if spec.channels == 1 {
            frame[1] = frame[0];
        }
        if (i + 1).is_multiple_of(spec.channels as usize) {
            wave.push(std::mem::take(&mut frame));
            if wave.frames.is_multiple_of(BLOCK) || wave.frames == frames {
                progress(wave.frames, frames)?;
                if let Some(take) = copy {
                    take.append(bytes).map_err(error)?;
                    bytes.clear();
                }
            }
        }
        Ok(())
    };

    match spec.sample_format {
        SampleFormat::Int => {
            let scale = (1u32 << (spec.bits_per_sample - 1)) as f32;
            for (i, x) in reader.into_samples::<i32>().enumerate() {
                let x = x.map_err(wav_error)?;
                if copy.is_some() {
                    x.write(&mut bytes, spec.bits_per_sample).map_err(error)?;
                }
                sample(i, x as f32 / scale, &mut bytes)?;
            }
        }
        SampleFormat::Float => {
            for (i, x) in reader.into_samples::<f32>().enumerate() {
                let x = x.map_err(wav_error)?;
                if copy.is_some() {
                    bytes.extend(x.to_le_bytes());
                }
                sample(i, x, &mut bytes)?;
            }
        }
    }
    Ok(wave)
}
