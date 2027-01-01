//! Optional system service. The administrator names one Rex socket for
//! the account. systemd owns the listener and supplies the encrypted
//! credential. The bootstrap drops all root IDs and groups before reading
//! a single request. Only preopened directories behind root-only parents
//! remain accessible to the service after the drop.

use std::os::unix::fs::{FileTypeExt, MetadataExt, OpenOptionsExt};
use std::path::Path;

use super::*;

pub(super) struct Service {
    socket: PathBuf,
    rex: PathBuf,
}

fn state_paths(account: u32) -> [PathBuf; 2] {
    [format!("/var/lib/olo-rex-vault-{account}").into(), format!("/var/lib/olo-rex-vault-floor-{account}").into()]
}

/// Memory mode requires a fully retired enrollment. Otherwise a host
/// could acknowledge a revocation in memory and then restore a stale
/// protected copy when its administrator enables the socket again.
pub(super) fn configured(account: u32) -> Option<Option<Service>> {
    let file = format!("/etc/olo-rex-vault/{account}");
    let options = File::options().read(true).custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK).open(file);
    let config = match options {
        Ok(file) => file,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            for path in state_paths(account) {
                if !matches!(path.symlink_metadata(), Err(e) if e.kind() == std::io::ErrorKind::NotFound) {
                    return None;
                }
            }
            return Some(None);
        }
        Err(_) => return None,
    };
    let info = config.metadata().ok()?;
    if !info.is_file() || info.uid() != 0 || info.mode() & 0o022 != 0 {
        return None;
    }
    let mut text = String::new();
    config.take(110).read_to_string(&mut text).ok()?;
    let path = text.strip_suffix('\n').unwrap_or(&text);
    if !path.starts_with('/') || path.len() > 107 || path.chars().any(char::is_control) {
        return None;
    }
    Some(Some(Service { socket: format!("/run/olo-rex-vault-{account}.sock").into(), rex: path.into() }))
}

impl Service {
    pub(super) async fn connect(&self) -> Option<UnixStream> {
        let meta = self.socket.symlink_metadata().ok()?;
        if !meta.file_type().is_socket() || meta.uid() != uid() || meta.mode() & 0o077 != 0 {
            return None;
        }
        let stream = UnixStream::connect(&self.socket).await.ok()?;
        // systemd called listen as root. The activated service may have
        // dropped to the Rex account by the time the client connects.
        (stream.peer_cred().ok()?.uid() == 0).then_some(stream)
    }

    pub(super) async fn sync(&self, framed: &[u8], key: &Key) -> Option<()> {
        let mut stream = self.connect().await?;
        stream.write_u8(REPLACE).await.ok()?;
        stream.write_u32(framed.len().try_into().ok()?).await.ok()?;
        stream.write_all(framed).await.ok()?;
        // A running or restored service already has its key. Only an
        // empty, authenticated service receives the provisioning bytes.
        match stream.read_u8().await.ok()? {
            0 => {}
            1 => stream.write_all(key.bytes()).await.ok()?,
            _ => return None,
        }
        stream.shutdown().await.ok()?;
        relay_reply(&mut stream).await
    }
}

pub(super) fn installed_rex(pid: u32) -> bool {
    let Ok(expected) = std::fs::metadata("/usr/bin/rex") else { return false };
    let Ok(running) = std::fs::metadata(format!("/proc/{pid}/exe")) else { return false };
    expected.is_file() && expected.uid() == 0 && expected.mode() & 0o022 == 0 && expected.dev() == running.dev() && expected.ino() == running.ino()
}

/// An O_PATH handle to a private leaf. Its parent remains root-only, so
/// nothing else under the Rex account can reach a record or its floor.
fn state_dir(parent: &Path, account: u32, group: u32) -> Option<File> {
    let parent = File::options().read(true).custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW).open(parent).ok()?;
    let meta = parent.metadata().ok()?;
    if meta.uid() != 0 || meta.mode() & 0o7777 != 0o700 {
        return None;
    }
    let dir = parent.as_raw_fd();
    let name = c"private".as_ptr();
    // SAFETY: the verified directory stays open and the component is a
    // fixed C string. No path supplied by a caller is interpreted.
    unsafe {
        if libc::mkdirat(dir, name, 0o700) == 0 {
            if libc::fchownat(dir, name, account, group, libc::AT_SYMLINK_NOFOLLOW) != 0 {
                return None;
            }
            parent.sync_all().ok()?;
        } else if std::io::Error::last_os_error().kind() != std::io::ErrorKind::AlreadyExists {
            return None;
        }
        let fd = libc::openat(dir, name, libc::O_DIRECTORY | libc::O_PATH | libc::O_NOFOLLOW | libc::O_CLOEXEC);
        (fd >= 0).then(|| File::from_raw_fd(fd))
    }
}

fn open_dir(dir: File) -> Option<File> {
    // SAFETY: obtain a readable handle to this directory after dropping
    // privileges, without walking the root-only parent again.
    let fd = unsafe { libc::openat(dir.as_raw_fd(), c".".as_ptr(), libc::O_DIRECTORY | libc::O_RDONLY | libc::O_CLOEXEC) };
    // SAFETY: openat gave us a new descriptor.
    (fd >= 0).then(|| unsafe { File::from_raw_fd(fd) })
}

