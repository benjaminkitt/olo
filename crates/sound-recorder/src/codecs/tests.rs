use super::*;
use std::io::{Cursor, Seek};

// A brief, deterministic burst on the left and silence on the right.
// Swapped channels and an encoder that forgets its last block both show up.
#[test]
fn compressed_recordings_reopen_with_their_timing_and_stereo_image() {
    let dir = tempfile::tempdir().unwrap();
    let mut data = Cursor::new(Vec::new());
    let mut source = WavWriter::new(&mut data, WavSpec { channels: 2, sample_rate: 48000, bits_per_sample: 16, sample_format: SampleFormat::Int }).unwrap();
    let mut noise = 761237u32;
    for frame in 0..24110 {
        noise = noise.wrapping_mul(1664525).wrapping_add(1013904223);
        source.write_sample(if frame >= 22800 { (noise >> 17) as i16 - 16384 } else { 0i16 }).unwrap();
        source.write_sample(0i16).unwrap();
    }
    source.finalize().unwrap();
    let stop = AtomicBool::new(false);
    for ext in ["flac", "mp3", "ogg", "aac", "m4a"] {
        data.rewind().unwrap();
        let path = dir.path().join(format!("clip.{ext}"));
        let mut out = File::create(&path).unwrap();
        let mut progress = |_, _| Ok(());
        encode(&mut data, &mut out, ext, &stop, &mut progress).unwrap_or_else(|e| panic!("{ext} export: {e}"));
        drop(out);
        let mut file = tempfile::tempfile().unwrap();
        decode(&path, &mut file, &stop, &mut progress).unwrap_or_else(|e| panic!("{ext} import: {e}"));
        file.rewind().unwrap();
        let mut clip = WavReader::new(file).unwrap();
        assert_eq!((clip.spec().channels, clip.spec().sample_rate), (2, 48000), "{ext}");
        if ext == "aac" {
            // ADTS has no container edit list.
            assert!((24110..=28206).contains(&clip.duration()), "{ext}: {}", clip.duration());
        } else {
            assert_eq!(clip.duration(), 24110, "{ext}");
        }
        let mut power = [0f32; 2];
        for (index, v) in clip.samples::<f32>().enumerate().skip(43800) {
            power[index % 2] += v.unwrap().powi(2);
        }
        assert!(power[0] > 12. && power[1] < power[0] / 10., "{ext}: {power:?}");
    }
}

#[test]
fn m4a_keeps_the_exact_sample_count_and_places_transients_on_the_original_timeline() {
    let dir = tempfile::tempdir().unwrap();
    let stop = AtomicBool::new(false);
    for (sample_rate, frames) in [(44100, 1u32), (44100, 8192), (48000, 136800)] {
        let mut data = Cursor::new(Vec::new());
        let spec = WavSpec { channels: 1, sample_rate, bits_per_sample: 16, sample_format: SampleFormat::Int };
        let mut source = WavWriter::new(&mut data, spec).unwrap();
        for i in 0..frames {
            let pulse = i == 521 || i + 311 == frames;
            source.write_sample(if pulse { 24576i16 } else { 0 }).unwrap();
        }
        source.finalize().unwrap();
        data.rewind().unwrap();
        let path = dir.path().join("selection.m4a");
        encode(&mut data, &mut File::create(&path).unwrap(), "m4a", &stop, &mut |_, _| Ok(())).unwrap();

        // Check the external timeline independently of the recorder's reader.
        let file = File::open(&path).unwrap();
        let size = file.metadata().unwrap().len();
        let movie = mp4::Mp4Reader::read_header(file, size).unwrap();
        let track = &movie.moov.traks[0];
        assert_eq!((movie.timescale(), movie.moov.mvhd.duration), (sample_rate, u64::from(frames)));
        assert_eq!(track.tkhd.duration, u64::from(frames));
        let edit = &track.edts.as_ref().unwrap().elst.as_ref().unwrap().entries[0];
        assert!(edit.media_time > 0 && edit.media_time + u64::from(frames) <= track.mdia.mdhd.duration);
        assert_eq!(edit.segment_duration, u64::from(frames));

        if frames == 136800 {
            // Some recorders express the duration in movie milliseconds
            // and write 64-bit edit entries. Keep the audio unchanged.
            use mp4::WriteBox as _;
            let mut input = Cursor::new(std::fs::read(&path).unwrap());
            let mut output = loop {
                let start = input.position();
                let header = mp4::BoxHeader::read(&mut input).unwrap();
                assert!(header.size >= 8);
                if header.name == mp4::BoxType::MoovBox {
                    let mut bytes = input.into_inner();
                    bytes.truncate(start as usize);
                    break bytes;
                }
                input.set_position(start + header.size);
            };
            let mut moov = movie.moov;
            moov.mvhd.timescale = 1000;
            moov.mvhd.duration = 2850;
            let track = &mut moov.traks[0];
            track.tkhd.duration = 2850;
            let edit = track.edts.as_mut().unwrap().elst.as_mut().unwrap();
            edit.version = 1;
            edit.entries[0].segment_duration = 2850;
            moov.write_box(&mut output).unwrap();
            std::fs::write(&path, output).unwrap();
        }

        let mut wav = tempfile::tempfile().unwrap();
        decode(&path, &mut wav, &stop, &mut |_, _| Ok(())).unwrap();
        wav.rewind().unwrap();
        let decoded = WavReader::new(wav).unwrap();
        assert_eq!(decoded.duration(), frames);
        assert_eq!((decoded.spec().channels, decoded.spec().sample_rate), (1, sample_rate));
        if frames > 1024 {
            let samples = decoded.into_samples::<f32>().collect::<hound::Result<Vec<_>>>().unwrap();
            for index in [521, frames as usize - 311] {
                let strongest = (index - 128..index + 128).max_by(|&a, &b| samples[a].abs().total_cmp(&samples[b].abs())).unwrap();
                assert_eq!(strongest, index);
                assert!(samples[index].abs() > 0.1);
            }
        }
    }
}
