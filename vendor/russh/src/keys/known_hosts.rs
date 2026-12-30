use std::borrow::Cow;
use std::fs::{File, OpenOptions};
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::env;

use data_encoding::BASE64_MIME;
use hmac::{Hmac, KeyInit, Mac};
use log::debug;
use sha1::Sha1;

use crate::keys::Error;

/// Check whether the host is known, from its standard location.
pub fn check_known_hosts(
    host: &str,
    port: u16,
    pubkey: &ssh_key::PublicKey,
) -> Result<bool, Error> {
    check_known_hosts_path(host, port, pubkey, known_hosts_path()?)
}

/// Check that a server key matches the one recorded in file `path`.
pub fn check_known_hosts_path<P: AsRef<Path>>(
    host: &str,
    port: u16,
    pubkey: &ssh_key::PublicKey,
    path: P,
) -> Result<bool, Error> {
    check_host_key(host, port, pubkey, None, path.as_ref())
}

/// Check a server identity in `path`. A certificate's public key can match an
/// ordinary pin. A revoked public key or signing key always refuses the identity.
pub fn check_known_hosts_identity_path(
    host: &str,
    port: u16,
    identity: &crate::keys::PublicKeyOrCertificate,
    path: impl AsRef<Path>,
) -> Result<bool, Error> {
    let signer = identity.certificate().map(ssh_key::Certificate::signature_key);
    check_host_key(host, port, &identity.public_key(), signer, path.as_ref())
}

fn check_host_key(
    host: &str,
    port: u16,
    pubkey: &ssh_key::PublicKey,
    signer: Option<&ssh_key::public::KeyData>,
    path: &Path,
) -> Result<bool, Error> {
    let keys = read_host_keys(host, port, path)?;
    if let Some((line, _)) = keys.revoked.iter().find(|(_, revoked)| {
        revoked.key_data() == pubkey.key_data() || signer == Some(revoked.key_data())
    }) {
        return Err(Error::KeyRevoked { line: *line });
    }
    // During rotation either pin can match. Report the first conflict only
    // after checking all the pins for this algorithm.
    let algorithm = pubkey.algorithm();
    let mut changed = None;
    for (line, recorded) in keys.ordinary {
        if recorded.key_data() == pubkey.key_data() {
            return Ok(true);
        }
        if changed.is_none() && algorithm == recorded.algorithm() {
            changed = Some(line);
        }
    }
    match changed {
        Some(line) => Err(Error::KeyChanged { line }),
        None => Ok(false),
    }
}

/// The known_hosts file used by the default host key checks.
pub fn known_hosts_path() -> Result<PathBuf, Error> {
    env::home_dir()
        .map(|home_dir| home_dir.join(".ssh").join("known_hosts"))
        .ok_or(Error::NoHomeDir)
}

/// Get the ordinary host pins recorded in the user's known_hosts file.
pub fn known_host_keys(host: &str, port: u16) -> Result<Vec<(usize, ssh_key::PublicKey)>, Error> {
    known_host_keys_path(host, port, known_hosts_path()?)
}

/// Get the ordinary, unrevoked host pins in `path`. Use `check_known_hosts_path`
/// when deciding whether to trust a particular key.
pub fn known_host_keys_path<P: AsRef<Path>>(
    host: &str,
    port: u16,
    path: P,
) -> Result<Vec<(usize, ssh_key::PublicKey)>, Error> {
    let mut keys = read_host_keys(host, port, path.as_ref())?;
    keys.ordinary.retain(|(_, key)| {
        !keys.revoked.iter().any(|(_, revoked)| revoked.key_data() == key.key_data())
    });
    Ok(keys.ordinary)
}

#[derive(Default)]
struct HostKeys {
    ordinary: Vec<(usize, ssh_key::PublicKey)>,
    revoked: Vec<(usize, ssh_key::PublicKey)>,
}

fn open_known_hosts(options: &mut OpenOptions, path: &Path) -> std::io::Result<File> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.custom_flags(libc::O_NONBLOCK);
    }
    let file = options.open(path)?;
    if !file.metadata()?.is_file() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "known_hosts must be a regular file",
        ));
    }
    Ok(file)
}

