//! The Remote Desktop password, as the RDP server takes it: its NT hash
//! alone. It is never logged, printed or put on a command line (the
//! design's invariant 10).

use zeroize::Zeroizing;

/// The password in the keyring, made and stored first if there is none
/// (`olo_system::remote_desktop`, which Preferences shares).
pub use olo_system::remote_desktop::load_or_make;

/// What NLA checks a password against, and all it needs: its NT hash,
/// MD4 of its UTF-16, written the way sspi's NTLM takes a hash in place
/// of a password (`$NTLM$:` and 32 hex digits).
pub fn credential(password: &str) -> Zeroizing<String> {
    use md4::Digest as _;
    let utf16 = Zeroizing::new(password.encode_utf16().flat_map(u16::to_le_bytes).collect::<Vec<u8>>());
    let hash = Zeroizing::new(<[u8; 16]>::from(md4::Md4::digest(&utf16[..])));
    let mut out = Zeroizing::new(String::with_capacity(40));
    out.push_str("$NTLM$:");
    for b in hash.iter() {
        out.push(char::from(b"0123456789abcdef"[usize::from(b >> 4)]));
        out.push(char::from(b"0123456789abcdef"[usize::from(b & 15)]));
    }
    out
}
