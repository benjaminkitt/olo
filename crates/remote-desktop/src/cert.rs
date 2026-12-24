//! The certificate a device sees the first time it connects, made once
//! and kept in `~/.local/state/olo/remote-desktop/`, with its key in a
//! file only the person can read. A new one is made only when a file is
//! gone, never when one can't be read for a moment, so a device that has
//! checked its fingerprint isn't asked again.

use std::{
    io::Write as _,
    os::unix::fs::OpenOptionsExt as _,
    path::{Path, PathBuf},
    sync::Arc,
};

use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer, pem::PemObject as _};
use sha2::Digest as _;

/// What TLS and NLA need of the certificate.
pub struct Identity {
    /// TLS 1.2 and 1.3 with the ordinary provider (RDP clients can't meet
    /// a post-quantum-only one), no client certificates, and no key log
    /// whatever `SSLKEYLOGFILE` says.
    pub tls: Arc<rustls::ServerConfig>,
    /// The certificate's public key as CredSSP binds the session to it
    /// (its SubjectPublicKeyInfo's key).
    pub public_key: Vec<u8>,
    /// Its SHA-256, as `AA:BB:…`, which Preferences shows.
    pub fingerprint: String,
}

fn files(dir: &Path) -> (PathBuf, PathBuf) {
    (dir.join("cert.pem"), dir.join("key.pem"))
}

/// The certificate in `dir`, made first if either file is missing: RSA
/// 2048, which every RDP client takes (ECDSA worked in the two clients
/// tried, Windows' own was not). Err, and nothing made, when a file is
/// there and can't be read or isn't a certificate or a key.
pub fn load_or_make(dir: &Path) -> Result<Identity, String> {
    let (cert_path, key_path) = files(dir);
    let read = |path: &Path| match std::fs::read_to_string(path) {
        Ok(text) => Ok(Some(zeroize::Zeroizing::new(text))),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(format!("{}: {e}", path.display())),
    };
    let (cert_pem, key_pem) = match (read(&cert_path)?, read(&key_path)?) {
        (Some(c), Some(k)) => (c.to_string(), k),
        _ => make(dir, &cert_path, &key_path)?,
    };
    let cert = CertificateDer::from_pem_slice(cert_pem.as_bytes()).map_err(|e| format!("the certificate can't be read: {e}"))?;
    let key = rcgen::KeyPair::from_pem(&key_pem).map_err(|e| format!("the certificate's key can't be read: {e}"))?;
    let public_key = key.public_key_raw().to_vec();
    let der = PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(key.serialize_der()));
    let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
    let tls = rustls::ServerConfig::builder_with_provider(provider)
        .with_protocol_versions(&[&rustls::version::TLS13, &rustls::version::TLS12])
        .map_err(|e| e.to_string())?
        .with_no_client_auth()
        .with_single_cert(vec![cert.clone()], der)
        .map_err(|e| format!("the certificate doesn't go with its key: {e}"))?;
    Ok(Identity { tls: Arc::new(tls), public_key, fingerprint: fingerprint(&cert) })
}

/// The certificate's SHA-256 as upper-case hex pairs joined by colons.
fn fingerprint(cert: &[u8]) -> String {
    sha2::Sha256::digest(cert).iter().map(|b| format!("{b:02X}")).collect::<Vec<_>>().join(":")
}

/// This computer's name, as the system has it.
fn hostname() -> Option<String> {
    let mut buf = [0u8; 256];
    // SAFETY: the buffer and its length.
    if unsafe { libc::gethostname(buf.as_mut_ptr().cast(), buf.len()) } != 0 {
        return None;
    }
    let end = buf.iter().position(|&b| b == 0)?;
    Some(String::from_utf8_lossy(&buf[..end]).into_owned()).filter(|n| !n.is_empty())
}

/// A new self-signed certificate, named for this computer, its key
/// written first and readable by the person alone.
fn make(dir: &Path, cert_path: &Path, key_path: &Path) -> Result<(String, zeroize::Zeroizing<String>), String> {
    std::fs::create_dir_all(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    let key = rcgen::KeyPair::generate_rsa_for(&rcgen::PKCS_RSA_SHA256, rcgen::RsaKeySize::_2048).map_err(|e| e.to_string())?;
    let name = hostname().unwrap_or_else(|| "olo".into());
    let mut params = rcgen::CertificateParams::new(vec![name.clone()]).map_err(|e| e.to_string())?;
    params.distinguished_name.push(rcgen::DnType::CommonName, name);
    let cert = params.self_signed(&key).map_err(|e| e.to_string())?;
    let key_pem = zeroize::Zeroizing::new(key.serialize_pem());
    let write = |path: &Path, text: &str, mode: u32| -> std::io::Result<()> {
        let tmp = path.with_extension("pem.new");
        let mut f = std::fs::OpenOptions::new().write(true).create(true).truncate(true).mode(mode).open(&tmp)?;
        f.write_all(text.as_bytes())?;
        f.sync_all()?;
        std::fs::rename(tmp, path)
    };
    write(key_path, &key_pem, 0o600).map_err(|e| format!("{}: {e}", key_path.display()))?;
    write(cert_path, &cert.pem(), 0o644).map_err(|e| format!("{}: {e}", cert_path.display()))?;
    Ok((cert.pem(), key_pem))
}
