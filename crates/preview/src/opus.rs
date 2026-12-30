//! Symphonia's Ogg reader identifies Opus streams. This decoder uses
//! rusty-opus for each stream and routes the channels by OpusHead.

use std::sync::OnceLock;

use rusty_opus::OpusDecoder;
use symphonia::core::{
    audio::{AsAudioBufferRef, AudioBuffer, AudioBufferRef, Channels, Signal, SignalSpec},
    codecs::{CODEC_TYPE_OPUS, CodecDescriptor, CodecParameters, CodecRegistry, Decoder, DecoderOptions, FinalizeResult},
    errors::{Error, Result},
    formats::Packet,
    support_codec,
};

/// Symphonia's codecs and Opus.
pub fn codecs() -> &'static CodecRegistry {
    static REGISTRY: OnceLock<CodecRegistry> = OnceLock::new();
    REGISTRY.get_or_init(|| {
        let mut r = CodecRegistry::new();
        symphonia::default::register_enabled_codecs(&mut r);
        r.register_all::<Opus>();
        r
    })
}

/// The longest Opus packet: 120 ms at 48 kHz.
const MAX_FRAME: usize = 5760;

/// Each stream is mono or stereo. The coupled streams come first.
struct Stream {
    decoder: OpusDecoder,
    width: usize,
    pcm: Vec<f32>,
}

pub struct Opus {
    params: CodecParameters,
    streams: Vec<Stream>,
    /// Each output channel names a stream and one of its channels.
    /// The header can repeat a channel or mute it (slot 255).
    outputs: Vec<Option<(usize, usize)>>,
    unpacked: Vec<u8>,
    buf: AudioBuffer<f32>,
}

/// Stream count, coupled stream count and channel mapping (RFC 7845 §5.1).
fn from_head(extra: &[u8]) -> Result<(usize, usize, &[u8])> {
    if extra.len() < 19 || &extra[..8] != b"OpusHead" {
        return Err(Error::DecodeError("opus: no identification header"));
    }
    let channels = extra[9] as usize;
    if channels == 0 || channels > Channels::all().count() || (extra[18] == 0 && channels > 2) {
        return Err(Error::DecodeError("opus: unsupported channel count"));
    }
    if extra[18] == 0 {
        return Ok((1, channels - 1, &[0, 1][..channels]));
    }
    let table = extra.get(19..21 + channels).ok_or(Error::DecodeError("opus: short channel mapping"))?;
    let (streams, coupled, mapping) = (table[0] as usize, table[1] as usize, &table[2..]);
    let slots = streams + coupled;
    if streams == 0 || coupled > streams || slots > 255 || mapping.iter().any(|&ch| ch != 255 && ch as usize >= slots) {
        return Err(Error::DecodeError("opus: bad stream parameters"));
    }
    Ok((streams, coupled, mapping))
}

/// All but the last stream in a packet carry an extra length for the
/// final frame (RFC 6716, Appendix B). Restore the ordinary packet in
/// the reusable buffer and return the bytes for the remaining streams.
fn unpack<'a>(mut data: &'a [u8], out: &mut Vec<u8>) -> Option<&'a [u8]> {
    fn length(data: &mut &[u8]) -> Option<usize> {
        let first = *data.split_off_first()? as usize;
        Some(if first < 252 { first } else { first + 4 * *data.split_off_first()? as usize })
    }

    let toc = *data.split_off_first()?;
    out.clear();
    out.push(toc);
    let mut padding = 0usize;
    let (count, variable) = match toc & 3 {
        0 => (1, false),
        1 => (2, false),
        2 => (2, true),
        _ => {
            let control = *data.split_off_first()?;
            let count = (control & 63) as usize;
            if !(1..=48).contains(&count) {
                return None;
            }
            // Skip padding without copying it into the decoder's packet.
            out.push(control & !0x40);
            if control & 0x40 != 0 {
                loop {
                    let byte = *data.split_off_first()?;
                    padding = padding.checked_add(byte.min(254) as usize)?;
                    if byte != 255 {
                        break;
                    }
                }
            }
            (count, control & 0x80 != 0)
        }
    };
    let size = if variable {
        let sizes = data;
        let mut total = 0;
        for _ in 1..count {
            total += length(&mut data)?;
        }
        out.extend_from_slice(&sizes[..sizes.len() - data.len()]);
        total + length(&mut data)?
    } else {
        count * length(&mut data)?
    };
    let (frames, rest) = data.split_at_checked(size)?;
    out.extend_from_slice(frames);
    rest.get(padding..)
}

