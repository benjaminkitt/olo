//! Give the encoder one block of PCM per call. For .aac it supplies ADTS
//! headers. For .m4a the same access units go into a timed MP4 audio track.

use super::{File, Progress, Result, Source, check, error, tr};
use libloading::Library;
use mp4::{AacConfig, ChannelConfig, Mp4Config, Mp4Sample, Mp4Writer, SampleFreqIndex, TrackConfig};
use std::{
    ffi::{c_int, c_uint, c_void},
    io::{BufWriter, Write},
    ptr::{null, null_mut},
};

type Handle = *mut c_void;
type Open = unsafe extern "C" fn(*mut Handle, c_uint, c_uint) -> c_int;
type Close = unsafe extern "C" fn(*mut Handle) -> c_int;
type Set = unsafe extern "C" fn(Handle, c_int, c_uint) -> c_int;
type Encode = unsafe extern "C" fn(Handle, *const Buffers, *const Buffers, *const InArgs, *mut OutArgs) -> c_int;
type Info = unsafe extern "C" fn(Handle, *mut EncoderInfo) -> c_int;

// FDK AAC v2 AACENC_InfoStruct. The core delay is in PCM frames, even
// when the encoder consumes interleaved stereo samples.
#[repr(C)]
struct EncoderInfo {
    max_output: c_uint,
    max_ancillary: c_uint,
    buffered: c_uint,
    channels: c_uint,
    frame_length: c_uint,
    delay: c_uint,
    core_delay: c_uint,
    config: [u8; 64],
    config_length: c_uint,
}

struct Encoder(Handle, Close);
impl Drop for Encoder {
    fn drop(&mut self) {
        // SAFETY: only a successful open constructs this owner. The caller
        // holds the library through the encoder's lifetime.
        unsafe {
            (self.1)(&mut self.0);
        }
    }
}

#[repr(C)]
struct Buffers {
    count: c_int,
    data: *mut *mut c_void,
    ids: *mut c_int,
    sizes: *mut c_int,
    strides: *mut c_int,
}

#[repr(C)]
struct InArgs {
    samples: c_int,
    ancillary: c_int,
}
#[repr(C)]
#[derive(Default)]
struct OutArgs {
    bytes: c_int,
    consumed: c_int,
    ancillary: c_int,
    reservoir: c_int,
}

fn invalid() -> String {
    tr!("The AAC encoder couldn’t finish this recording.").to_owned()
}

