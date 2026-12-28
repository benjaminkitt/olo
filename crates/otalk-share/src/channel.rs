//! One bounded TLS connection. Stop wakes a blocked accept, connect, read
//! or write through a socket pair, even if no network packet arrives.

use std::{
    io::{self, Read, Write},
    net::{Shutdown, SocketAddr, TcpListener, TcpStream},
    os::{
        fd::{AsFd, OwnedFd},
        unix::net::UnixStream,
    },
    path::Path,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

use anyhow::{Result, ensure};
use olo_pqc::tls;
use rustix::{
    event::{PollFd, PollFlags, Timespec, poll},
    fs::inotify::{self, CreateFlags, WatchFlags},
    net::{self, AddressFamily, SocketFlags, SocketType},
};
use rustls::{
    ClientConfig, ClientConnection, RootCertStore, ServerConfig, ServerConnection, StreamOwned,
    pki_types::{CertificateDer, ServerName},
    server::WebPkiClientVerifier,
    version::TLS13,
};

use crate::{Card, DNS, Station};

const CONNECT: Duration = Duration::from_secs(8);
const TRANSFER: Duration = Duration::from_secs(120);

#[derive(Clone)]
pub struct Cancel {
    read: Arc<UnixStream>,
    wake: Arc<UnixStream>,
    stopped: Arc<AtomicBool>,
    pairing: Option<Arc<OwnedFd>>,
}

impl Cancel {
    pub fn new() -> io::Result<Self> {
        let (read, wake) = UnixStream::pair()?;
        Ok(Self { read: Arc::new(read), wake: Arc::new(wake), stopped: Arc::new(AtomicBool::new(false)), pairing: None })
    }

    /// The watch follows the selected card, so forgetting or replacing it
    /// stops pending I/O even when a different process changes the pairing.
    pub(crate) fn watching(&self, path: &Path) -> io::Result<Self> {
        let fd = inotify::init(CreateFlags::CLOEXEC | CreateFlags::NONBLOCK)?;
        inotify::add_watch(&fd, path, WatchFlags::DELETE_SELF | WatchFlags::MOVE_SELF | WatchFlags::MODIFY | WatchFlags::ATTRIB)?;
        Ok(Self { pairing: Some(Arc::new(fd)), ..self.clone() })
    }

    pub fn cancel(&self) {
        self.stopped.store(true, Ordering::Release);
        let _ = self.wake.shutdown(Shutdown::Both);
    }

    pub(crate) fn check(&self) -> io::Result<()> {
        if self.stopped.load(Ordering::Acquire) {
            return Err(io::Error::new(io::ErrorKind::ConnectionAborted, "The transfer was cancelled."));
        }
        if let Some(card) = &self.pairing {
            let mut changed = [PollFd::new(card.as_ref(), PollFlags::IN)];
            if poll(&mut changed, Some(&Timespec::default()))? != 0 {
                return Err(io::Error::new(io::ErrorKind::ConnectionAborted, "This pairing was withdrawn."));
            }
        }
        Ok(())
    }

    fn wait(&self, fd: &impl AsFd, flags: PollFlags, until: Option<Instant>) -> io::Result<()> {
        loop {
            self.check()?;
            let remaining = until.map(|end| end.saturating_duration_since(Instant::now()));
            let timeout = remaining.map(Timespec::try_from).transpose().map_err(io::Error::other)?;
            let stop = self.read.as_fd();
            let pairing = self.pairing.as_deref().map_or(stop, AsFd::as_fd);
            let mut fds = [PollFd::new(fd, flags), PollFd::new(&stop, PollFlags::IN), PollFd::new(&pairing, PollFlags::IN)];
            match poll(&mut fds, timeout.as_ref()) {
                Err(rustix::io::Errno::INTR) => continue,
                Ok(0) => return Err(io::ErrorKind::TimedOut.into()),
                other => {
                    other?;
                    return self.check();
                }
            }
        }
    }
}

pub(crate) struct Connection {
    socket: TcpStream,
    cancel: Cancel,
    deadline: Instant,
}

impl Connection {
    fn new(socket: TcpStream, cancel: &Cancel) -> io::Result<Self> {
        socket.set_nonblocking(true)?;
        socket.set_nodelay(true)?;
        Ok(Self { socket, cancel: cancel.clone(), deadline: Instant::now() + TRANSFER })
    }

    pub(crate) fn accept(listener: &TcpListener, cancel: &Cancel) -> io::Result<Self> {
        loop {
            cancel.wait(listener, PollFlags::IN, None)?;
            match listener.accept() {
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => continue,
                result => return Self::new(result?.0, cancel),
            }
        }
    }

    pub(crate) fn connect(address: SocketAddr, cancel: &Cancel) -> io::Result<Self> {
        cancel.check()?;
        let family = if address.is_ipv4() { AddressFamily::INET } else { AddressFamily::INET6 };
        let raw = net::socket_with(family, SocketType::STREAM, SocketFlags::NONBLOCK | SocketFlags::CLOEXEC, None)?;
        match net::connect(&raw, &address) {
            Err(rustix::io::Errno::INPROGRESS) => cancel.wait(&raw, PollFlags::OUT, Some(Instant::now() + CONNECT))?,
            result => result?,
        }
        let socket = TcpStream::from(raw);
        if let Some(error) = socket.take_error()? {
            return Err(error);
        }
        Self::new(socket, cancel)
    }

    fn transact(&mut self, flags: PollFlags, mut action: impl FnMut(&mut TcpStream) -> io::Result<usize>) -> io::Result<usize> {
        loop {
            self.cancel.check()?;
            if Instant::now() >= self.deadline {
                return Err(io::ErrorKind::TimedOut.into());
            }
            match action(&mut self.socket) {
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => self.cancel.wait(&self.socket, flags, Some(self.deadline))?,
                result => return result,
            }
        }
    }
}

impl Read for Connection {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        self.transact(PollFlags::IN, |s| s.read(buffer))
    }
}