impl Decoder for Opus {
    fn try_new(params: &CodecParameters, _options: &DecoderOptions) -> Result<Self> {
        let extra = params.extra_data.as_deref().ok_or(Error::DecodeError("opus: no identification header"))?;
        let (count, coupled, mapping) = from_head(extra)?;
        let channels = mapping.len();
        // Family 1 names speakers in Vorbis order. Symphonia puts
        // the front pair first, which is also what the player takes.
        let vorbis = extra[18] == 1;
        let layout = if vorbis {
            symphonia_utils_xiph::vorbis::vorbis_channels_to_channels(channels as u8).ok_or(Error::DecodeError("opus: unsupported channel count"))?
        } else {
            params.channels.filter(|c| c.count() == channels).unwrap_or_else(|| Channels::from_bits_truncate((1u32 << channels) - 1))
        };
        let mut outputs = vec![None; channels];
        for (ch, &slot) in mapping.iter().enumerate() {
            let plane = if vorbis { symphonia_codec_vorbis::map_vorbis_channel(channels as u8, ch) } else { ch };
            outputs[plane] = match slot as usize {
                255 => None,
                s if s < 2 * coupled => Some((s / 2, s % 2)),
                s => Some((s - coupled, 0)),
            };
        }
        let mut streams = Vec::with_capacity(count);
        for i in 0..count {
            let width = if i < coupled { 2 } else { 1 };
            let decoder = OpusDecoder::new(48_000, width).map_err(|_| Error::DecodeError("opus: bad stream parameters"))?;
            streams.push(Stream { decoder, width, pcm: vec![0.0; MAX_FRAME * width] });
        }
        // At most 48 frames of 1275 bytes, plus two header bytes and
        // up to two bytes for each of the first 47 lengths.
        let unpacked = Vec::with_capacity(if count > 1 { 48 * 1275 + 2 + 47 * 2 } else { 0 });
        let mut params = params.clone();
        params.channels = Some(layout);
        Ok(Opus { params, streams, outputs, unpacked, buf: AudioBuffer::new(MAX_FRAME as u64, SignalSpec::new(48_000, layout)) })
    }

