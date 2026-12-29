//! A POSIX timestamp can predate the epoch and include fractional seconds.
use super::{INVALID, message, pax_field};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::PathBuf;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

pub(super) fn write(header: &mut tar::Header, time: SystemTime, fields: &mut String) {
    let (sign, span) = match time.duration_since(UNIX_EPOCH) {
        Ok(delta) => ("", delta),
        Err(before) => ("-", before.duration()),
    };
    let secs = span.as_secs();
    let ns = span.subsec_nanos();
    let fits = sign.is_empty() && secs <= 0o77_777_777_777;
    header.set_mtime(if fits { secs } else { 0 });
    if !fits || ns != 0 {
        fields.push_str(&pax_field("mtime", &format!("{sign}{secs}.{ns:09}")));
    }
}

pub(super) fn parse(value: &str) -> Option<SystemTime> {
    let unsigned = value.strip_prefix('-').unwrap_or(value);
    let (whole, fraction) = unsigned.split_once('.').unwrap_or((unsigned, "0"));
    if whole.is_empty() || fraction.is_empty() || !whole.bytes().chain(fraction.bytes()).all(|b| b.is_ascii_digit()) {
        return None;
    }
    let digits = &fraction[..fraction.len().min(9)];
    let nanos = digits.parse::<u32>().ok()? * 10u32.pow(9 - digits.len() as u32);
    let span = Duration::new(whole.parse().ok()?, nanos);
    if unsigned == value { UNIX_EPOCH.checked_add(span) } else { UNIX_EPOCH.checked_sub(span) }
}

pub(super) fn read(raw: &[u8; 512], extended: Option<SystemTime>) -> Result<Option<SystemTime>, String> {
    let header = tar::Header::from_byte_slice(raw);
    if raw[136..148].iter().all(|&b| matches!(b, 0 | b' ')) {
        return Ok(extended);
    }
    let seconds = header.mtime().map_err(|_| INVALID)?;
    let time = UNIX_EPOCH.checked_add(Duration::from_secs(seconds)).ok_or(INVALID)?;
    Ok(Some(extended.unwrap_or(time)))
}

pub(super) struct Folder {
    path: PathBuf,
    modified: SystemTime,
    device: u64,
    inode: u64,
}

impl Folder {
    pub(super) async fn created(path: PathBuf, modified: SystemTime) -> Result<Self, String> {
        let entry = tokio::fs::symlink_metadata(&path).await.map_err(message)?;
        if !entry.is_dir() {
            return Err(INVALID.into());
        }
        Ok(Self { path, modified, device: entry.dev(), inode: entry.ino() })
    }
}

// Adding children changes a directory's time. Reopen each original
// directory after its children, without holding a descriptor per entry.
pub(super) fn finish(folders: Vec<Folder>) -> Result<(), String> {
    for folder in folders.into_iter().rev() {
        let dir = std::fs::File::options().read(true).custom_flags(libc::O_NOFOLLOW | libc::O_DIRECTORY).open(folder.path).map_err(message)?;
        let entry = dir.metadata().map_err(message)?;
        if entry.dev() != folder.device || entry.ino() != folder.inode {
            return Err(INVALID.into());
        }
        dir.set_modified(folder.modified).map_err(message)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extended_times_keep_subseconds_and_dates_before_the_epoch() {
        for text in ["-0.125", "0", "1710000000.012", "1710000000.000000123", "8589934592"] {
            let time = parse(text).unwrap();
            let mut header = tar::Header::new_ustar();
            let mut fields = String::new();
            write(&mut header, time, &mut fields);
            let (_, extended) = super::super::extended_path(fields.as_bytes()).unwrap();
            assert_eq!(read(header.as_bytes(), extended).unwrap(), Some(time));
        }
        for text in ["", "-1.", "+1.0", "1x", "1.-1", ".1", "0.1.2", "18446744073709551616"] {
            assert!(parse(text).is_none(), "{text}");
        }
    }
}
