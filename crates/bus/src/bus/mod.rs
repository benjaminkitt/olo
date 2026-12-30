use crate::spawn;
use anyhow::{Context as _, Result, bail};
use async_io::Async;
use std::{
    env,
    ffi::{OsStr, OsString},
    fs::File,
    io,
    os::unix::{
        ffi::{OsStrExt as _, OsStringExt as _},
        fs::{FileTypeExt as _, MetadataExt as _, OpenOptionsExt as _},
        net::{SocketAddr, UnixDatagram, UnixListener},
    },
    path::{Path, PathBuf},
    str::FromStr,
    sync::Arc,
};
use tracing::{debug, info, trace, warn};
use zbus::{
    Address, AuthMechanism, Connection, Guid, OwnedGuid,
    address::{
        Transport,
        transport::{Unix, UnixSocket},
    },
    connection::{self, socket::BoxedSplit},
};

use crate::{
    fdo::{self, DBus, Monitoring},
    peers::Peers,
};

/// The bus.
#[derive(Debug)]
pub struct Bus {
    inner: Inner,
    listener: Async<UnixListener>,
    file: Option<SocketFile>,
}

// All (cheaply) cloneable fields of `Bus` go here.
#[derive(Clone, Debug)]
pub struct Inner {
    address: Address,
    peers: Arc<Peers>,
    guid: OwnedGuid,
    next_id: usize,
    auth_mechanism: AuthMechanism,
    _self_conn: Connection,
}

impl Bus {
    pub async fn for_address(address: Option<&str>) -> Result<Self> {
        Self::listen(address, false).await
    }

    /// olo-session may have to restart its private bus after a crash.
    pub async fn for_session(address: &str) -> Result<Self> {
        Self::listen(Some(address), true).await
    }

    async fn listen(address: Option<&str>, recover: bool) -> Result<Self> {
        let (socket, guid) = Self::socket(address)?;
        let (listener, socket, file) = Self::bind(socket, recover)?;
        let address = Address::new(Transport::Unix(Unix::new(socket))).set_guid(guid.clone())?;
        let auth_mechanism = AuthMechanism::External;

        let peers = Peers::new();

        let dbus = DBus::new(peers.clone(), guid.clone());
        let dbus_at_root = DBus::new(peers.clone(), guid.clone());
        let monitoring = Monitoring::new(peers.clone());

        // Create a peer for ourselves.
        trace!("Creating self-dial connection.");
        let (client_socket, peer_socket) = zbus::connection::socket::Channel::pair();
        let service_conn = connection::Builder::authenticated_socket(client_socket, guid.clone())?
            .p2p()
            .unique_name(fdo::BUS_NAME)?
            .name(fdo::BUS_NAME)?
            .serve_at(fdo::DBus::PATH, dbus)?
            // Olo: dbus-daemon and dbus-broker take these calls at any path,
            // and Flatpak's xdg-dbus-proxy makes its own at `/`.
            .serve_at("/", dbus_at_root)?
            .serve_at(fdo::Monitoring::PATH, monitoring)?
            .build()
            .await?;
        let peer_messages = connection::Builder::authenticated_socket(peer_socket, guid.clone())?.p2p().build_message_stream().await?;

        peers.add_us(peer_messages).await;
        trace!("Self-dial connection created.");

        Ok(Self { listener, file, inner: Inner { address, peers, guid, next_id: 0, auth_mechanism, _self_conn: service_conn } })
    }

    pub fn address(&self) -> &Address {
        &self.inner.address
    }

    pub async fn run(&mut self) -> Result<()> {
        loop {
            self.accept_next().await?;
        }
    }

    pub async fn cleanup(self) -> Result<()> {
        if let Some(file) = self.file {
            file.remove()?;
        }
        Ok(())
    }

    fn socket(address: Option<&str>) -> Result<(UnixSocket, OwnedGuid)> {
        let Some(address) = address else {
            let runtime = env::var_os("XDG_RUNTIME_DIR").map(PathBuf::from).unwrap_or_else(|| Path::new("/run/user").join(rustix::process::getuid().to_string()));
            return Ok((UnixSocket::Dir(runtime), Guid::generate().into()));
        };
        let address = Address::from_str(address)?;
        let Transport::Unix(unix) = address.transport() else {
            bail!("Unsupported address `{address}` (Unix sockets only).");
        };
        let socket = match unix.path() {
            UnixSocket::File(path) => UnixSocket::File(decode(path.as_os_str())?.into()),
            UnixSocket::Dir(dir) | UnixSocket::TmpDir(dir) => UnixSocket::Dir(decode(dir.as_os_str())?.into()),
            #[cfg(target_os = "linux")]
            UnixSocket::Abstract(name) => UnixSocket::Abstract(decode(name)?),
            _ => bail!("Unsupported Unix address."),
        };
        let guid = match address.guid() {
            Some(guid) => guid.to_owned().into(),
            None => Guid::generate().into(),
        };
        Ok((socket, guid))
    }