    fn supported_codecs() -> &'static [CodecDescriptor] {
        &[support_codec!(CODEC_TYPE_OPUS, "opus", "Opus")]
    }

    fn reset(&mut self) {
        self.buf.clear();
        for stream in &mut self.streams {
            stream.decoder = OpusDecoder::new(48_000, stream.width).expect("validated mono or stereo stream");
        }
    }

    fn codec_params(&self) -> &CodecParameters {
        &self.params
    }

    fn decode(&mut self, packet: &Packet) -> Result<AudioBufferRef<'_>> {
        self.buf.clear();
        let mut data = &packet.data[..];
        let count = self.streams.len();
        let mut frames = 0;
        for (i, stream) in self.streams.iter_mut().enumerate() {
            let bytes = if i + 1 == count {
                data
            } else {
                data = unpack(data, &mut self.unpacked).ok_or(Error::DecodeError("opus: bad stream framing"))?;
                &self.unpacked[..]
            };
            // An empty slice asks the codec to conceal a lost network
            // packet. A file with a missing stream has no audio to play.
            if bytes.is_empty() {
                return Err(Error::DecodeError("opus: empty packet"));
            }
            let n = stream.decoder.decode(bytes, MAX_FRAME, &mut stream.pcm).map_err(|_| Error::DecodeError("opus: bad packet"))?;
            if n == 0 || (i > 0 && n != frames) {
                return Err(Error::DecodeError("opus: inconsistent stream duration"));
            }
            frames = n;
        }
        self.buf.render_reserved(Some(frames));
        for (ch, source) in self.outputs.iter().enumerate() {
            let plane = self.buf.chan_mut(ch);
            let Some((stream, lane)) = *source else {
                plane.fill(0.0);
                continue;
            };
            let stream = &self.streams[stream];
            for (sample, &value) in plane.iter_mut().zip(stream.pcm[lane..].iter().step_by(stream.width)) {
                *sample = value;
            }
        }
        // Encoder delay at the start, padding at the end (gapless).
        self.buf.trim(packet.trim_start() as usize, packet.trim_end() as usize);
        Ok(self.buf.as_audio_buffer_ref())
    }

    fn finalize(&mut self) -> FinalizeResult {
        FinalizeResult::default()
    }

    fn last_decoded(&self) -> AudioBufferRef<'_> {
        self.buf.as_audio_buffer_ref()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_opus_packets_in_a_file_do_not_invent_audio() {
        let mut params = CodecParameters::new();
        params.for_codec(CODEC_TYPE_OPUS).with_extra_data(Box::from(&b"OpusHead\x01\x02\0\0\x80\xbb\0\0\0\0\0"[..]));
        let mut decoder = codecs().make(&params, &DecoderOptions::default()).unwrap();
        // A valid silent frame, an empty packet, then another real frame.
        let silence = |at| Packet::new_from_slice(0, at, 960, &[0xf8, 0xff, 0xfe]);
        assert_eq!(decoder.decode(&silence(0)).unwrap().frames(), 960);
        assert!(matches!(decoder.decode(&Packet::new_from_slice(0, 960, 0, &[])), Err(Error::DecodeError(_))));
        assert_eq!(decoder.last_decoded().frames(), 0);
        assert_eq!(decoder.decode(&silence(960)).unwrap().frames(), 960);
    }

    #[test]
    fn a_mono_track_description_cannot_truncate_a_stereo_opus_packet() {
        let mut params = CodecParameters::new();
        params.for_codec(CODEC_TYPE_OPUS).with_channels(Channels::FRONT_LEFT).with_extra_data(Box::from(&b"OpusHead\x01\x02\0\0\x80\xbb\0\0\0\0\0"[..]));
        let mut decoder = codecs().make(&params, &DecoderOptions::default()).unwrap();
        let audio = decoder.decode(&Packet::new_from_slice(0, 0, 960, &[0xf8, 0xff, 0xfe])).unwrap();
        assert_eq!(audio.spec().channels, Channels::FRONT_LEFT | Channels::FRONT_RIGHT);
        assert_eq!(audio.frames(), 960);
    }

    use olo_video::opus::Live;

    fn stereo_packet() -> Vec<u8> {
        let mut tone = [0.0f32; Live::FRAME * 2];
        for (i, pair) in tone.chunks_exact_mut(2).enumerate() {
            pair[0] = 0.4 * (i as f32 * std::f32::consts::TAU / 48.0).sin();
            pair[1] = 0.2 * (i as f32 * std::f32::consts::TAU / 32.0).sin();
        }
        Live::new(128_000).unwrap().frame(&tone).unwrap()
    }

    #[test]
    fn the_front_pair_of_a_surround_opus_file_plays_in_stereo() {
        // Family 1 puts the center between the front speakers. Only
        // the front pair has sound. The other four speakers are quiet.
        let mut params = CodecParameters::new();
        params.for_codec(CODEC_TYPE_OPUS).with_extra_data(Box::from(&b"OpusHead\x01\x06\0\0\x80\xbb\0\0\0\0\x01\x04\x02\0\x04\x01\x02\x03\x05"[..]));
        let mut decoder = codecs().make(&params, &DecoderOptions::default()).unwrap();
        let mut front = rusty_opus::repacketizer::Repacketizer::new();
        front.cat(&stereo_packet()).unwrap();
        let mut bytes = front.out_self_delimited().unwrap();
        bytes.extend_from_slice(&[0xf4, 2, 0xff, 0xfe, 0xf0, 2, 0xff, 0xfe, 0xf0, 0xff, 0xfe]);
        let packet = Packet::new_from_slice(0, 0, Live::FRAME as u64, &bytes);
        let AudioBufferRef::F32(audio) = decoder.decode(&packet).unwrap() else { panic!("f32") };
        assert_eq!(audio.spec().channels, symphonia::core::audio::Layout::FivePointOne.into_channels());
        for ch in 0..6 {
            let active = audio.chan(ch).iter().any(|s| s.abs() > 0.02);
            assert_eq!(active, ch < 2, "output channel {ch}");
        }
    }

    #[test]
    fn a_mapped_opus_packet_keeps_duplicated_and_muted_channels_after_a_seek() {
        // Two stereo streams. The first is silent and has one byte of
        // padding. The second plays through channels 1 and 2, with a
        // second copy of its left channel on 3 and silence on 4.
        let mut params = CodecParameters::new();
        params.for_codec(CODEC_TYPE_OPUS).with_extra_data(Box::from(&b"OpusHead\x01\x05\0\0\x80\xbb\0\0\0\0\xff\x02\x02\0\x02\x03\x02\xff"[..]));
        let mut decoder = codecs().make(&params, &DecoderOptions::default()).unwrap();
        let mut bytes = vec![0xf7, 0x41, 1, 2, 0xff, 0xfe, 0];
        bytes.extend(stereo_packet());
        let packet = Packet::new_from_slice(0, 0, Live::FRAME as u64, &bytes);
        let first = {
            let AudioBufferRef::F32(audio) = decoder.decode(&packet).unwrap() else { panic!("f32") };
            assert_eq!(audio.frames(), Live::FRAME);
            assert!(audio.chan(0).iter().all(|s| s.abs() < 1e-5));
            assert!(audio.chan(1).iter().any(|s| s.abs() > 0.02));
            assert_eq!(audio.chan(3), audio.chan(1));
            assert!(audio.chan(4).iter().all(|s| *s == 0.0));
            audio.chan(1).to_vec()
        };
        decoder.reset();
        let AudioBufferRef::F32(audio) = decoder.decode(&packet).unwrap() else { panic!("f32") };
        assert_eq!(audio.chan(1), first.as_slice());
        assert!(decoder.decode(&Packet::new_from_slice(0, 0, Live::FRAME as u64, &bytes[..7])).is_err());
        assert_eq!(decoder.last_decoded().frames(), 0);
    }

    #[test]
    fn a_file_cannot_select_a_channel_that_no_stream_provides() {
        // One stereo stream has only two channels, numbered 0 and 1.
        let mut params = CodecParameters::new();
        params.for_codec(CODEC_TYPE_OPUS).with_extra_data(Box::from(&b"OpusHead\x01\x02\0\0\x80\xbb\0\0\0\0\xff\x01\x01\0\x02"[..]));
        assert!(matches!(codecs().make(&params, &DecoderOptions::default()), Err(Error::DecodeError(_))));
    }

    /// `OLO_SAMPLES=dir cargo test -p olo-preview opus_file -- --ignored`
    /// with an .opus file named sample.opus in `dir`.
    #[test]
    #[ignore]
    fn opus_file() {
        use symphonia::core::{formats::FormatOptions, io::MediaSourceStream, meta::MetadataOptions, probe::Hint};
        let dir = std::path::PathBuf::from(std::env::var("OLO_SAMPLES").expect("OLO_SAMPLES"));
        let file = std::fs::File::open(dir.join("sample.opus")).unwrap();
        let mss = MediaSourceStream::new(Box::new(file), Default::default());
        let mut hint = Hint::new();
        hint.with_extension("opus");
        let mut format = symphonia::default::get_probe().format(&hint, mss, &FormatOptions { enable_gapless: true, ..Default::default() }, &MetadataOptions::default()).unwrap().format;
        // The first track it can decode, as audio.rs takes it (an Ogg file
        // may carry a picture first: Commons' .opus files with VP8).
        let (track, mut dec) = format.tracks().iter().find_map(|t| codecs().make(&t.codec_params, &DecoderOptions::default()).ok().map(|d| (t.id, d))).expect("an Opus track");
        let (mut frames, mut energy) = (0usize, 0f64);
        while let Ok(p) = format.next_packet() {
            if p.track_id() != track {
                continue;
            }
            let AudioBufferRef::F32(b) = dec.decode(&p).unwrap() else { panic!("f32") };
            frames += b.frames();
            energy += b.chan(0).iter().map(|s| (*s as f64).powi(2)).sum::<f64>();
            if frames > 48_000 * 10 {
                break;
            }
        }
        assert!(frames > 48_000 * 5, "{frames} frames");
        assert!(energy / frames as f64 > 1e-5, "audible");
    }
}