fn read_host_keys(host: &str, port: u16, path: &Path) -> Result<HostKeys, Error> {
    use crate::keys::parse_public_key_base64;

    let file = match open_known_hosts(OpenOptions::new().read(true), path) {
        Ok(file) => file,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(HostKeys::default()),
        Err(e) => return Err(e.into()),
    };
    let host_port = if port == 22 {
        Cow::Borrowed(host)
    } else {
        Cow::Owned(format!("[{host}]:{port}"))
    };
    let lower_host = if host.bytes().any(|byte| byte.is_ascii_uppercase()) {
        Cow::Owned(host_port.to_ascii_lowercase())
    } else {
        Cow::Borrowed(host_port.as_ref())
    };
    debug!("host_port = {host_port:?}");
    let mut keys = HostKeys::default();
    let mut reader = BufReader::new(file);
    let mut text = String::new();
    let mut line = 0;
    loop {
        text.clear();
        if reader.read_line(&mut text)? == 0 {
            break;
        }
        line += 1;
        let mut fields = text.split_ascii_whitespace();
        let Some(first) = fields.next() else { continue };
        let (hosts, revoked) = match first {
            "@revoked" => (fields.next().ok_or(Error::CouldNotReadKey)?, true),
            // A CA record cannot authorize an ordinary host key.
            marker if marker.starts_with(['@', '#']) => continue,
            hosts => (hosts, false),
        };
        if !match_hostname(&host_port, &lower_host, hosts) {
            continue;
        }
        let kind = match fields.next() {
            Some(kind) => kind,
            None if revoked => return Err(Error::CouldNotReadKey),
            None => continue,
        };
        let encoded = fields.next().ok_or(Error::CouldNotReadKey)?;
        let certificate = revoked && kind.ends_with("-cert-v01@openssh.com");
        let key = if certificate { parse_revoked_certificate(kind, encoded) } else { parse_public_key_base64(encoded) };
        match key {
            // A revoked certificate's own type was checked before extracting its key.
            Ok(key) if !certificate && key.algorithm().as_str() != kind => {
                return Err(ssh_key::Error::AlgorithmUnknown.into());
            }
            Ok(key) if revoked => keys.revoked.push((line, key)),
            Ok(key) => keys.ordinary.push((line, key)),
            // Olo: ssh-keyscan can write key types this library doesn't read.
            // Skip only when the line and the key bytes name the same
            // unsupported type. A damaged supported key is still an error.
            Err(Error::SshKey(ssh_key::Error::Encoding(ssh_encoding::Error::Label(e))))
                if e.label() == kind
                    && blob_type(encoded).as_deref() == Some(kind)
                    && kind.parse::<ssh_key::Algorithm>().is_err() =>
            {
                debug!("known_hosts line {line}: key type {kind:?} not supported, skipped");
            }
            Err(e) => return Err(e),
        }
    }
    Ok(keys)
}

fn parse_revoked_certificate(kind: &str, encoded: &str) -> Result<ssh_key::PublicKey, Error> {
    let blob = BASE64_MIME.decode(encoded.as_bytes())?;
    super::key::check_cert_nesting(&blob)?;
    let certificate = ssh_key::Certificate::from_bytes(&blob)?;
    if certificate.algorithm().to_certificate_type() != kind {
        return Err(ssh_key::Error::AlgorithmUnknown.into());
    }
    Ok(certificate.public_key().clone().into())
}

/// Olo: the key type a `known_hosts` key names first in its own bytes (an SSH string, after
/// base64), where it can be read.
fn blob_type(key: &str) -> Option<String> {
    let blob = BASE64_MIME.decode(key.as_bytes()).ok()?;
    let (len, rest) = blob.split_first_chunk::<4>()?;
    let name = rest.get(..u32::from_be_bytes(*len) as usize)?;
    String::from_utf8(name.to_vec()).ok()
}

