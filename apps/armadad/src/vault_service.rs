//! Service entry point for systemd's Armada Vault unit.

use std::fs::{self, File, OpenOptions};
use std::io;
use std::os::linux::net::SocketAddrExt;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{FileTypeExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::os::unix::net::{SocketAddr, UnixDatagram, UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use olo_armada_core::{vault_store::VaultStore, vault_wire::{self, Installation}};

const USER: &str = "olo-agent-armada-vault";
const HOME: &str = "/var/lib/olo-agent-armada-vault";
const UNIT: &[u8] = include_bytes!("../../../data/systemd/olo-agent-armada-vault.service");
const SYSUSERS: &[u8] = include_bytes!("../../../data/sysusers/olo-agent-armada-vault.conf");

/// Set Up runs this fixed operation after the administrator authorizes it. Each published file
/// has its own inode, so a later replacement of the main daemon does not change the Vault.
pub fn provision(daemon_user: &str) -> io::Result<()> {
    // SAFETY: geteuid has no preconditions.
    if unsafe { libc::geteuid() } != 0 {
        return Err(io::Error::new(io::ErrorKind::PermissionDenied, "An administrator must approve setting up the Vault service."));
    }
    let source = File::open("/proc/self/exe")?;
    let meta = source.metadata()?;
    if !meta.is_file() || meta.uid() != 0 || meta.mode() & 0o022 != 0 {
        return Err(io::Error::new(io::ErrorKind::PermissionDenied, "Set Up needs the root-owned Armada host program to install the Vault service."));
    }
    if !Path::new("/run/systemd/system").is_dir() {
        return Err(io::Error::other("This host needs systemd to set up the Vault service."));
    }
    let (daemon_uid, state_dir) = daemon_account(daemon_user)?;
    if let Some(existing) = Installation::active()?
        && (existing.daemon_uid != daemon_uid || existing.state_dir != state_dir)
    {
        return Err(io::Error::new(io::ErrorKind::AlreadyExists, "This Vault already belongs to another Armada account."));
    }
    let sysusers = Path::new("/etc/sysusers.d/olo-agent-armada-vault.conf");
    publish(sysusers, 0o644, SYSUSERS)?;
    if service_uid()?.is_none() {
        match system_tool("systemd-sysusers").arg(sysusers).status() {
            Ok(status) if status.success() => {}
            Ok(_) => return Err(io::Error::other("systemd-sysusers could not create the Vault account.")),
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                let shell = ["/usr/sbin/nologin", "/sbin/nologin"]
                    .into_iter()
                    .find(|path| Path::new(path).is_file())
                    .ok_or_else(|| io::Error::other("The host has no nologin shell for the Vault account."))?;
                run_system(system_tool("useradd").args(["-r", "-M", "-U", "-d", HOME, "-s", shell, USER]), "Could not create the Vault account.")?;
            }
            Err(e) => return Err(e),
        }
    }
    let uid = service_uid()?.ok_or_else(|| io::Error::other("The Vault account is missing."))?;
    if uid == daemon_uid {
        return Err(io::Error::other("The Vault service needs a separate account from the daemon."));
    }
    for (directory, modes) in [(HOME, &[0o700][..]), ("/run/olo-agent-armada-vault", &[0o700, 0o710][..])] {
        match fs::symlink_metadata(directory) {
            Ok(meta) if meta.is_dir() && meta.uid() == uid && modes.contains(&(meta.mode() & 0o777)) => {}
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            _ => return Err(io::Error::new(io::ErrorKind::PermissionDenied, "A Vault directory exists with the wrong owner or permissions.")),
        }
    }
    publish(Path::new("/usr/local/libexec/olo-armada/vault-service"), 0o755, source)?;
    publish(Path::new("/etc/systemd/system/olo-agent-armada-vault.service"), 0o644, UNIT)?;
    let installation = Installation { daemon_uid, vault_uid: uid, state_dir };
    let record = serde_json::to_vec(&installation)?;
    publish(Path::new(vault_wire::CONFIG), 0o644, record.as_slice())?;
    run_system(system_tool("systemctl").arg("daemon-reload"), "Could not read the Vault system unit.")?;
    run_system(system_tool("systemctl").args(["enable", "olo-agent-armada-vault.service"]), "Could not enable the Vault system service.")?;
    run_system(system_tool("systemctl").args(["restart", "olo-agent-armada-vault.service"]), "Could not start the Vault system service.")?;
    publish(Path::new(vault_wire::ACTIVE_CONFIG), 0o644, record.as_slice())
}

fn daemon_account(user: &str) -> io::Result<(u32, PathBuf)> {
    let name = std::ffi::CString::new(user)?;
    // SAFETY: provisioning runs before any threads and copies the passwd fields before the next lookup.
    let entry = unsafe { libc::getpwnam(name.as_ptr()).as_ref() }.ok_or_else(|| io::Error::other("The Armada daemon’s account is missing."))?;
    // SAFETY: NSS returned a valid passwd entry with a NUL-terminated home directory.
    let home = std::ffi::OsStr::from_bytes(unsafe { std::ffi::CStr::from_ptr(entry.pw_dir) }.to_bytes());
    if entry.pw_uid == 0 || user == USER || !Path::new(home).is_absolute() || Path::new(home) == Path::new("/") {
        return Err(io::Error::other("Choose a non-root Armada daemon account with a home directory."));
    }
    Ok((entry.pw_uid, Path::new(home).join(".local/state/olo-armada")))
}

fn service_uid() -> io::Result<Option<u32>> {
    // SAFETY: this runs in the provisioning command before it starts any threads. The C
    // library owns the passwd entry. All its fields are read before another NSS lookup.
    let entry = unsafe { libc::getpwnam(c"olo-agent-armada-vault".as_ptr()).as_ref() };
    let Some(entry) = entry else { return Ok(None) };
    // SAFETY: the non-null passwd entry supplies C strings for the home and shell.
    let dir = unsafe { std::ffi::CStr::from_ptr(entry.pw_dir) };
    let shell = unsafe { std::ffi::CStr::from_ptr(entry.pw_shell) };
    if entry.pw_uid == 0 || dir.to_bytes() != HOME.as_bytes() || !shell.to_bytes().ends_with(b"/nologin") {
        return Err(io::Error::new(io::ErrorKind::PermissionDenied, "The existing Vault account must be a non-root service account with no login shell."));
    }
    Ok(Some(entry.pw_uid))
}

fn system_tool(name: &str) -> Command {
    let mut command = olo_armada_proto::fds::command(name);
    command.env_clear().env("PATH", "/usr/sbin:/usr/bin:/sbin:/bin").env("LC_ALL", "C");
    command
}

fn run_system(command: &mut Command, failure: &'static str) -> io::Result<()> {
    if command.status()?.success() { Ok(()) } else { Err(io::Error::other(failure)) }
}

fn publish(path: &Path, mode: u32, content: impl io::Read) -> io::Result<()> {
    publish_in(Path::new("/"), 0, path, mode, content)
}

fn publish_in(root: &Path, owner: u32, path: &Path, mode: u32, mut content: impl io::Read) -> io::Result<()> {
    let path = olo_armada_elevation_wire::install::trusted_path(root, path, owner, true)?
        .ok_or_else(|| io::Error::new(io::ErrorKind::PermissionDenied, format!("The directories leading to {} must belong to root and deny writes by other accounts.", path.display())))?;
    let dir = path.parent().unwrap();
    let staged = dir.join(format!(".vault-install-{}", olo_armada_proto::new_id()));
    let mut file = OpenOptions::new().write(true).create_new(true).mode(0o600).open(&staged)?;
    let result = (|| {
        io::copy(&mut content, &mut file)?;
        file.set_permissions(fs::Permissions::from_mode(mode))?;
        file.sync_all()?;
        fs::rename(&staged, &path)?;
        File::open(dir)?.sync_all()
    })();
    if result.is_err() {
        let _ = fs::remove_file(&staged);
    }
    result
}

/// The daemon can traverse the runtime directory and connect to the socket. Its UID has
/// no access to the state directory.
pub fn run() -> Result<(), String> {
    // SAFETY: these operations affect this process alone. The service opens no secret files
    // until it has set its mask and disabled dumps.
    unsafe {
        if libc::geteuid() == 0 {
            return Err("Run the Vault through the olo-agent-armada-vault system service.".into());
        }
        libc::umask(0o077);
        if libc::prctl(libc::PR_SET_DUMPABLE, 0, 0, 0, 0) != 0 {
            return Err(format!("Could not disable Vault process dumps: {}", io::Error::last_os_error()));
        }
    }
    let installation = Installation::read().map_err(|e| e.to_string())?.ok_or("Set Up has not installed the Vault configuration.")?;
    // SAFETY: geteuid has no preconditions.
    if installation.vault_uid != unsafe { libc::geteuid() } {
        return Err("The Vault configuration names a different service account.".into());
    }
    let state = directory("STATE_DIRECTORY", &[0o700])?;
    let runtime = directory("RUNTIME_DIRECTORY", &[0o700, 0o710])?;
    let store = VaultStore::open(&state).map_err(|e| e.to_string())?;
    let socket = runtime.join("vault.sock");
    let listener = bind_private(&socket).map_err(|e| format!("Could not open the Vault socket: {e}"))?;
    grant(&socket, 6, installation.daemon_uid, 2).and_then(|()| grant(&runtime, 7, installation.daemon_uid, 1))
        .map_err(|e| format!("Could not grant the Armada daemon access to the Vault socket: {e}"))?;
    notify_ready().map_err(|e| format!("Could not tell systemd that the Vault is ready: {e}"))?;
    for stream in listener.incoming() {
        let stream = match stream {
            Ok(stream) => stream,
            Err(e) if matches!(e.kind(), io::ErrorKind::Interrupted | io::ErrorKind::ConnectionAborted) => continue,
            Err(e) if matches!(e.raw_os_error(), Some(libc::EMFILE | libc::ENFILE | libc::ENOBUFS | libc::ENOMEM)) => {
                std::thread::sleep(Duration::from_millis(100));
                continue;
            }
            Err(e) => return Err(format!("Could not accept a Vault request: {e}")),
        };
        if vault_wire::peer_uid(&stream).ok() != Some(installation.daemon_uid) {
            continue;
        }
        let timeout = Some(Duration::from_secs(30));
        if let Err(why) = stream.set_read_timeout(timeout).and_then(|()| stream.set_write_timeout(timeout)).and_then(|()| vault_wire::serve_one(&store, stream)) {
            tracing::debug!("Vault connection ended: {why}");
        }
    }
    Ok(())
}

fn notify_ready() -> io::Result<()> {
    let Some(path) = std::env::var_os("NOTIFY_SOCKET") else { return Ok(()) };
    let address = match path.as_bytes().strip_prefix(b"@") {
        Some(name) => SocketAddr::from_abstract_name(name)?,
        None => SocketAddr::from_pathname(path)?,
    };
    UnixDatagram::unbound()?.send_to_addr(b"READY=1", &address)?;
    Ok(())
}

fn directory(name: &str, modes: &[u32]) -> Result<PathBuf, String> {
    let dir = std::env::var_os(name).map(PathBuf::from).filter(|p| p.is_absolute()).ok_or_else(|| format!("The Vault system service did not set {name}."))?;
    let meta = fs::symlink_metadata(&dir).map_err(|e| format!("Could not open the Vault directory: {e}"))?;
    // SAFETY: geteuid has no preconditions.
    if !meta.is_dir() || meta.uid() != unsafe { libc::geteuid() } || !modes.contains(&(meta.mode() & 0o777)) {
        return Err(format!("{name} must be owned by the Vault service and have mode 0700."));
    }
    Ok(dir)
}

fn grant(path: &Path, owner: u16, uid: u32, access: u16) -> io::Result<()> {
    // Linux POSIX ACL entries: owner, named user, owning group, mask and other.
    let unnamed = u32::MAX;
    let mut acl = 2_u32.to_le_bytes().to_vec();
    for (tag, rights, id) in [(1_u16, owner, unnamed), (2, access, uid), (4, 0, unnamed), (16, access, unnamed), (32, 0, unnamed)] {
        acl.extend(tag.to_le_bytes());
        acl.extend(rights.to_le_bytes());
        acl.extend(id.to_le_bytes());
    }
    let path = std::ffi::CString::new(path.as_os_str().as_bytes())?;
    // SAFETY: the paths are NUL-terminated and the ACL buffer lives through lsetxattr.
    let result = unsafe { libc::lsetxattr(path.as_ptr(), c"system.posix_acl_access".as_ptr(), acl.as_ptr().cast(), acl.len(), 0) };
    if result == 0 { Ok(()) } else { Err(io::Error::last_os_error()) }
}

fn bind_private(path: &Path) -> io::Result<UnixListener> {
    if let Ok(meta) = fs::symlink_metadata(path)
        && meta.file_type().is_socket()
        && UnixStream::connect(path).is_err_and(|e| e.kind() == io::ErrorKind::ConnectionRefused)
    {
        fs::remove_file(path)?;
    }
    let listener = UnixListener::bind(path)?;
    fs::set_permissions(path, fs::Permissions::from_mode(0o600))?;
    Ok(listener)
}

#[test]
fn vault_publication_checks_both_sides_of_a_linked_usr_local() {
    let root = std::env::temp_dir().join(olo_armada_proto::new_id());
    fs::create_dir_all(root.join("usr")).unwrap();
    fs::create_dir_all(root.join("var/usrlocal")).unwrap();
    std::os::unix::fs::symlink("../var/usrlocal", root.join("usr/local")).unwrap();
    let path = root.join("usr/local/libexec/olo-armada/vault-service");
    let owner = fs::metadata(&root).unwrap().uid();
    let install = || publish_in(&root, owner, &path, 0o755, &b"service"[..]);
    install().unwrap();
    assert_eq!(fs::read(root.join("var/usrlocal/libexec/olo-armada/vault-service")).unwrap(), b"service");
    for dir in ["usr", "var/usrlocal"] {
        fs::set_permissions(root.join(dir), fs::Permissions::from_mode(0o777)).unwrap();
        assert_eq!(install().unwrap_err().kind(), io::ErrorKind::PermissionDenied);
        fs::set_permissions(root.join(dir), fs::Permissions::from_mode(0o755)).unwrap();
    }
    fs::remove_dir_all(root).unwrap();
}
