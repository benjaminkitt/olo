//! Writes try the complete plain JSON attribute set first on a fresh draft.
//! If a size or space limit stops that attempt, the attributes written so
//! far are removed and every attribute is compressed. Wrap Lines and the
//! header and footer are written apart, plain, and only where the file
//! system keeps them (`doc::small`). Older StyledEdit builds read and save
//! these files as plain text and can lose their styles.
//!
//! Each compressed value starts with "OSZ", version byte 1, the uncompressed
//! JSON and compressed payload sizes (little-endian u32), and the SHA-256 of
//! the JSON, followed by a Zstandard frame split across the base attribute
//! and `.1`, `.2`, and so on. An old JSON value of the wrong type is
//! ignored by itself. Invalid JSON or a numbered part without a compressed
//! head marks the styles unreadable.

use sha2::{Digest, Sha256};
use std::{
    fs::File,
    io::{self, ErrorKind},
    os::fd::AsRawFd,
};

const MAGIC: &[u8; 4] = b"OSZ\x01";
const HEADER: usize = 4 + 4 + 4 + 32;
const PART: usize = 8192;
const MAX_PARTS: usize = 256;
const MAX_JSON: usize = 16 * 1024 * 1024;

#[derive(Debug)]
struct StyleError(io::Error);

impl std::fmt::Display for StyleError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.0.fmt(f)
    }
}

impl std::error::Error for StyleError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(&self.0)
    }
}

pub fn style_error(error: &io::Error) -> bool {
    error.get_ref().is_some_and(|e| e.is::<StyleError>())
}

pub(super) fn set(file: &File, values: &[(&str, Vec<u8>)]) -> io::Result<()> {
    store(file, values).map_err(refused)
}

fn refused(e: io::Error) -> io::Error {
    io::Error::new(e.kind(), StyleError(e))
}

#[cfg(test)]
pub mod testing {
    use super::*;

    pub fn style_error() -> io::Error {
        refused(io::Error::from_raw_os_error(libc::ENOSPC))
    }

    /// Folders whose files take no attribute from StyledEdit, as on a
    /// file system without user.* attributes (FAT32, exFAT, NFSv3).
    static REFUSING: std::sync::Mutex<Vec<std::path::PathBuf>> = std::sync::Mutex::new(Vec::new());

    pub fn refuse_attributes_in(folder: &std::path::Path) {
        REFUSING.lock().unwrap_or_else(|e| e.into_inner()).push(folder.canonicalize().unwrap());
    }

    pub(super) fn refuses(file: &File) -> bool {
        let Ok(at) = std::fs::read_link(format!("/proc/self/fd/{}", file.as_raw_fd())) else { return false };
        REFUSING.lock().unwrap_or_else(|e| e.into_inner()).iter().any(|folder| at.starts_with(folder))
    }

    pub fn damage_styles(path: &std::path::Path) {
        let file = File::open(path).unwrap();
        let name = super::super::ATTR_STYLES;
        let mut value = raw(&file, name).unwrap().unwrap();
        value[0] ^= 1;
        set_raw(&file, name, &value).unwrap();
    }
}

fn store(file: &File, values: &[(&str, Vec<u8>)]) -> io::Result<()> {
    if values.iter().all(|(_, value)| value.len() <= 65536) {
        for (i, (name, value)) in values.iter().enumerate() {
            match set_raw(file, name, value) {
                Ok(()) => continue,
                Err(e) if matches!(e.raw_os_error(), Some(libc::ENOSPC | libc::E2BIG | libc::ERANGE | libc::EDQUOT | libc::EFBIG)) => {
                    for (name, _) in &values[..i] {
                        let key = std::ffi::CString::new(*name)?;
                        // SAFETY: the descriptor and name are valid for the call.
                        if unsafe { libc::fremovexattr(file.as_raw_fd(), key.as_ptr()) } != 0 {
                            return Err(io::Error::last_os_error());
                        }
                    }
                    return compress(file, values);
                }
                Err(e) => return Err(e),
            }
        }
        return Ok(());
    }
    compress(file, values)
}

fn compress(file: &File, values: &[(&str, Vec<u8>)]) -> io::Result<()> {
    for (name, value) in values {
        write(file, name, value)?;
    }
    Ok(())
}

fn write(file: &File, name: &str, value: &[u8]) -> io::Result<()> {
    if value.len() > MAX_JSON {
        return Err(ErrorKind::FileTooLarge.into());
    }
    let compressed = zstd::bulk::compress(value, 3)?;
    if HEADER + compressed.len() > MAX_PARTS * PART {
        return Err(ErrorKind::FileTooLarge.into());
    }
    let mut bytes = Vec::with_capacity(HEADER + compressed.len());
    bytes.extend_from_slice(MAGIC);
    bytes.extend_from_slice(&(value.len() as u32).to_le_bytes());
    bytes.extend_from_slice(&(compressed.len() as u32).to_le_bytes());
    bytes.extend_from_slice(&Sha256::digest(value));
    bytes.extend_from_slice(&compressed);
    for (i, part) in bytes.chunks(PART).enumerate().skip(1) {
        set_raw(file, &format!("{name}.{i}"), part)?;
    }
    set_raw(file, name, &bytes[..PART.min(bytes.len())])
}

