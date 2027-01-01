//! Zip: read (stored, deflate, deflate64, bzip2, zstd, LZMA; ZipCrypto
//! and AES with a password) and written (deflate, AES-256 with a
//! password); Unix permissions, times and symbolic links kept.

use std::{
    ffi::OsStr,
    fs::File,
    io::{self, Read, Write},
    os::unix::{ffi::OsStrExt, fs::MetadataExt},
    sync::atomic::{AtomicBool, Ordering},
};

use zip::{AesMode, CompressionMethod, DateTime, ExtraField, ZipArchive, ZipWriter, read::ZipFile, result::ZipError, write::FullFileOptions};

use crate::{
    Control, Entry, EntryKind, Error, Result, safe_path,
    sink::{LINK_LIMIT, Sink, WalkKind, Walked},
    stopped_or,
};

/// Days from 1970 to a date (proleptic Gregorian).
pub(crate) fn days_from_civil(y: i64, m: u32, d: u32) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let mp = (m as i64 + 9) % 12;
    let doy = (153 * mp + 2) / 5 + d as i64 - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

fn unix_of(t: DateTime) -> i64 {
    days_from_civil(t.year() as i64, t.month() as u32, t.day() as u32) * 86_400 + t.hour() as i64 * 3600 + t.minute() as i64 * 60 + t.second() as i64
}

// NTFS times count 100 ns intervals from January 1, 1601 UTC.
const FILETIME_OFFSET: i64 = 11_644_473_600;
const TICKS_PER_SECOND: u64 = 10_000_000;
const DOS_EPOCH: i64 = 315_532_800;

fn modified(file: &ZipFile<'_, File>) -> Option<i64> {
    let mut unix = None;
    for field in file.extra_data_fields() {
        match field {
            ExtraField::Ntfs(t) if !matches!(t.mtime(), 0 | u64::MAX) => {
                // Divide before subtracting so a fraction before 1970
                // stays in the preceding second.
                return Some((t.mtime() / TICKS_PER_SECOND) as i64 - FILETIME_OFFSET);
            }
            // Readers disagree on the sign of a 32-bit Unix timestamp
            // with its high bit set. Keep the DOS date in that case.
            ExtraField::ExtendedTimestamp(t) => {
                unix = unix.or_else(|| t.mod_time().and_then(|s| i32::try_from(s).ok()).map(i64::from));
            }
            _ => {}
        }
    }
    unix.or_else(|| file.last_modified().map(unix_of))
}

/// DOS starts in 1980. Keep earlier times in the local and central headers.
fn early_time(options: &mut FullFileOptions<'_, '_>, metadata: &std::fs::Metadata) -> Result<()> {
    let seconds = metadata.mtime();
    if !(-FILETIME_OFFSET..DOS_EPOCH).contains(&seconds) {
        return Ok(());
    }
    let ticks = (seconds + FILETIME_OFFSET) as u64 * TICKS_PER_SECOND + metadata.mtime_nsec() as u64 / 100;
    if ticks != 0 {
        // NTFS attribute 1 holds three 64-bit times. Only the
        // modification time is supplied.
        let mut data = [0; 32];
        data[4] = 1;
        data[6] = 24;
        data[8..16].copy_from_slice(&ticks.to_le_bytes());
        options.add_extra_field(0x000a, data, false).map_err(zip_error)?;
    }
    if let Ok(unix) = u32::try_from(seconds) {
        let mut data = [0; 5];
        data[0] = 1;
        data[1..].copy_from_slice(&unix.to_le_bytes());
        options.add_extra_field(0x5455, data, false).map_err(zip_error)?;
    }
    Ok(())
}

fn datetime_of(t: i64) -> DateTime {
    let days = t.div_euclid(86_400);
    let secs = t.rem_euclid(86_400);
    // (days back to a date: as in the civil algorithm.)
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u8;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u8;
    let y = (yoe + era * 400 + if m <= 2 { 1 } else { 0 }) as u16;
    DateTime::from_date_and_time(y, m, d, (secs / 3600) as u8, (secs % 3600 / 60) as u8, (secs % 60) as u8).unwrap_or_default()
}

fn zip_error(e: ZipError) -> Error {
    match e {
        ZipError::InvalidPassword => Error::Password(true),
        ZipError::UnsupportedArchive(s) if s.to_lowercase().contains("password") => Error::Password(false),
        ZipError::UnsupportedArchive(s) => Error::Unsupported(format!("This zip uses something Olo can't read: {s}")),
        ZipError::Io(e) => Error::Io(e),
        other => Error::Bad(other.to_string()),
    }
}

