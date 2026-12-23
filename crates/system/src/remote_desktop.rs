//! The Remote Desktop password (issue #152): what a device gives NLA
//! before any part of the desktop is sent. Olo makes it the first time
//! Remote Desktop turns on and keeps it in the person's keyring
//! ([`secrets::REMOTE_DESKTOP`]). The service reads it to check devices;
//! Preferences shows it, copies it and makes a new one. It is never
//! logged, printed or put on a command line (the design's invariant 10).

use zeroize::Zeroizing;

use crate::secrets;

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