fn match_hostname(host: &str, lower_host: &str, patterns: &str) -> bool {
    let mut matched = false;
    for entry in patterns.split(',') {
        let (negated, entry) = entry.strip_prefix('!').map_or((false, entry), |entry| (true, entry));
        let matches = if let Some(encoded) = entry.strip_prefix("|1|") {
            let mut parts = encoded.split('|');
            let Some(Ok(salt)) = parts.next().map(|p| BASE64_MIME.decode(p.as_bytes())) else {
                continue;
            };
            let Some(Ok(hash)) = parts.next().map(|p| BASE64_MIME.decode(p.as_bytes())) else {
                continue;
            };
            // OpenSSH hashes the lowercase name. A record hashed from the name as
            // typed matches too.
            let hashed_from = |name: &str| {
                Hmac::<Sha1>::new_from_slice(&salt)
                    .is_ok_and(|hmac| hmac.chain_update(name).verify_slice(&hash).is_ok())
            };
            hashed_from(lower_host) || (lower_host != host && hashed_from(host))
        } else {
            match_host_pattern(host.as_bytes(), entry.as_bytes())
        };
        if matches {
            if negated {
                return false;
            }
            matched = true;
        }
    }
    matched
}

/// OpenSSH hostname wildcards used by pins and revocations. When a literal
/// fails, let the most recent '*' consume one more byte and try its suffix.
fn match_host_pattern(mut host: &[u8], mut pattern: &[u8]) -> bool {
    let mut star = None;
    while let Some((first, rest)) = host.split_first() {
        match pattern.split_first() {
            Some((b'*', suffix)) => {
                star = Some((host, suffix));
                pattern = suffix;
            }
            Some((c, suffix)) if *c == b'?' || c.eq_ignore_ascii_case(first) => {
                host = rest;
                pattern = suffix;
            }
            _ => {
                let Some((from, suffix)) = star else { return false };
                let Some((_, more)) = from.split_first() else { return false };
                star = Some((more, suffix));
                host = more;
                pattern = suffix;
            }
        }
    }
    pattern.iter().all(|c| *c == b'*')
}

/// Record a host's public key into the user's known_hosts file.
pub fn learn_known_hosts(host: &str, port: u16, pubkey: &ssh_key::PublicKey) -> Result<(), Error> {
    learn_known_hosts_path(host, port, pubkey, known_hosts_path()?)
}

/// Record a host's public key into a nonstandard location.
pub fn learn_known_hosts_path<P: AsRef<Path>>(
    host: &str,
    port: u16,
    pubkey: &ssh_key::PublicKey,
    path: P,
) -> Result<(), Error> {
    // A trust prompt covers one host. Never save its name as a pattern,
    // a list of hosts or a marker.
    if host.is_empty() || host.starts_with(['@', '#', '!', '|']) || host.contains(['*', '?', ',']) || host.bytes().any(|byte| byte == b' ' || byte.is_ascii_control()) {
        return Err(std::io::Error::new(std::io::ErrorKind::InvalidInput, "known_hosts needs a single literal hostname").into());
    }
    if let Some(parent) = path.as_ref().parent() {
        std::fs::create_dir_all(parent)?
    }
    let mut file = open_known_hosts(
        OpenOptions::new().read(true).append(true).create(true),
        path.as_ref(),
    )?;

    // Test whether the known_hosts file ends with a \n
    let mut buf = [0; 1];
    let mut ends_in_newline = false;
    if file.seek(SeekFrom::End(-1)).is_ok() {
        file.read_exact(&mut buf)?;
        ends_in_newline = buf[0] == b'\n';
    }

    // Write the key.
    file.seek(SeekFrom::End(0))?;
    let mut file = std::io::BufWriter::new(file);
    if !ends_in_newline {
        file.write_all(b"\n")?;
    }
    if port != 22 {
        write!(file, "[{host}]:{port} ")?
    } else {
        write!(file, "{host} ")?
    }
    file.write_all(pubkey.to_openssh()?.as_bytes())?;
    file.write_all(b"\n")?;
    file.flush()?;
    Ok(())
}

#[cfg(test)]
mod test {
    use std::fs::File;

    use super::*;
    use crate::keys::parse_public_key_base64;

    const HOST_KEY: &str = "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAILIG2T/B0l0gaqj3puu510tu9N1OkQ4znY3LYuEm5zCF";

