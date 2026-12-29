//! 7-Zip: read (its codecs; AES with a password) and written (LZMA2,
//! AES-256 and its names hidden with a password). 7-Zip keeps no
//! symbolic links: they're left out of an archive made here.

use std::{fs::File, io::Read, os::unix::fs::MetadataExt};

use sevenz_rust2::{Archive, ArchiveEntry, ArchiveReader, ArchiveWriter, EncoderMethod, NtTime, Password, encoder_options::AesEncoderOptions};

use crate::{
    Control, Entry, EntryKind, Error, Result, safe_path,
    sink::{Sink, WalkKind, Walked},
    stopped_or,
};

fn seven_error(e: sevenz_rust2::Error) -> Error {
    use sevenz_rust2::Error as E;
    match e {
        E::PasswordRequired => Error::Password(false),
        E::MaybeBadPassword(_) => Error::Password(true),
        E::Io(e, _) => Error::Io(e),
        other => {
            let s = other.to_string();
            if s.to_lowercase().contains("password") { Error::Password(true) } else { Error::Bad(s) }
        }
    }
}

fn password(p: Option<&str>) -> Password {
    p.map(Password::new).unwrap_or_else(Password::empty)
}

fn mtime(e: &ArchiveEntry) -> Option<i64> {
    e.has_last_modified_date.then(|| (u64::from(e.last_modified_date) / 10_000_000) as i64 - 11_644_473_600)
}

/// Unix permissions, when the archive kept them (in the attributes' high
/// half, as p7zip does).
fn mode(e: &ArchiveEntry) -> Option<u32> {
    (e.has_windows_attributes && e.windows_attributes & 0x8000 != 0).then_some(e.windows_attributes >> 16)
}

pub fn list(mut file: File, pw: Option<&str>) -> Result<Vec<Entry>> {
    let a = Archive::read(&mut file, &password(pw)).map_err(seven_error)?;
    Ok(a.files
        .iter()
        .filter(|e| !e.is_anti_item)
        .map(|e| Entry {
            name: e.name.clone(),
            path: safe_path(&e.name),
            kind: if e.is_directory { EntryKind::Dir } else { EntryKind::File },
            size: e.size,
            mode: mode(e),
            mtime: mtime(e),
            encrypted: false,
        })
        .collect())
}

pub fn extract(file: File, sink: &mut Sink, pw: Option<&str>, ctl: &Control) -> Result<()> {
    let mut r = ArchiveReader::new(file, password(pw)).map_err(seven_error)?;
    ctl.total(r.archive().files.iter().map(|e| e.size).fold(0, u64::saturating_add));
    let mut failed: Option<Error> = None;
    let walked = r.for_each_entries(|e, data| {
        if let Err(err) = ctl.check() {
            failed = Some(err);
            return Ok(false);
        }
        if e.is_anti_item {
            return Ok(true);
        }
        let Some(rel) = safe_path(&e.name).and_then(|r| sink.map(r)) else { return Ok(true) };
        if let Err(err) = ctl.item(&e.name) {
            failed = Some(err);
            return Ok(false);
        }
        let done = if e.is_directory {
            sink.dir(&rel, mode(e), mtime(e)).map_err(Error::Io)
        } else {
            let mut counted = ctl.counted(data);
            sink.sized(&rel, &mut counted, e.size, mode(e), mtime(e)).map_err(|err| stopped_or(err, ctl))
        };
        match done {
            Ok(()) => Ok(true),
            Err(err) => {
                failed = Some(err);
                Ok(false)
            }
        }
    });
    if let Some(e) = failed {
        return Err(e);
    }
    walked.map_err(seven_error)
}

pub fn compress(walked: &[Walked], file: File, pw: Option<&str>, ctl: &Control) -> Result<()> {
    let mut w = ArchiveWriter::new(file).map_err(seven_error)?;
    if let Some(p) = pw {
        w.set_content_methods(vec![AesEncoderOptions::new(Password::new(p)).into(), EncoderMethod::LZMA2.into()]);
        w.set_encrypt_header(true);
    }
    for item in walked {
        ctl.item(&item.name)?;
        let (mut e, file_type) = match &item.kind {
            WalkKind::Dir => (ArchiveEntry::new_directory(&item.name), libc::S_IFDIR),
            WalkKind::File => (ArchiveEntry::new_file(&item.name), libc::S_IFREG),
            WalkKind::Symlink(_) => continue,
        };
        // (Unix permissions in the attributes' high half, as p7zip keeps them.)
        e.has_windows_attributes = true;
        let metadata = &item.metadata;
        e.windows_attributes = 0x8000 | (((metadata.mode() & 0o7777) | file_type) << 16);
        let timestamp = |time: std::io::Result<std::time::SystemTime>| time.ok().and_then(|time| NtTime::try_from(time).ok()).filter(|time| u64::from(*time) > 0);
        if let Some(time) = timestamp(metadata.modified()) {
            e.has_last_modified_date = true;
            e.last_modified_date = time;
        }
        if let Some(time) = timestamp(metadata.created()) {
            e.has_creation_date = true;
            e.creation_date = time;
        }
        if let Some(time) = timestamp(metadata.accessed()) {
            e.has_access_date = true;
            e.access_date = time;
        }
        let push = |source: Option<&mut dyn Read>| {
            w.push_archive_entry(e, source).map(|_| ()).map_err(|err| match err {
                sevenz_rust2::Error::Io(io, _) => stopped_or(io, ctl),
                other => seven_error(other),
            })
        };
        if matches!(&item.kind, WalkKind::File) {
            item.with_source(ctl, |source| push(Some(source)))?;
        } else {
            push(None)?;
        }
    }
    w.finish()?.sync_all()?;
    Ok(())
}