pub fn list(file: File, cancel: &AtomicBool) -> Result<Vec<Entry>> {
    let mut z = ZipArchive::new(file).map_err(zip_error)?;
    let mut out = Vec::with_capacity(z.len());
    for i in 0..z.len() {
        if cancel.load(Ordering::Relaxed) {
            return Err(Error::Cancelled);
        }
        let f = z.by_index_raw(i).map_err(zip_error)?;
        let kind = if f.is_dir() {
            EntryKind::Dir
        } else if f.is_symlink() {
            EntryKind::Symlink(String::new())
        } else {
            EntryKind::File
        };
        let name = f.name().map(|n| n.into_owned()).unwrap_or_else(|_| String::from_utf8_lossy(f.name_raw()).into_owned());
        out.push(Entry { path: safe_path(&name), name, kind, size: f.size(), mode: f.unix_mode(), mtime: modified(&f), encrypted: f.encrypted() });
    }
    Ok(out)
}

pub fn extract(file: File, sink: &mut Sink, password: Option<&str>, ctl: &Control) -> Result<()> {
    let mut z = ZipArchive::new(file).map_err(zip_error)?;
    let mut total = 0u64;
    for i in 0..z.len() {
        ctl.check()?;
        total = total.saturating_add(z.by_index_raw(i).map_err(zip_error)?.size());
    }
    ctl.total(total);
    for i in 0..z.len() {
        ctl.check()?;
        let f = match password {
            Some(pw) => z.by_index_decrypt(i, pw.as_bytes()),
            None => z.by_index(i),
        };
        let mut f = f.map_err(zip_error)?;
        let name = f.name().map(|n| n.into_owned()).unwrap_or_else(|_| String::from_utf8_lossy(f.name_raw()).into_owned());
        let Some(rel) = safe_path(&name).and_then(|r| sink.map(r)) else { continue };
        ctl.item(&name)?;
        let mode = f.unix_mode();
        let mtime = modified(&f);
        if f.is_dir() {
            sink.dir(&rel, mode, mtime)?;
        } else if f.is_symlink() {
            // Its bytes as they are, and no more of them than a link can
            // hold: a longer target is left out.
            let mut target = Vec::new();
            (&mut f).take(LINK_LIMIT as u64 + 1).read_to_end(&mut target)?;
            if target.len() <= LINK_LIMIT {
                sink.symlink(&rel, OsStr::from_bytes(&target));
            }
        } else {
            let (size, encrypted) = (f.size(), f.encrypted());
            let mut r = ctl.counted(&mut f);
            sink.sized(&rel, &mut r, size, mode, mtime).map_err(|e| match encrypted.then(|| zip_io(&e)).flatten() {
                Some(err) => err,
                None => stopped_or(e, ctl),
            })?;
        }
    }
    Ok(())
}

/// A wrong password shows only as the data failing its check.
fn zip_io(e: &io::Error) -> Option<Error> {
    let s = e.to_string().to_lowercase();
    (s.contains("password") || s.contains("invalid checksum") || s.contains("hmac")).then_some(Error::Password(true))
}

pub fn compress(walked: &[Walked], file: File, password: Option<&str>, ctl: &Control) -> Result<()> {
    let mut z = ZipWriter::new(io::BufWriter::new(file));
    let options = FullFileOptions::default().compression_method(CompressionMethod::Deflated);
    for w in walked {
        ctl.item(&w.name)?;
        let mut o = options.clone().unix_permissions(w.metadata.mode()).last_modified_time(datetime_of(w.metadata.mtime())).large_file(w.size >= u32::MAX as u64);
        early_time(&mut o, &w.metadata)?;
        if let Some(pw) = password {
            o = o.with_aes_encryption(AesMode::Aes256, pw);
        }
        match &w.kind {
            WalkKind::Dir => z.add_directory(format!("{}/", w.name), o).map_err(zip_error)?,
            WalkKind::Symlink(target) => z.add_symlink(&w.name, target, o).map_err(zip_error)?,
            WalkKind::File => {
                z.start_file(&w.name, o).map_err(zip_error)?;
                w.with_source(ctl, |r| io::copy(r, &mut z).map(|_| ()).map_err(|e| stopped_or(e, ctl)))?;
            }
        }
    }
    let mut file = z.finish().map_err(zip_error)?;
    file.flush()?;
    file.get_ref().sync_all()?;
    Ok(())
}

#[cfg(test)]
mod tests;