pub(super) fn save(source: &mut Source<'_>, file: &mut File, container: bool, progress: &mut Progress<'_>) -> Result<()> {
    let spec = source.wav.spec();
    let channels = spec.channels as usize;
    let rate = spec.sample_rate;
    let freq_index = (0..=12u8)
        .filter_map(|i| SampleFreqIndex::try_from(i).ok())
        .find(|index| index.freq() == rate && (8000..=48000).contains(&rate))
        .ok_or_else(|| tr!("For AAC, use a standard sample rate between 8 and 48 kHz."))?;
    let bitrate = (rate * 2).min(96000) * channels as u32;
    let missing = |_| tr!("AAC export needs libfdk-aac. You can export a WAV file instead.").to_owned();
    // SAFETY: FDK AAC v2 C interface, with the library held for the full
    // conversion. The encoder reads interleaved signed 16-bit samples.
    let lib = unsafe { Library::new("libfdk-aac.so.2") }.map_err(missing)?;
    let (open, close, set, encode) = unsafe {
        (
            lib.get::<Open>(b"aacEncOpen\0").map_err(missing)?,
            lib.get::<Close>(b"aacEncClose\0").map_err(missing)?,
            lib.get::<Set>(b"aacEncoder_SetParam\0").map_err(missing)?,
            lib.get::<Encode>(b"aacEncEncode\0").map_err(missing)?,
        )
    };
    let mut handle = null_mut();
    if unsafe { open(&mut handle, 0, channels as u32) } != 0 || handle.is_null() {
        return Err(invalid());
    }
    let enc = Encoder(handle, *close);
    // AAC-LC, sample rate, mono or stereo, bits/second, and RAW or ADTS.
    for (param, value) in [(0x0100, 2), (0x0103, rate), (0x0106, channels as u32), (0x0101, bitrate), (0x0300, if container { 0 } else { 2 })] {
        if unsafe { set(enc.0, param, value) } != 0 {
            return Err(invalid());
        }
    }
    // Null arguments initialize the encoder after the last parameter.
    if unsafe { encode(enc.0, null(), null(), null(), null_mut()) } != 0 {
        return Err(invalid());
    }
    let frames = source.wav.duration();
    let delay = if container {
        // SAFETY: The v2 symbol accepts a live initialized encoder and an
        // output structure containing only unsigned integers and bytes.
        let info = unsafe { lib.get::<Info>(b"aacEncInfo\0") }.map_err(missing)?;
        let mut record: EncoderInfo = unsafe { std::mem::zeroed() };
        if unsafe { info(enc.0, &mut record) } != 0 || record.frame_length != 1024 || record.channels != channels as u32 {
            return Err(invalid());
        }
        record.core_delay
    } else {
        0
    };
    let mut raw = None;
    let mut mp4 = if container {
        let cfg = Mp4Config { major_brand: "M4A ".parse().map_err(error)?, minor_version: 0, compatible_brands: vec!["isom".parse().map_err(error)?, "mp42".parse().map_err(error)?], timescale: rate };
        // Backpatching mdat seeks to its end, flushing the earlier audio.
        // Keep enough room for the fixed headers and every per-packet
        // entry in the final movie atom, even for single-packet chunks.
        let capacity = 65536 + (frames.div_ceil(1024) as usize + 16) * 40;
        let buffered = BufWriter::with_capacity(capacity.min(16 * 1024 * 1024), &mut *file);
        let mut output = Mp4Writer::write_start(buffered, &cfg).map_err(error)?;
        let aac = AacConfig { bitrate, freq_index, chan_conf: if channels == 1 { ChannelConfig::Mono } else { ChannelConfig::Stereo }, ..Default::default() };
        output.add_track(&TrackConfig { timescale: rate, ..aac.into() }).map_err(error)?;
        Some(output)
    } else {
        raw = Some(file);
        None
    };
    let mut block = vec![0.; 1024 * channels];
    let mut pcm = vec![0i16; block.len()];
    let mut bytes = [0u8; 8192];
    let mut time = 0;
    let mut pending = 0;
    let mut drain = 0;
    loop {
        check(source.stop)?;
        if pending == 0 && drain == 0 {
            pending = source.block(&mut block, progress)?;
            for (s, v) in pcm.iter_mut().zip(&block[..pending]) {
                *s = (*v * 32768.).round() as i16;
            }
        }
        if pending == 0 {
            drain += 1;
            if drain > 16 {
                return Err(invalid());
            }
        }
        let mut input = pcm.as_mut_ptr().cast();
        let mut output = bytes.as_mut_ptr().cast();
        let (mut id_in, mut id_out) = (0, 3);
        let (mut input_size, mut output_size) = (size_of_val(&pcm[..]) as i32, bytes.len() as i32);
        let (mut stride_in, mut stride_out) = (2, 1);
        let from = Buffers { count: 1, data: &mut input, ids: &mut id_in, sizes: &mut input_size, strides: &mut stride_in };
        let to = Buffers { count: 1, data: &mut output, ids: &mut id_out, sizes: &mut output_size, strides: &mut stride_out };
        let args = InArgs { samples: if pending == 0 { -1 } else { pending as i32 }, ancillary: 0 };
        let mut result = OutArgs::default();
        // SAFETY: both single-buffer descriptors, their arrays and scalar
        // lengths remain valid throughout the synchronous call. The input
        // count is in samples, each output size in bytes.
        let code = unsafe { encode(enc.0, &from, &to, &args, &mut result) };
        if code == 0x80 && drain != 0 {
            break;
        }
        if code != 0 || result.consumed as usize > pending || (pending != 0 && result.consumed == 0) {
            return Err(invalid());
        }
        let data = bytes.get(..result.bytes as usize).ok_or_else(invalid)?;
        if !data.is_empty() {
            if let Some(writer) = mp4.as_mut() {
                writer.write_sample(1, &Mp4Sample { start_time: time, duration: 1024, rendering_offset: 0, is_sync: true, bytes: data.to_vec().into() }).map_err(error)?;
            } else {
                raw.as_mut().unwrap().write_all(data).map_err(error)?;
            }
            time += 1024;
        }
        let used = result.consumed as usize;
        pcm.copy_within(used..pending, 0);
        pending -= used;
    }
    if time == 0 {
        return Err(invalid());
    }
    // Raw AAC retains both encoder delay and the padded final packet.
    if !container && time > crate::audio::MIX_FRAMES as u64 {
        return Err(tr!("The file is too large.").into());
    }
    if let Some(mut writer) = mp4 {
        if u64::from(frames) + u64::from(delay) > time {
            return Err(invalid());
        }
        writer.write_end().map_err(error)?;
        let (file, buf) = writer.into_writer().into_parts();
        let mut movie = buf.map_err(|_| invalid())?;
        super::timing::finish(&mut movie, delay, frames, (time / 1024) as u32).ok_or_else(invalid)?;
        check(source.stop)?;
        file.write_all(&movie).map_err(error)?;
    }
    Ok(())
}