    fn bind(socket: UnixSocket, recover: bool) -> Result<(Async<UnixListener>, UnixSocket, Option<SocketFile>)> {
        let recover = recover && matches!(&socket, UnixSocket::File(_));
        let socket = match socket {
            UnixSocket::Dir(dir) => UnixSocket::File(dir.join(format!("dbus-{}", fastrand::u32(1_000_000..u32::MAX)))),
            other => other,
        };
        let (listener, file) = match &socket {
            #[cfg(target_os = "linux")]
            UnixSocket::Abstract(name) => {
                use std::os::linux::net::SocketAddrExt;
                let addr = SocketAddr::from_abstract_name(name.as_bytes())?;
                (UnixListener::bind_addr(&addr)?, None)
            }
            UnixSocket::File(path) => {
                let listener = match UnixListener::bind(path) {
                    Err(e) if recover && e.kind() == io::ErrorKind::AddrInUse => {
                        let old = SocketFile::open(path)?;
                        let probe = UnixDatagram::unbound()?;
                        probe.set_nonblocking(true)?;
                        // Linux refuses a datagram connection to an active
                        // stream with EPROTOTYPE, without queueing a client.
                        if !probe.connect(path).is_err_and(|e| e.kind() == io::ErrorKind::ConnectionRefused) {
                            return Err(e.into());
                        }
                        old.remove()?;
                        UnixListener::bind(path)?
                    }
                    result => result?,
                };
                (listener, Some(SocketFile::open(path)?))
            }
            _ => bail!("Unsupported Unix address."),
        };
        info!("Listening at {socket}.");
        Ok((Async::new(listener)?, socket, file))
    }

    async fn accept_next(&mut self) -> Result<()> {
        let socket = self.accept().await?;

        let id = self.next_id();
        let inner = self.inner.clone();
        spawn(async move {
            if let Err(e) = inner.peers.clone().add(&inner.guid, id, socket, inner.auth_mechanism).await {
                warn!("Failed to establish connection: {}", e);
            }
        });

        Ok(())
    }

    async fn accept(&mut self) -> Result<BoxedSplit> {
        let (stream, _) = self.listener.accept().await?;
        debug!("Accepted connection on address `{}`", self.inner.address);

        Ok(stream.into())
    }

    pub fn peers(&self) -> &Arc<Peers> {
        &self.inner.peers
    }

    pub fn guid(&self) -> &OwnedGuid {
        &self.inner.guid
    }

    pub fn auth_mechanism(&self) -> AuthMechanism {
        self.inner.auth_mechanism
    }

    fn next_id(&mut self) -> usize {
        self.inner.next_id += 1;

        self.inner.next_id
    }
}

// zbus 5.19 escapes Unix address values on output but leaves the escapes
// in place on input. Decode only after splitting the address options.
fn decode(value: &OsStr) -> Result<OsString> {
    let mut bytes = value.as_bytes().iter().copied();
    let mut raw = Vec::with_capacity(bytes.len());
    while let Some(b) = bytes.next() {
        if b == b'%' {
            let mut hex = || bytes.next().and_then(|b| char::from(b).to_digit(16)).context("Invalid percent escape in Unix bus address");
            raw.push((hex()? * 16 + hex()?) as u8);
        } else {
            raw.push(b);
        }
    }
    Ok(OsString::from_vec(raw))
}

#[derive(Debug)]
struct SocketFile {
    path: PathBuf,
    // Pin the inode so a replacement cannot reuse its number.
    pin: File,
}

impl SocketFile {
    fn open(path: &Path) -> io::Result<Self> {
        let pin = File::options().read(true).custom_flags(libc::O_PATH | libc::O_NOFOLLOW).open(path)?;
        let meta = pin.metadata()?;
        if !meta.file_type().is_socket() || meta.uid() != rustix::process::geteuid().as_raw() {
            return Err(io::ErrorKind::AddrInUse.into());
        }
        Ok(Self { path: path.to_owned(), pin })
    }

    fn remove(self) -> io::Result<()> {
        let original = self.pin.metadata()?;
        match std::fs::symlink_metadata(&self.path) {
            Ok(now) if (now.dev(), now.ino()) == (original.dev(), original.ino()) => std::fs::remove_file(self.path),
            Err(e) if e.kind() != io::ErrorKind::NotFound => Err(e),
            _ => Ok(()),
        }
    }
}