fn group(account: u32) -> Option<u32> {
    let mut accounts = String::new();
    File::open("/etc/passwd").ok()?.take(1 << 20).read_to_string(&mut accounts).ok()?;
    accounts.lines().find_map(|line| {
        let mut fields = line.split(':');
        let id: u32 = fields.nth(2)?.parse().ok()?;
        let group: u32 = fields.next()?.parse().ok()?;
        (id == account && group > 0).then_some(group)
    })
}

fn credential() -> Option<Box<Key>> {
    let dir = PathBuf::from(std::env::var_os("CREDENTIALS_DIRECTORY")?);
    let mut file = File::options().read(true).custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK).open(dir.join("vault.key")).ok()?;
    let meta = file.metadata().ok()?;
    if !meta.is_file() || meta.len() != 32 || meta.uid() != 0 || meta.mode() & 0o077 != 0 {
        return None;
    }
    locked_key(&mut file)
}

pub(super) fn start(account: u32) -> Option<()> {
    if uid() != 0 || account == 0 || std::env::var("LISTEN_PID").ok()?.parse::<u32>().ok()? != std::process::id() || std::env::var("LISTEN_FDS").ok()? != "1" {
        return None;
    }
    let service = configured(account)??;
    // Check fd 3 before constructing an owning Rust handle.
    // SAFETY: fcntl only checks whether the inherited descriptor is open.
    if unsafe { libc::fcntl(3, libc::F_GETFD) } < 0 {
        return None;
    }
    // SAFETY: systemd starts this process with one owned listener at fd 3.
    let listener = unsafe { LocalListener::from_raw_fd(3) };
    if listener.local_addr().ok()?.as_pathname()? != service.socket {
        return None;
    }
    listener.set_nonblocking(true).ok()?;
    let group = group(account)?;
    let [data, floor] = state_paths(account);
    let data = state_dir(&data, account, group)?;
    let floor = state_dir(&floor, account, group)?;
    let key = credential()?;
    // SAFETY: single-threaded bootstrap, before starting an async runtime.
    // Drop every supplementary group and all real, effective and saved IDs.
    let dropped = unsafe {
        libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) == 0
            && libc::setgroups(0, std::ptr::null()) == 0
            && libc::setresgid(group, group, group) == 0
            && libc::setresuid(account, account, account) == 0
    };
    if !dropped || uid() != account || !protect() {
        return None;
    }
    let context = format!("rex:{account}:{}", service.rex.to_str()?);
    let store = HostStorage::with_floor(open_dir(data)?, open_dir(floor)?, key, &context).ok()?;
    let mut broker = match store.read().ok()? {
        Some(state) => Some(Broker::restored(state)?),
        None => None,
    };
    let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build().ok()?;
    runtime.block_on(async {
        let listener = UnixListener::from_std(listener).ok()?;
        let mut server = None;
        loop {
            let (stream, _) = listener.accept().await.ok()?;
            if peer(&stream).is_none() {
                continue;
            }
            if configured(account)??.rex != service.rex {
                return None;
            }
            let request = async {
                if server.as_ref().is_none_or(|live: &Live| !alive(&live.pin) || live.events.is_closed()) {
                    let live = Live::connect(&service.rex, true).await?;
                    retire_memory(live.pid).await?;
                    server = Some(live);
                }
                let live = server.as_ref()?;
                if let Some(active) = &mut broker {
                    active.handle(stream, live, Some(&store)).await
                } else {
                    let (mut active, reply, mut stream) = first(stream, live).await?;
                    active.storage_failed = store.save(&active.state).is_err();
                    let failed = active.storage_failed;
                    broker = Some(active);
                    if failed {
                        return None;
                    }
                    stream.write_all(&reply).await.ok()
                }
            };
            let _ = timeout(LIMIT, request).await;
            if broker.as_ref().is_some_and(|b| b.storage_failed) {
                return None;
            }
        }
    })
}

/// Wake a broker left idle by the desktop. It sees the administrator's
/// marker on accept and releases its address before replying with EOF.
/// Refuse service if that address still has an owner.
async fn retire_memory(pid: u32) -> Option<()> {
    let addr = address(pid)?;
    match LocalListener::bind_addr(&addr) {
        Ok(_) => return Some(()),
        Err(e) if e.kind() == std::io::ErrorKind::AddrInUse => {}
        Err(_) => return None,
    }
    let mut previous = connect(pid).await?;
    let _ = previous.shutdown().await;
    if previous.read(&mut [0]).await.ok()? != 0 {
        return None;
    }
    LocalListener::bind_addr(&addr).ok().map(drop)
}

async fn first(mut stream: UnixStream, live: &Live) -> Option<(Broker, [u8; REPLY_LEN], UnixStream)> {
    let (kind, bytes) = frame(&mut stream).await?;
    if kind != REPLACE {
        return None;
    }
    stream.write_u8(1).await.ok()?;
    let mut raw = Zeroizing::new([0u8; 32]);
    stream.read_exact(&mut *raw).await.ok()?;
    if stream.read(&mut [0]).await.ok()? != 0 {
        return None;
    }
    let key = locked_key(&mut raw.as_slice())?;
    drop(raw);
    let packet = Packet::verify(&bytes, &key).ok()?;
    let receipt = packet.receipt(&key, true);
    let broker = Broker::first(key, packet, live)?;
    Some((broker, receipt, stream))
}
