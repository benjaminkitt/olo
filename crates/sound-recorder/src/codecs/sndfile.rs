//! The native libsndfile encoder borrows our unpublished file descriptor.
//! A failed close means the stream headers may still be incomplete.

use super::{File, Progress, Result, Source, tr};
use libloading::Library;
use std::{
    ffi::{c_int, c_void},
    os::fd::AsRawFd,
};

#[repr(C)]
struct Info {
    frames: i64,
    rate: c_int,
    channels: c_int,
    format: c_int,
    sections: c_int,
    seekable: c_int,
}

type Handle = *mut c_void;
type Open = unsafe extern "C" fn(c_int, c_int, *mut Info, c_int) -> Handle;
type Write = unsafe extern "C" fn(Handle, *const f32, i64) -> i64;
type Close = unsafe extern "C" fn(Handle) -> c_int;
type Command = unsafe extern "C" fn(Handle, c_int, *mut c_void, c_int) -> c_int;

pub(super) fn save(source: &mut Source<'_>, file: &mut File, extension: &str, progress: &mut Progress<'_>) -> Result<()> {
    let spec = source.wav.spec();
    let format = match extension {
        "flac" => 0x170000 | if spec.bits_per_sample <= 16 { 0x0002 } else { 0x0003 },
        "mp3" => 0x230000 | 0x0082,
        _ => 0x200000 | 0x0060,
    };
    let mut info = Info { frames: 0, rate: spec.sample_rate as i32, channels: spec.channels as i32, format, sections: 0, seekable: 0 };
    let missing = |_| tr!("This encoder needs libsndfile 1.2 or later. You can export a WAV file instead.").to_owned();
    // SAFETY: use the libsndfile.so.1 ABI. The library outlives all four
    // functions and the handle. Zero for close_desc leaves the File open.
    let library = unsafe { Library::new("libsndfile.so.1") }.map_err(missing)?;
    let (open, write, close, command) = unsafe {
        (
            library.get::<Open>(b"sf_open_fd\0").map_err(missing)?,
            library.get::<Write>(b"sf_writef_float\0").map_err(missing)?,
            library.get::<Close>(b"sf_close\0").map_err(missing)?,
            library.get::<Command>(b"sf_command\0").map_err(missing)?,
        )
    };
    let handle = unsafe { open(file.as_raw_fd(), 0x20, &mut info, 0) };
    if handle.is_null() {
        return Err(tr!("The encoder couldn’t open this format at the recording’s sample rate.").into());
    }
    let channels = spec.channels as usize;
    let encoded = (|| {
        if extension != "flac" {
            let mut quality = 0.75f64;
            // SAFETY: SFC_SET_VBR_ENCODING_QUALITY reads a single double.
            unsafe { command(handle, 0x1300, (&raw mut quality).cast(), size_of::<f64>() as c_int) };
        }
        let mut data = vec![0.; 8192 * channels];
        loop {
            let count = source.block(&mut data, progress)?;
            if count == 0 {
                break;
            }
            let frames = (count / channels) as i64;
            // SAFETY: count includes both channels, frames is per channel.
            if unsafe { write(handle, data.as_ptr(), frames) } != frames {
                return Err(tr!("The encoder couldn’t write all the audio samples.").to_owned());
            }
        }
        Ok(())
    })();
    // SAFETY: the handle has a single owner and remains open until here.
    let result = unsafe { close(handle) };
    encoded?;
    if result != 0 {
        return Err(tr!("The encoder couldn’t finish the audio file.").into());
    }
    Ok(())
}
