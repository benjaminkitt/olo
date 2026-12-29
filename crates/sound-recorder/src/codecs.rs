//! Decode and encode in bounded blocks on the recording worker. The
//! caller owns the destination draft and publishes it only on success.

mod aac;
mod sndfile;
#[cfg(test)]
mod tests;
mod timing;

use hound::{SampleFormat, WavReader, WavSpec};
use olo_kit::{files::entry::Entry, tr};
use olo_preview::input::ReadSeek;
use std::{
    fs::File,
    io::{BufReader, ErrorKind},
    path::Path,
    sync::atomic::{AtomicBool, Ordering},
};
use symphonia::core::{
    audio::SampleBuffer,
    codecs::{CODEC_TYPE_AAC, CODEC_TYPE_VORBIS, DecoderOptions},
    errors::Error,
    formats::FormatOptions,
    io::MediaSourceStream,
    meta::MetadataOptions,
    probe::Hint,
};

use crate::audio::{self, Clip, Result, Take};

type Progress<'a> = dyn FnMut(usize, usize) -> Result<()> + 'a;

fn error(e: impl std::fmt::Display) -> String {
    e.to_string()
}

fn check(stop: &AtomicBool) -> Result<()> {
    if stop.load(Ordering::Acquire) {
        return Err(tr!("Cancelled").to_owned());
    }
    Ok(())
}

pub(super) fn decode(path: &Path, stop: &AtomicBool, progress: &mut Progress<'_>) -> Result<Clip> {
    check(stop)?;
    let file = Entry::open_to_read(path).map_err(error)?.ok_or_else(|| tr!("This file no longer exists."))?.read_file().map_err(error)?;
    let meta = file.metadata().map_err(error)?;
    if !meta.is_file() || meta.len() > crate::timeline::PROJECT_BYTES as u64 {
        return Err(tr!("This file is too large. Choose a smaller file.").into());
    }
    let metadata = if path.extension().and_then(|e| e.to_str()).is_some_and(|e| e.eq_ignore_ascii_case("m4a")) { Some(file.try_clone().map_err(error)?) } else { None };
    let source = MediaSourceStream::new(Box::new(file), Default::default());
    let mut hint = Hint::new();
    if let Some(ext) = path.extension().and_then(|e| e.to_str()) {
        hint.with_extension(ext);
    }
    let mut stream = symphonia::default::get_probe()
        .format(&hint, source, &FormatOptions { enable_gapless: true, ..Default::default() }, &MetadataOptions::default())
        .map_err(|cause| format!("{} {cause}", tr!("Sound Recorder couldn’t recognize this audio file.")))?
        .format;
    let (track, mut decoder, expected, params) = stream
        .tracks()
        .iter()
        .find_map(|t| {
            let d = olo_preview::opus::codecs().make(&t.codec_params, &DecoderOptions::default()).ok()?;
            Some((t.id, d, t.codec_params.n_frames.unwrap_or(0) as usize, &t.codec_params))
        })
        .ok_or_else(|| tr!("This file has no supported audio track."))?;
    let edit = match params.codec {
        CODEC_TYPE_AAC if params.delay.is_none() => metadata.zip(params.sample_rate).and_then(|(file, rate)| timing::audible(&file, meta.len() as usize, track, rate, expected)),
        // For a short Vorbis file the first data page can also be the
        // last. Packets queued before the end probe lack the terminal
        // trim, but the granule position still gives the exact length.
        CODEC_TYPE_VORBIS if expected > 0 => Some(0..expected),
        _ => None,
    };
    let expected = edit.as_ref().map_or(expected, |span| span.len());
    let mut decoded = 0usize;
    // Write straight into the private take. A second temporary WAV
    // would double the space needed to reopen a long mix.
    let mut take = None;
    let mut bytes = Vec::new();
    let mut frames = 0;
    let mut buffer: Option<SampleBuffer<f32>> = None;
    loop {
        check(stop)?;
        let packet = match stream.next_packet() {
            Ok(p) => p,
            Err(Error::IoError(e)) if e.kind() == ErrorKind::UnexpectedEof => break,
            Err(e) => return Err(error(e)),
        };
        if packet.track_id() != track {
            continue;
        }
        let pcm = decoder.decode(&packet).map_err(error)?;
        let spec = WavSpec { channels: pcm.spec().channels.count() as u16, sample_rate: pcm.spec().rate, sample_format: SampleFormat::Float, bits_per_sample: 32 };
        if !(1..=2).contains(&spec.channels) {
            return Err(tr!("Choose a mono or stereo recording.").into());
        }
        audio::validate(spec)?;
        if take.is_none() {
            take = Some(Take::new(spec)?);
        }
        let output = take.as_ref().unwrap();
        if output.spec != spec {
            return Err(tr!("The channel count or sample rate changes partway through this file.").into());
        }
        let channels = spec.channels as usize;
        // Feed priming packets to the decoder. Discard their output only
        // after the overlap state for the next packet is established.
        let count = pcm.frames();
        let kept = edit.as_ref().map_or(0..count, |span| span.start.saturating_sub(decoded).min(count)..span.end.saturating_sub(decoded).min(count));
        decoded = decoded.saturating_add(count);
        // Bound each packet independently of the complete recording.
        if pcm.capacity() > 1 << 20 || kept.len() > audio::frame_limit(spec) - frames {
            return Err(tr!("The file is too large.").into());
        }
        if buffer.as_ref().is_none_or(|s| s.capacity() < pcm.capacity() * channels) {
            buffer = Some(SampleBuffer::new(pcm.capacity() as u64, *pcm.spec()));
        }
        frames += kept.len();
        let block = buffer.as_mut().unwrap();
        block.copy_interleaved_ref(pcm);
        bytes.clear();
        for &sample in &block.samples()[kept.start * channels..kept.end * channels] {
            if !sample.is_finite() {
                return Err(tr!("This recording contains invalid samples.").into());
            }
            bytes.extend_from_slice(&sample.to_le_bytes());
        }
        output.append(&bytes).map_err(error)?;
        progress(frames, expected.max(frames + 1).saturating_mul(2))?;
        if edit.as_ref().is_some_and(|span| decoded >= span.end) {
            break;
        }
    }
    if edit.is_some() && frames != expected {
        return Err(tr!("Sound Recorder couldn’t recognize this audio file.").into());
    }
    if frames == 0 {
        return Err(tr!("This recording contains no audio.").into());
    }
    let take = take.unwrap();
    let waveform = take.waveform(frames, |at, total| {
        check(stop)?;
        progress(frames + at, frames + total)
    })?;
    Ok(Clip { take, waveform })
}

