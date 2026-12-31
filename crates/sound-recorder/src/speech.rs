//! Recognition runs on the local CPU with a model chosen for this job.
//! Keep only the transcript in the project.

use olo_kit::{files::entry::Entry, tr};
use std::{
    ffi::c_void,
    ops::Range,
    os::unix::{fs::FileExt, io::AsRawFd},
    path::Path,
    sync::atomic::{AtomicBool, Ordering},
};
use whisper_rs::{FullParams, SamplingStrategy, WhisperContext, WhisperContextParameters};

use crate::{audio::Result, mix::Mix, timeline::Cue};

unsafe extern "C" fn cancelled(raw: *mut c_void) -> bool {
    // SAFETY: the recognition call borrows the flag until all its threads
    // have returned. No thread writes through this pointer.
    unsafe { &*raw.cast::<AtomicBool>() }.load(Ordering::Acquire)
}

pub fn transcribe(mix: &Mix, span: Range<usize>, model: &Path, stop: &AtomicBool, mut progress: impl FnMut(usize, usize) -> Result<()>) -> Result<Vec<Cue>> {
    if stop.load(Ordering::Acquire) {
        return Err(String::new());
    }
    if span.is_empty() || span.end > mix.scene.end() {
        return Err(tr!("The selection is silent.").into());
    }
    let bad = || tr!("Choose a local Whisper model in GGML format.").to_owned();
    let model = Entry::open_to_read(model).map_err(|e| e.to_string())?.ok_or_else(bad)?.read_file().map_err(|e| e.to_string())?;
    let mut magic = [0u8; 4];
    model.read_exact_at(&mut magic, 0).map_err(|_| bad())?;
    if u32::from_le_bytes(magic) != 0x67676d6c || !(1_048_576..=4_294_967_296u64).contains(&model.metadata().map_err(|e| e.to_string())?.len()) {
        return Err(bad());
    }
    let n = span.len();
    let rate = mix.scene.rate as usize;
    if rate < 8000 {
        return Err(tr!("Transcription needs audio at 8 kHz or higher.").into());
    }
    progress(0, n)?;
    let mut options = WhisperContextParameters::default();
    options.use_gpu(false);
    let ctx = WhisperContext::new_with_params(&format!("/proc/self/fd/{}", model.as_raw_fd()), options).map_err(|_| bad())?;
    let mut state = ctx.create_state().map_err(|e| e.to_string())?;
    let mut transcript = vec![];
    let threads = std::thread::available_parallelism().map_or(1, usize::from).clamp(1, 4);
    // Accumulate weighted averages at 16 kHz. A source frame that crosses
    // a sample boundary contributes to both target samples.
    let mut pcm = Vec::with_capacity(30 * 16_000);
    let mut weight = 0;
    let mut sum = 0f32;
    let mut from = span.start;
    mix.walk(span.clone(), |at, frames| {
        progress(at - span.start, n)?;
        if stop.load(Ordering::Acquire) {
            return Err(String::new());
        }
        for [l, r] in frames {
            let mut units = 16_000;
            let sample = ((*l + *r) * 0.5).clamp(-1., 1.);
            while units > 0 {
                let used = units.min(rate - weight);
                sum += used as f32 * sample;
                units -= used;
                weight += used;
                if weight == rate {
                    pcm.push(sum / rate as f32);
                    weight = 0;
                    sum = 0.;
                }
            }
        }
        let last = at + frames.len() == span.end;
        while pcm.len() >= 30 * 16_000 || last && !pcm.is_empty() {
            if stop.load(Ordering::Acquire) {
                return Err(String::new());
            }
            let len = pcm.len().min(30 * 16_000);
            if len < 16_000 {
                pcm.resize(16_000, 0.);
            }
            let mut params = FullParams::new(SamplingStrategy::Greedy { best_of: 1 });
            params.set_n_threads(threads as i32);
            params.set_language(if ctx.is_multilingual() { None } else { Some("en") });
            params.set_print_progress(false);
            params.set_print_special(false);
            params.set_print_timestamps(false);
            params.set_print_realtime(false);
            // SAFETY: state.full is synchronous. It does not retain the
            // borrowed flag or these parameters after the call.
            unsafe {
                params.set_abort_callback(Some(cancelled));
                params.set_abort_callback_user_data(std::ptr::from_ref(stop).cast_mut().cast());
            }
            let result = state.full(params, &pcm[..len.max(16_000)]);
            if stop.load(Ordering::Acquire) {
                return Err(String::new());
            }
            result.map_err(|e| e.to_string())?;
            for segment in state.as_iter() {
                let text = segment.to_str_lossy().map_err(|e| e.to_string())?;
                let text = text.trim();
                if text.is_empty() || text.starts_with("[BLANK_AUDIO]") {
                    continue;
                }
                if transcript.len() >= 32768 || text.len() > 8192 {
                    return Err(tr!("The transcript is too long for this project.").into());
                }
                let at = from + (segment.start_timestamp().max(0) as usize * rate / 100);
                transcript.push(Cue { at: at.min(span.end - 1), text: text.to_owned() });
            }
            from += len * rate / 16_000;
            pcm.drain(..len.max(16_000));
        }
        Ok(())
    })?;
    progress(n, n)?;
    if transcript.is_empty() {
        return Err(tr!("Whisper found no speech in this mix.").into());
    }
    // A partial transcription leaves earlier and later captions in place.
    if span != (0..mix.scene.end()) {
        transcript.extend(mix.scene.words.iter().filter(|p| !span.contains(&p.at)).cloned());
    }
    transcript.sort_by_key(|c| c.at);
    Ok(transcript)
}
