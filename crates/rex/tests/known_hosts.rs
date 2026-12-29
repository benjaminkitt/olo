//! Check the host records Rex reads and writes without opening a connection.

use std::fs;

use russh::keys::{
    Error, PublicKey,
    known_hosts::{check_known_hosts_path, known_host_keys_path, learn_known_hosts_path},
};

const OLD: &str = "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAILIG2T/B0l0gaqj3puu510tu9N1OkQ4znY3LYuEm5zCF";
const NEW: &str = "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIJdD7y3aLq454yWBdwLWbieU1ebz9/cu7/QEXn9OIeZJ";

#[test]
fn either_pin_works_during_rotation_until_revoked() -> Result<(), Error> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("known_hosts");
    let old = PublicKey::from_openssh(OLD)?;
    let new = PublicKey::from_openssh(NEW)?;
    let other = PublicKey::from_openssh("ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIA6rWI3G1sz07DnfFlrouTcysQlj2P+jpNSOEWD9OJ3X")?;
    let check = |key: &PublicKey| check_known_hosts_path("host.example", 22, key, &path);
    let pins = format!("# Rotation\nhost.example\t{OLD}\nhost.example   {NEW}  replacement\n");
    fs::write(&path, &pins)?;
    assert!(check(&old)?);
    assert!(check(&new)?);
    assert!(matches!(check(&other), Err(Error::KeyChanged { line: 2 })));

    fs::write(&path, format!("{pins}@revoked *.example {OLD}\n"))?;
    assert!(check(&new)?);
    assert!(matches!(check(&old), Err(Error::KeyRevoked { line: 4 })));
    assert_eq!(known_host_keys_path("host.example", 22, &path)?, vec![(3, new)]);
    Ok(())
}

#[test]
fn ordinary_pins_respect_host_lists_exclusions_and_ports() -> Result<(), Error> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("known_hosts");
    let key = PublicKey::from_openssh(NEW)?;
    fs::write(
        &path,
        format!(
            "  Alias.Example,*.lab.example,!secret.lab.example\t  {NEW}\n\
             !OFF?.example,o???.example {NEW}\n\
             [*.lab.example]:2200 {NEW}\n\
             @cert-authority ca.example {NEW}\n"
        ),
    )?;
    let check = |host: &str, port| check_known_hosts_path(host, port, &key, &path);
    assert!(check("alias.EXAMPLE", 22)?);
    assert!(check("NODE.lab.example", 22)?);
    assert!(!check("SECRET.lab.example", 22)?);
    assert!(check("open.example", 22)?);
    assert!(!check("off1.example", 22)?);
    assert!(check("node.lab.example", 2200)?);
    assert!(!check("node.lab.example", 2201)?);
    assert!(!check("ca.example", 22)?);
    Ok(())
}

#[test]
fn a_readable_key_must_agree_with_its_type_column() -> Result<(), Error> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("known_hosts");
    let key = PublicKey::from_openssh(NEW)?;
    let (_, blob) = NEW.split_once(' ').unwrap();
    for marker in ["", "@revoked "] {
        fs::write(&path, format!("host.example {NEW}\n{marker}host.example ssh-rsa {blob}\n"))?;
        assert!(check_known_hosts_path("host.example", 22, &key, &path).is_err());
        assert!(known_host_keys_path("host.example", 22, &path).is_err());
        assert!(!check_known_hosts_path("other.example", 22, &key, &path)?);
    }
    Ok(())
}

#[test]
fn learning_a_host_cannot_create_a_pattern_or_a_second_record() -> Result<(), Error> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join(".ssh/known_hosts");
    let key = PublicKey::from_openssh(NEW)?;
    for host in ["", "*.example", "a?.example", "!a", "a,b", "@revoked", "#name", "|1|salt|hash", "a b", "a\nb"] {
        assert!(learn_known_hosts_path(host, 22, &key, &path).is_err(), "{host:?}");
        assert!(!path.exists());
    }

    learn_known_hosts_path("2001:db8::1", 2200, &key, &path)?;
    assert!(check_known_hosts_path("2001:db8::1", 2200, &key, &path)?);
    assert!(!check_known_hosts_path("2001:db8::1", 22, &key, &path)?);
    Ok(())
}