    #[test]
    fn revoked_host_key_takes_precedence_over_ordinary_entries() -> Result<(), Error> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("known_hosts");
        let key = ssh_key::PublicKey::from_openssh(HOST_KEY)?;
        let mut outcomes = Vec::new();
        let mut expected = Vec::new();
        for (entries, line) in [
            (format!("@revoked example.com {HOST_KEY}\n"), 3),
            (format!("example.com {HOST_KEY}\n@revoked example.com {HOST_KEY}\n"), 4),
            (format!("@revoked example.com {HOST_KEY}\nexample.com {HOST_KEY}\n"), 3),
        ] {
            std::fs::write(&path, format!("# comment\n\n{entries}"))?;
            outcomes.push(check_known_hosts_path("example.com", 22, &key, &path).map_err(|e| e.to_string()));
            expected.push(Err(format!("The server key is revoked at line {line}")));
            assert!(known_host_keys_path("example.com", 22, &path)?.is_empty());
        }
        assert_eq!(outcomes, expected);
        Ok(())
    }

    #[test]
    fn revocations_follow_the_marked_host_patterns() -> Result<(), Error> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("known_hosts");
        let key = ssh_key::PublicKey::from_openssh(HOST_KEY)?;
        std::fs::write(
            &path,
            format!(
                "@revoked\t*.example,!safe.example\t{HOST_KEY}\n\
                 @revoked [other.example]:2200 {HOST_KEY}\n\
                 @revoked |1|O33ESRMWPVkMYIwJ1Uw+n877jTo=|nuuC5vEqXlEZ/8BXQR7m619W6Ak= {HOST_KEY}\n\
                 @cert-authority ca.invalid {HOST_KEY}\n\
                 safe.example {HOST_KEY}\n"
            ),
        )?;
        let checked = |name, port| check_known_hosts_path(name, port, &key, &path).map_err(|e| e.to_string());
        let revoked = |line| Err(format!("The server key is revoked at line {line}"));
        assert_eq!(
            [checked("sub.example", 22), checked("safe.example", 22), checked("other.example", 2200), checked("example.com", 22), checked("ca.invalid", 22), checked("@revoked", 22)],
            [revoked(1), Ok(true), revoked(2), revoked(3), Ok(false), Ok(false)]
        );
        Ok(())
    }

    #[test]
    fn hashed_records_match_the_lowercase_and_the_typed_spelling() -> Result<(), Error> {
        use ssh_key::{PrivateKey, private::Ed25519Keypair};

        const SALT: &str = "|1|O33ESRMWPVkMYIwJ1Uw+n877jTo=";
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("known_hosts");
        let key = ssh_key::PublicKey::from_openssh(HOST_KEY)?;
        let other = PrivateKey::from(Ed25519Keypair::from_seed(&[5; 32]));
        let other = other.public_key().to_openssh()?;
        let checked = |port, entries: String| {
            std::fs::write(&path, entries).map_err(|e| e.to_string())?;
            check_known_hosts_path("Example.COM", port, &key, &path).map_err(|e| e.to_string())
        };
        let mut results = Vec::new();
        // Each hash is the HMAC-SHA1 of the name beside it, keyed by SALT.
        for (port, plain, hash) in [
            (22, "Example.COM", "nuuC5vEqXlEZ/8BXQR7m619W6Ak="), // example.com
            (22, "Example.COM", "U/D/b2FeL4pqqhAPu+Krhhilq2Y="), // Example.COM
            (2200, "[Example.COM]:2200", "CCuFKsUmADl/0oF+UOrctPcSaZI="), // [example.com]:2200
            (2200, "[Example.COM]:2200", "4DcaipBFsL7cE7hDORfDnJKSqlE="), // [Example.COM]:2200
        ] {
            let changed = format!("# Another key\n{SALT}|{hash} {other}\n");
            let revoked = format!("{plain} {HOST_KEY}\n\n@revoked {SALT}|{hash} {HOST_KEY}\n");
            results.push([
                checked(port, changed),
                checked(port, revoked.clone()),
                checked(2201, revoked),
            ]);
        }
        let expected = [
            Err("The server key changed at line 2".to_owned()),
            Err("The server key is revoked at line 3".to_owned()),
            Ok(false),
        ];
        assert_eq!(results, vec![expected; 4]);
        Ok(())
    }

    #[test]
    fn a_matching_pin_without_its_key_is_an_error() -> Result<(), Error> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("known_hosts");
        let key = ssh_key::PublicKey::from_openssh(HOST_KEY)?;
        std::fs::write(&path, "example.com ssh-ed25519 \n")?;
        assert!(check_known_hosts_path("example.com", 22, &key, &path).is_err());
        assert!(!check_known_hosts_path("other.example", 22, &key, &path)?);
        Ok(())
    }

    #[test]
    #[cfg(unix)]
    fn only_a_missing_known_hosts_file_is_empty() -> Result<(), Error> {
        use std::io::ErrorKind;
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir()?;
        let path = dir.path().join("known_hosts");
        let keys = |path: &Path| known_host_keys_path("example.com", 22, path);
        assert!(keys(&path)?.is_empty());
        assert!(matches!(keys(dir.path()), Err(Error::IO(_))), "a directory must fail to read");
        std::fs::write(&path, format!("example.com {HOST_KEY}\n"))?;
        let bad_parent = keys(&path.join("child"));
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o000))?;
        let probe = File::open(&path);
        let unreadable = keys(&path);
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600))?;
        assert!(matches!(bad_parent, Err(Error::IO(e)) if e.kind() == ErrorKind::NotADirectory));
        if let Err(e) = probe {
            assert_eq!(e.kind(), ErrorKind::PermissionDenied);
            assert!(matches!(unreadable, Err(Error::IO(e)) if e.kind() == ErrorKind::PermissionDenied));
        }
        Ok(())
    }

    #[test]
    #[cfg(unix)]
    fn known_hosts_opens_only_regular_files() {
        use std::io::ErrorKind;
        use std::os::unix::fs::symlink;
        use std::process::Command;
        use std::time::{Duration, Instant};

        const CHILD: &str = "OLO_KNOWN_HOSTS_FIFO_CHECK";
        const TEST: &str = "keys::known_hosts::test::known_hosts_opens_only_regular_files";
        let host = "example.com";
        let key = ssh_key::PublicKey::from_openssh(HOST_KEY).unwrap();
        if let Some(operation) = std::env::var_os(CHILD) {
            let result = match operation.to_str().unwrap() {
                "read" => check_known_hosts_path(host, 22, &key, "pipe").map(|_| ()),
                "learn" => learn_known_hosts_path(host, 22, &key, "pipe"),
                _ => unreachable!(),
            };
            assert!(matches!(result, Err(Error::IO(e)) if e.kind() == ErrorKind::InvalidData));
            return;
        }

        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("known_hosts");
        learn_known_hosts_path(host, 22, &key, &file).unwrap();
        assert!(check_known_hosts_path(host, 22, &key, &file).unwrap());
        let link = dir.path().join("linked");
        symlink(&file, &link).unwrap();
        learn_known_hosts_path("other.example", 2222, &key, &link).unwrap();
        assert!(check_known_hosts_path("other.example", 2222, &key, &link).unwrap());
        assert!(check_known_hosts_path(host, 22, &key, &link).unwrap());
        assert!(link.is_symlink());
        assert!(
            Command::new("mkfifo")
                .current_dir(dir.path())
                .arg("pipe")
                .status()
                .unwrap()
                .success()
        );

        let mut results = Vec::new();
        for operation in ["read", "learn"] {
            let mut child = Command::new(std::env::current_exe().unwrap())
                .args(["--exact", TEST, "--nocapture"])
                .env(CHILD, operation)
                .current_dir(dir.path())
                .spawn()
                .unwrap();
            let until = Instant::now() + Duration::from_secs(4);
            let result = loop {
                if let Some(status) = child.try_wait().unwrap() {
                    break if status.success() {
                        "refused FIFO"
                    } else {
                        "wrong FIFO result"
                    };
                }
                if Instant::now() >= until {
                    child.kill().unwrap();
                    child.wait().unwrap();
                    break "blocked on FIFO";
                }
                std::thread::sleep(Duration::from_millis(10));
            };
            results.push((operation, result));
        }
        assert_eq!(
            results,
            [("read", "refused FIFO"), ("learn", "refused FIFO")]
        );
    }

    #[test]
    fn revoking_a_certificate_revokes_its_public_key() -> Result<(), Error> {
        use ssh_key::{PrivateKey, certificate, private::Ed25519Keypair};

        let host = "example.com";
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("known_hosts");
        let signer = PrivateKey::from(Ed25519Keypair::from_seed(&[1; 32]));
        let leaf = PrivateKey::from(Ed25519Keypair::from_seed(&[2; 32]));
        let mut cert = certificate::Builder::new(vec![3; 32], leaf.public_key(), 0, u64::MAX)?;
        cert.cert_type(certificate::CertType::Host)?;
        cert.valid_principal(host)?;
        let cert = cert.sign(&signer)?;
        std::fs::write(
            &path,
            format!("{host} {}\n@revoked {host} {}\n", leaf.public_key().to_openssh()?, cert.to_openssh()?),
        )?;
        assert!(matches!(check_known_hosts_path(host, 22, leaf.public_key(), &path), Err(Error::KeyRevoked { line: 2 })));
        Ok(())
    }

    #[test]
    fn revoked_certificate_records_obey_the_certificate_marker_limit() -> Result<(), Error> {
        use ssh_key::{PrivateKey, certificate, private::Ed25519Keypair};

        let host = "example.com";
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("known_hosts");
        let signer = PrivateKey::from(Ed25519Keypair::from_seed(&[1; 32]));
        let leaf = PrivateKey::from(Ed25519Keypair::from_seed(&[2; 32]));
        // A flat certificate with opaque nonce bytes exercises the marker limit.
        let nonce = b"-cert-v01@".repeat(9);
        let mut cert = certificate::Builder::new(nonce, leaf.public_key(), 0, u64::MAX)?;
        cert.cert_type(certificate::CertType::Host)?;
        cert.valid_principal(host)?;
        let cert = cert.sign(&signer)?;
        std::fs::write(&path, format!("@revoked {host} {}\n", cert.to_openssh()?))?;
        let result = check_known_hosts_path(host, 22, leaf.public_key(), &path);
        assert!(
            matches!(
                result,
                Err(Error::SshKey(ssh_key::Error::CertificateFieldInvalid(
                    certificate::Field::SignatureKey
                )))
            ),
            "{result:?}"
        );
        Ok(())
    }

    #[test]
    fn test_check_known_hosts() {
        env_logger::try_init().unwrap_or(());
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("known_hosts");
        {
            let mut f = File::create(&path).unwrap();
            f.write_all(b"[localhost]:13265 ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIJdD7y3aLq454yWBdwLWbieU1ebz9/cu7/QEXn9OIeZJ\n").unwrap();
            f.write_all(b"#pijul.org,37.120.161.53 ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIA6rWI3G2sz07DnfFlrouTcysQlj2P+jpNSOEWD9OJ3X\n").unwrap();
            f.write_all(b"pijul.org,37.120.161.53 ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIA6rWI3G1sz07DnfFlrouTcysQlj2P+jpNSOEWD9OJ3X\n").unwrap();
            f.write_all(b"|1|O33ESRMWPVkMYIwJ1Uw+n877jTo=|nuuC5vEqXlEZ/8BXQR7m619W6Ak= ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAILIG2T/B0l0gaqj3puu510tu9N1OkQ4znY3LYuEm5zCF\n").unwrap();
        }

        // Valid key, non-standard port.
        let host = "localhost";
        let port = 13265;
        let hostkey = parse_public_key_base64(
            "AAAAC3NzaC1lZDI1NTE5AAAAIJdD7y3aLq454yWBdwLWbieU1ebz9/cu7/QEXn9OIeZJ",
        )
        .unwrap();
        assert!(check_known_hosts_path(host, port, &hostkey, &path).unwrap());

        // Valid key, hashed.
        let host = "example.com";
        let port = 22;
        let hostkey = parse_public_key_base64(
            "AAAAC3NzaC1lZDI1NTE5AAAAILIG2T/B0l0gaqj3puu510tu9N1OkQ4znY3LYuEm5zCF",
        )
        .unwrap();
        assert!(check_known_hosts_path(host, port, &hostkey, &path).unwrap());

        // Valid key, several hosts, port 22
        let host = "pijul.org";
        let port = 22;
        let hostkey = parse_public_key_base64(
            "AAAAC3NzaC1lZDI1NTE5AAAAIA6rWI3G1sz07DnfFlrouTcysQlj2P+jpNSOEWD9OJ3X",
        )
        .unwrap();
        assert!(check_known_hosts_path(host, port, &hostkey, &path).unwrap());

        // Now with the key in a comment above, check that it's not recognized
        let host = "pijul.org";
        let port = 22;
        let hostkey = parse_public_key_base64(
            "AAAAC3NzaC1lZDI1NTE5AAAAIA6rWI3G2sz07DnfFlrouTcysQlj2P+jpNSOEWD9OJ3X",
        )
        .unwrap();
        assert!(check_known_hosts_path(host, port, &hostkey, &path).is_err());
    }
}