struct Source<'a> {
    wav: WavReader<BufReader<&'a mut dyn ReadSeek>>,
    stop: &'a AtomicBool,
    read: usize,
}

impl Source<'_> {
    fn block(&mut self, data: &mut [f32], progress: &mut Progress<'_>) -> Result<usize> {
        check(self.stop)?;
        let spec = self.wav.spec();
        let len = data.len().min(self.wav.len() as usize - self.read);
        let samples = &mut data[..len];
        match spec.sample_format {
            SampleFormat::Int => {
                let divisor = (1u32 << (spec.bits_per_sample - 1)) as f32;
                for (out, v) in samples.iter_mut().zip(self.wav.samples::<i32>()) {
                    *out = v.map_err(error)? as f32 / divisor;
                }
            }
            SampleFormat::Float => {
                for (out, v) in samples.iter_mut().zip(self.wav.samples::<f32>()) {
                    let sample = v.map_err(error)?;
                    if !sample.is_finite() {
                        return Err(tr!("This recording contains invalid samples.").into());
                    }
                    *out = sample.clamp(-1., 1.);
                }
            }
        }
        self.read += len;
        progress(self.read, self.wav.len() as usize)?;
        Ok(len)
    }
}

pub(super) fn encode<'a>(wav: &'a mut dyn ReadSeek, destination: &mut File, extension: &str, stop: &'a AtomicBool, progress: &mut Progress<'_>) -> Result<()> {
    check(stop)?;
    let wav = WavReader::new(BufReader::new(wav)).map_err(error)?;
    audio::validate(wav.spec())?;
    if wav.len() == 0 {
        return Err(tr!("This recording contains no audio.").into());
    }
    let mut source = Source { wav, stop, read: 0 };
    match extension {
        "flac" | "ogg" | "oga" | "mp3" => sndfile::save(&mut source, destination, extension, progress),
        "aac" | "m4a" => aac::save(&mut source, destination, extension == "m4a", progress),
        _ => Err(tr!("Choose WAV, FLAC, MP3, AAC, M4A or Ogg.").into()),
    }?;
    if destination.metadata().map_err(error)?.len() > crate::timeline::PROJECT_BYTES as u64 {
        return Err(tr!("The file is too large.").into());
    }
    check(stop)
}
