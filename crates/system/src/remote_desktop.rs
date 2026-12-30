//! The Remote Desktop password (issue #152): what a device gives NLA
//! before any part of the desktop is sent. Olo makes it the first time
//! Remote Desktop turns on and keeps it in the person's keyring
//! ([`secrets::REMOTE_DESKTOP`]). The service reads it to check devices;
//! Preferences shows it, copies it and makes a new one. It is never
//! logged, printed or put on a command line (the design's invariant 10).

use std::{
    io::{self, Read},
    os::unix::fs::MetadataExt as _,
    path::Path,
};

use zeroize::Zeroizing;

use crate::secrets;

/// Maximum size of each Remote Desktop PEM file, including headers and wrapping.
pub const MAX_IDENTITY_BYTES: u64 = 32 << 20;

/// Read the certificate or its key. Only a missing directory entry lets
/// the service create a new pair. Keep broken links and unreadable files.
pub fn read_identity_file(path: &Path) -> io::Result<Option<Zeroizing<String>>> {
    read_identity_with(path, |source, text| source.read_to_string(text))
}

fn read_identity_with(path: &Path, read: impl FnOnce(&mut dyn Read, &mut String) -> io::Result<usize>) -> io::Result<Option<Zeroizing<String>>> {
    match path.symlink_metadata() {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e),
        Ok(_) => {}
    }
    let file = olo_xdg::file::open_regular(path)?;
    let before = file.metadata()?;
    if before.len() > MAX_IDENTITY_BYTES {
        return Err(io::ErrorKind::FileTooLarge.into());
    }
    let mut text = Zeroizing::new(String::with_capacity(before.len() as usize + 1));
    let count = read(&mut (&file).take(before.len() + 1), &mut text)?;
    let stamp = |m: &std::fs::Metadata| (m.dev(), m.ino(), m.len(), m.mtime(), m.mtime_nsec(), m.ctime(), m.ctime_nsec());
    if count as u64 != before.len() || stamp(&file.metadata()?) != stamp(&before) || stamp(&path.metadata()?) != stamp(&before) {
        return Err(io::Error::other("the Remote Desktop identity file changed while being read"));
    }
    Ok(Some(text))
}

/// Letters and digits no one mistakes for another (no 0 and O, 1, I and
/// L), upper case only: read aloud or off another screen, typed once.
pub const ALPHABET: &[u8] = b"ABCDEFGHJKMNPQRSTUVWXYZ23456789";

/// A new password: 20 characters from [`ALPHABET`] in four groups of
/// five (about 99 bits), the groups joined by hyphens.
pub fn make() -> Zeroizing<String> {
    let mut out = Zeroizing::new(String::with_capacity(23));
    let mut picked = 0;
    let mut bytes = Zeroizing::new([0u8; 64]);
    while picked < 20 {
        getrandom::fill(&mut bytes[..]).expect("the system's random numbers");
        // (Bytes past a whole number of alphabets are dropped: every
        // character as likely as any other.)
        let whole = 256 - 256 % ALPHABET.len();
        for &b in bytes.iter().filter(|&&b| usize::from(b) < whole) {
            if picked == 20 {
                break;
            }
            if picked > 0 && picked % 5 == 0 {
                out.push('-');
            }
            out.push(char::from(ALPHABET[usize::from(b) % ALPHABET.len()]));
            picked += 1;
        }
    }
    out
}

/// The password in the keyring, if one has been made. Err when the
/// keyring can't be read (it is locked, or there is none).
pub fn read() -> Result<Option<Zeroizing<String>>, String> {
    if secrets::locked() {
        return Err("the keyring is locked".into());
    }
    match secrets::lookup(secrets::REMOTE_DESKTOP.attributes) {
        Ok(Some(bytes)) => {
            let bytes = Zeroizing::new(bytes);
            let text = std::str::from_utf8(&bytes).map_err(|_| "the password in the keyring isn't text".to_owned())?;
            Ok(Some(Zeroizing::new(text.to_owned())))
        }
        Ok(None) => Ok(None),
        Err(e) => Err(format!("the keyring couldn't be read: {e}")),
    }
}

/// The password in the keyring, made and stored first if there is none.
/// Err when the keyring can't be read: then no device can sign in, and
/// the panel says so.
pub fn load_or_make() -> Result<Zeroizing<String>, String> {
    match read()? {
        Some(password) => Ok(password),
        None => renew(),
    }
}

/// A new password, stored in place of the old one. Devices that saved
/// the old one need the new one; a device connected now stays connected.
pub fn renew() -> Result<Zeroizing<String>, String> {
    let kept = secrets::REMOTE_DESKTOP;
    let password = make();
    secrets::store(kept.label, kept.attributes, password.as_bytes()).map_err(|e| format!("the keyring refused the password: {e}"))?;
    Ok(password)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_changing_identity_file_is_never_reported_as_missing_or_complete() {
        let dir = crate::test_dir::new("identity-change-");
        let path = dir.path().join("cert.pem");
        for change in ["grow", "shrink", "replace", "remove"] {
            std::fs::write(&path, "test contents").unwrap();
            let result = read_identity_with(&path, |source, text| {
                let mut first = [0];
                source.read_exact(&mut first)?;
                text.push(char::from(first[0]));
                match change {
                    "grow" => std::fs::File::options().write(true).open(&path)?.set_len(MAX_IDENTITY_BYTES + 1)?,
                    "shrink" => std::fs::File::options().write(true).open(&path)?.set_len(1)?,
                    "replace" => {
                        let next = dir.path().join("incoming");
                        std::fs::write(&next, "test contents")?;
                        std::fs::rename(next, &path)?;
                    }
                    _ => std::fs::remove_file(&path)?,
                }
                let count = source.read_to_string(text)?;
                assert!(count <= "test contents".len());
                Ok(count + 1)
            });
            assert!(result.is_err(), "accepted a {change} during the read");
        }
    }
}
