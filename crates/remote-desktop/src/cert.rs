//! The certificate a device sees the first time it connects, made once
//! and kept in `~/.local/state/olo/remote-desktop/`, with its key in a
//! file only the person can read. A new one is made only when a file is
//! gone, never when one can't be read for a moment, so a device that has
//! checked its fingerprint isn't asked again.

use std::{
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
    let read = |path: &Path| olo_system::remote_desktop::read_identity_file(path).map_err(|e| format!("{}: {e}", path.display()));
    let certificate = |pem: &str| CertificateDer::from_pem_slice(pem.as_bytes()).map_err(|e| format!("the certificate can't be read: {e}"));
    let private_key = |pem: &str| rcgen::KeyPair::from_pem(pem).map_err(|e| format!("the certificate's key can't be read: {e}"));
    let (cert, key) = match (read(&cert_path)?, read(&key_path)?) {
        (Some(c), Some(k)) => (certificate(&c)?, private_key(&k)?),
        (c, k) => {
            // Repair replaces both files. Check the surviving one
            // before making a new pair.
            if let Some(c) = c {
                let cert = certificate(&c)?;
                rustls::server::ParsedCertificate::try_from(&cert).map_err(|e| format!("the certificate can't be read: {e}"))?;
            }
            if let Some(k) = k {
                private_key(&k)?;
            }
            let (c, k) = make(dir, &cert_path, &key_path)?;
            (certificate(&c)?, private_key(&k)?)
        }
    };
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
    let cert_pem = cert.pem();
    for (path, text, mode) in [(key_path, key_pem.as_str(), 0o600), (cert_path, cert_pem.as_str(), 0o644)] {
        olo_kit_base::store::write_synced(path, text.as_bytes(), mode).map_err(|e| format!("{}: {e}", path.display()))?;
    }
    Ok((cert_pem, key_pem))
}

#[cfg(test)]
#[path = "../../../tools/dev/test_dir.rs"]
mod test_dir;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn identity_pipes_never_delay_startup_or_trigger_repair() {
        use std::{os::unix::fs::FileTypeExt as _, sync::mpsc, time::Duration};

        for (kept, missing) in [("cert.pem", "key.pem"), ("key.pem", "cert.pem")] {
            let dir = test_dir::new("remote-pipe-");
            let root = dir.path().to_owned();
            let path = root.join(kept);
            let name = std::ffi::CString::new(path.as_os_str().as_encoded_bytes()).unwrap();
            // SAFETY: The path is NUL-terminated and belongs to this test.
            assert_eq!(unsafe { libc::mkfifo(name.as_ptr(), 0o600) }, 0);
            // Leave a writer connected without sending anything. Dropping
            // it releases even a reader that mistakenly opened the pipe.
            let held = std::fs::File::options().read(true).write(true).open(&path).unwrap();
            let (send, reply) = mpsc::channel();
            let worker = std::thread::spawn(move || {
                let _ = send.send(load_or_make(&root).is_err());
            });
            let refused = reply.recv_timeout(Duration::from_secs(3));
            drop(held);
            assert!(refused.expect("Remote Desktop waited on an identity pipe"));
            worker.join().unwrap();
            assert!(path.symlink_metadata().unwrap().file_type().is_fifo());
            assert!(!dir.path().join(missing).try_exists().unwrap());
        }
    }

    #[test]
    fn a_missing_partner_does_not_replace_a_damaged_certificate_or_key() {
        let dir = test_dir::new("remote-identity-");
        let mut changed = Vec::new();
        for (kept, missing, pem) in
            [("cert.pem", "key.pem", "-----BEGIN CERTIFICATE-----\nAAEC\n-----END CERTIFICATE-----\n"), ("key.pem", "cert.pem", "-----BEGIN PRIVATE KEY-----\nAAEC\n-----END PRIVATE KEY-----\n")]
        {
            let root = dir.path().join(missing);
            std::fs::create_dir(&root).unwrap();
            std::fs::write(root.join(kept), pem).unwrap();
            if load_or_make(&root).is_ok() || std::fs::read(root.join(kept)).unwrap() != pem.as_bytes() || root.join(missing).exists() {
                changed.push(kept);
            }
        }
        assert!(changed.is_empty(), "Remote Desktop replaced or accepted damaged files {changed:?}");
    }

    #[test]
    fn a_link_to_a_missing_identity_file_is_left_for_its_owner() {
        let dir = test_dir::new("remote-linked-");
        let expected = load_or_make(dir.path()).unwrap().fingerprint;
        let mut replaced = Vec::new();
        for missing in [None, Some("cert.pem"), Some("key.pem")] {
            let links = test_dir::new("remote-links-");
            for name in ["cert.pem", "key.pem"] {
                let target = if missing == Some(name) { "absent" } else { name };
                std::os::unix::fs::symlink(dir.path().join(target), links.path().join(name)).unwrap();
            }
            let result = load_or_make(links.path());
            if let Some(name) = missing {
                if result.is_ok() || !links.path().join(name).is_symlink() || std::fs::read_link(links.path().join(name)).unwrap() != dir.path().join("absent") {
                    replaced.push(name);
                }
            } else {
                assert_eq!(result.unwrap().fingerprint, expected);
            }
            assert!(!dir.path().join("absent").exists());
        }
        assert!(replaced.is_empty(), "Remote Desktop replaced or accepted dangling links {replaced:?}");
    }

    #[test]
    fn a_valid_pair_is_kept_and_either_missing_file_can_be_repaired() {
        use std::os::unix::fs::PermissionsExt as _;

        let dir = test_dir::new("remote-repair-");
        // A previous write stopped before the rename. Its file may have
        // acquired different permissions during a restore.
        let interrupted = dir.path().join("key.pem.new");
        std::fs::write(&interrupted, b"interrupted").unwrap();
        std::fs::set_permissions(&interrupted, std::fs::Permissions::from_mode(0o644)).unwrap();
        for missing in [None, Some("cert.pem"), Some("key.pem")] {
            if let Some(name) = missing {
                std::fs::remove_file(dir.path().join(name)).unwrap();
            }
            let identity = load_or_make(dir.path()).unwrap();
            let mode = std::fs::metadata(dir.path().join("key.pem")).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600, "a fresh private key inherited mode {mode:o}");
            let again = load_or_make(dir.path()).unwrap();
            assert_eq!(identity.fingerprint, again.fingerprint);
            assert_eq!(identity.public_key, again.public_key);
        }
        assert!(std::fs::read(&interrupted).is_ok_and(|bytes| bytes == b"interrupted"));
    }
}