pub(super) fn set_raw(file: &File, name: &str, value: &[u8]) -> io::Result<()> {
    #[cfg(test)]
    if testing::refuses(file) {
        return Err(io::Error::from_raw_os_error(libc::EOPNOTSUPP));
    }
    let key = std::ffi::CString::new(name)?;
    // SAFETY: the descriptor, name and buffer are valid for the call.
    if unsafe { libc::fsetxattr(file.as_raw_fd(), key.as_ptr(), value.as_ptr().cast(), value.len(), 0) } != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

pub(super) fn raw(file: &File, name: &str) -> io::Result<Option<Vec<u8>>> {
    let key = std::ffi::CString::new(name)?;
    // SAFETY: the descriptor and name are valid. A null buffer asks for the size.
    let size = unsafe { libc::fgetxattr(file.as_raw_fd(), key.as_ptr(), std::ptr::null_mut(), 0) };
    if size < 0 {
        let e = io::Error::last_os_error();
        return match e.raw_os_error() {
            Some(libc::ENODATA | libc::EOPNOTSUPP) => Ok(None),
            _ => Err(e),
        };
    }
    if size == 0 {
        return Ok(None);
    }
    if size > 65536 {
        return Err(ErrorKind::InvalidData.into());
    }
    let mut bytes = vec![0; size as usize];
    // SAFETY: bytes has room for the requested size.
    let read = unsafe { libc::fgetxattr(file.as_raw_fd(), key.as_ptr(), bytes.as_mut_ptr().cast(), bytes.len()) };
    if read < 0 {
        return Err(io::Error::last_os_error());
    }
    if read != size {
        return Err(ErrorKind::InvalidData.into());
    }
    Ok(Some(bytes))
}

pub(super) fn names(file: &File) -> io::Result<Vec<u8>> {
    let mut names = vec![0; 512];
    loop {
        // SAFETY: the descriptor and buffer are valid. Linux lists at most 64 KiB of names.
        let len = unsafe { libc::flistxattr(file.as_raw_fd(), names.as_mut_ptr().cast(), names.len()) };
        if len >= 0 {
            names.truncate(len as usize);
            return Ok(names);
        }
        let e = io::Error::last_os_error();
        match e.raw_os_error() {
            Some(libc::EOPNOTSUPP) => return Ok(Vec::new()),
            Some(libc::ERANGE) if names.len() < 65536 => names.resize(65536, 0),
            _ => return Err(e),
        }
    }
}

pub(super) fn get<T: serde::de::DeserializeOwned>(file: &File, names: &[u8], name: &str) -> io::Result<Option<T>> {
    let current = raw(file, name)?;
    if current.as_ref().is_none_or(|bytes| !bytes.starts_with(MAGIC)) {
        let orphan = names.split(|&c| c == 0).filter_map(|key| key.strip_prefix(name.as_bytes())?.strip_prefix(b".")).any(|part| !part.is_empty() && part.iter().all(u8::is_ascii_digit));
        if orphan {
            return Err(ErrorKind::InvalidData.into());
        }
        let old = match current {
            Some(v) => Some(v),
            None => raw(file, &name.replacen("user.olo.", "user.tabula.", 1))?,
        };
        let value = old.map(|v| serde_json::from_slice::<serde_json::Value>(&v)).transpose()?;
        return Ok(value.and_then(|v| serde_json::from_value(v).ok()));
    }
    let mut bytes = current.ok_or(ErrorKind::InvalidData)?;
    if bytes.len() < HEADER {
        return Err(ErrorKind::InvalidData.into());
    }
    let size = u32::from_le_bytes(bytes[4..8].try_into().unwrap()) as usize;
    let packed = u32::from_le_bytes(bytes[8..12].try_into().unwrap()) as usize;
    if size > MAX_JSON || packed > PART * MAX_PARTS - HEADER || bytes.len() != PART.min(HEADER + packed) {
        return Err(ErrorKind::InvalidData.into());
    }
    for i in 1..(HEADER + packed).div_ceil(PART) {
        let part = raw(file, &format!("{name}.{i}"))?.ok_or(ErrorKind::InvalidData)?;
        if part.len() != PART.min(HEADER + packed - bytes.len()) {
            return Err(ErrorKind::InvalidData.into());
        }
        bytes.extend(part);
    }
    let json = zstd::bulk::decompress(&bytes[HEADER..], size)?;
    if json.len() != size || Sha256::digest(&json)[..] != bytes[12..HEADER] {
        return Err(ErrorKind::InvalidData.into());
    }
    Ok(Some(serde_json::from_slice(&json)?))
}