impl Write for Connection {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.transact(PollFlags::OUT, |s| s.write(bytes))
    }

    fn flush(&mut self) -> io::Result<()> {
        self.socket.flush()
    }
}

fn roots(card: &Card) -> Result<RootCertStore> {
    let mut roots = RootCertStore::empty();
    roots.add(CertificateDer::from(card.certificate.as_slice()))?;
    Ok(roots)
}

fn verify(certs: Option<&[CertificateDer<'_>]>, card: &Card) -> Result<()> {
    ensure!(certs.and_then(|list| list.first()).is_some_and(|actual| actual.as_ref() == card.certificate), "This connection belongs to another peer.");
    Ok(())
}

impl Station {
    pub(crate) fn client(&self, peer: &Card, mut socket: Connection) -> Result<StreamOwned<ClientConnection, Connection>> {
        let (cert, key) = self.identity()?;
        let config = ClientConfig::builder_with_provider(Arc::new(tls::strict_provider()))
            .with_protocol_versions(&[&TLS13])?
            .with_root_certificates(roots(peer)?)
            .with_client_auth_cert(vec![cert], key.into())?;
        let mut tls = ClientConnection::new(Arc::new(config), ServerName::try_from(DNS)?)?;
        while tls.is_handshaking() {
            tls.complete_io(&mut socket)?;
        }
        verify(tls.peer_certificates(), peer)?;
        Ok(StreamOwned::new(tls, socket))
    }

    pub(crate) fn server(&self, peer: &Card, mut socket: Connection) -> Result<StreamOwned<ServerConnection, Connection>> {
        let (cert, key) = self.identity()?;
        let provider = Arc::new(tls::strict_provider());
        let trusted = WebPkiClientVerifier::builder_with_provider(Arc::new(roots(peer)?), provider.clone()).build()?;
        let config = ServerConfig::builder_with_provider(provider).with_protocol_versions(&[&TLS13])?.with_client_cert_verifier(trusted).with_single_cert(vec![cert], key.into())?;
        let mut tls = ServerConnection::new(Arc::new(config))?;
        while tls.is_handshaking() {
            tls.complete_io(&mut socket)?;
        }
        verify(tls.peer_certificates(), peer)?;
        Ok(StreamOwned::new(tls, socket))
    }
}
