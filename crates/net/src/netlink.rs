//! rtnetlink, as much as watching the way out needs: the kernel's news of
//! links, addresses and routes as they change (a socket in their groups),
//! and asked outright (dumps, and which way a packet to an address would
//! go now: `RTM_GETROUTE`, what `ip route get` asks).

use std::{
    collections::{BTreeMap, BTreeSet},
    io,
    net::{IpAddr, Ipv4Addr, Ipv6Addr},
    os::fd::{AsRawFd, FromRawFd, OwnedFd},
};

const RTM_NEWLINK: u16 = 16;
const RTM_GETLINK: u16 = 18;
const RTM_NEWADDR: u16 = 20;
pub const RTM_DELADDR: u16 = 21;
const RTM_GETADDR: u16 = 22;
const RTM_NEWROUTE: u16 = 24;
const RTM_GETROUTE: u16 = 26;
const NLMSG_ERROR: u16 = 2;
const NLMSG_DONE: u16 = 3;
/// On a dump's messages: the table changed while the kernel dumped it, so the dump can
/// lack what is there or hold it twice.
const NLM_F_DUMP_INTR: u16 = 0x10;

/// The groups watched: links, and IPv4's and IPv6's addresses and routes.
pub const GROUPS: u32 = libc::RTMGRP_LINK as u32 | libc::RTMGRP_IPV4_IFADDR as u32 | libc::RTMGRP_IPV4_ROUTE as u32 | libc::RTMGRP_IPV6_IFADDR as u32 | libc::RTMGRP_IPV6_ROUTE as u32;

const IFLA_IFNAME: u16 = 3;
const IFA_ADDRESS: u16 = 1;
const IFA_LOCAL: u16 = 2;
const RTA_DST: u16 = 1;
const RTA_OIF: u16 = 4;
const RTA_GATEWAY: u16 = 5;
const RTA_PREFSRC: u16 = 7;

/// A netlink socket of the routing family, closed when dropped.
pub struct Netlink {
    fd: OwnedFd,
    seq: std::cell::Cell<u32>,
}

/// One message: its type and what follows its header.
pub type Message = (u16, Vec<u8>);

/// One message as it came: its type, sequence number, what follows its header, and its
/// flags.
pub type Received = (u16, u32, Vec<u8>, u16);

fn align(n: usize) -> usize {
    (n + 3) & !3
}

impl Netlink {
    /// In `groups` (0: none, for asking).
    pub fn open(groups: u32) -> io::Result<Netlink> {
        // SAFETY: plain socket(2).
        let raw = unsafe { libc::socket(libc::AF_NETLINK, libc::SOCK_RAW | libc::SOCK_CLOEXEC, libc::NETLINK_ROUTE) };
        if raw < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: just made, ours alone.
        let fd = unsafe { OwnedFd::from_raw_fd(raw) };
        // SAFETY: a zeroed sockaddr_nl is valid; ours, its length given.
        let mut addr: libc::sockaddr_nl = unsafe { std::mem::zeroed() };
        addr.nl_family = libc::AF_NETLINK as u16;
        addr.nl_groups = groups;
        // SAFETY: as above.
        if unsafe { libc::bind(raw, (&addr as *const libc::sockaddr_nl).cast(), std::mem::size_of::<libc::sockaddr_nl>() as u32) } < 0 {
            return Err(io::Error::last_os_error());
        }
        if groups != 0 {
            // Room for a burst (a VPN's routes coming up at once); one
            // that overflows it anyway is ENOBUFS, and read whole again.
            let size: libc::c_int = 1 << 20;
            // SAFETY: an int option, its size given.
            unsafe { libc::setsockopt(raw, libc::SOL_SOCKET, libc::SO_RCVBUF, (&size as *const libc::c_int).cast(), std::mem::size_of::<libc::c_int>() as u32) };
        }
        Ok(Netlink { fd, seq: std::cell::Cell::new(1) })
    }

    pub fn raw(&self) -> i32 {
        self.fd.as_raw_fd()
    }

    fn send(&self, kind: u16, flags: u16, body: &[u8]) -> io::Result<u32> {
        let seq = self.seq.get().wrapping_add(1);
        self.seq.set(seq);
        let len = 16 + body.len();
        let mut msg = Vec::with_capacity(len);
        msg.extend_from_slice(&(len as u32).to_ne_bytes());
        msg.extend_from_slice(&kind.to_ne_bytes());
        msg.extend_from_slice(&(libc::NLM_F_REQUEST as u16 | flags).to_ne_bytes());
        msg.extend_from_slice(&seq.to_ne_bytes());
        msg.extend_from_slice(&0u32.to_ne_bytes());
        msg.extend_from_slice(body);
        // SAFETY: a zeroed sockaddr_nl is the kernel's address.
        let mut to: libc::sockaddr_nl = unsafe { std::mem::zeroed() };
        to.nl_family = libc::AF_NETLINK as u16;
        // SAFETY: the buffer and address are ours, their lengths given.
        let sent = unsafe { libc::sendto(self.raw(), msg.as_ptr().cast(), msg.len(), 0, (&to as *const libc::sockaddr_nl).cast(), std::mem::size_of::<libc::sockaddr_nl>() as u32) };
        if sent < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(seq)
    }

    /// The messages of one datagram (waiting for one if `wait`; none if
    /// there isn't one and not). ENOBUFS: some were lost. A signal that
    /// interrupts the wait is not an error: the wait goes on. (Given as
    /// one, it ended the watcher for good.)
    pub fn recv(&self, wait: bool) -> io::Result<Vec<Received>> {
        // Linux returns the full packet length with MSG_TRUNC. Peek
        // first so even a large batch of addresses stays on the socket
        // until we can read it all. Each socket has a single reader.
        let flags = libc::MSG_TRUNC | if wait { 0 } else { libc::MSG_DONTWAIT };
        let read = |buf: &mut [u8], extra| loop {
            // SAFETY: recv writes at most buf.len() bytes, including
            // zero on the peek. Its return value can be larger.
            let n = unsafe { libc::recv(self.raw(), buf.as_mut_ptr().cast(), buf.len(), flags | extra) };
            if n >= 0 {
                return Ok(Some(n as usize));
            }
            let e = io::Error::last_os_error();
            match e.kind() {
                io::ErrorKind::Interrupted => {}
                io::ErrorKind::WouldBlock => return Ok(None),
                _ => return Err(e),
            }
        };
        let Some(len) = read(&mut [], libc::MSG_PEEK)? else { return Ok(Vec::new()) };
        let mut buf = Vec::new();
        buf.try_reserve_exact(len).map_err(|_| io::Error::from_raw_os_error(libc::ENOMEM))?;
        buf.resize(len, 0);
        let Some(n) = read(&mut buf, 0)? else { return Ok(Vec::new()) };
        buf.get(..n).map(split).ok_or_else(|| io::Error::from_raw_os_error(libc::ENOBUFS))
    }

    /// Ask (`kind` with `body`, a dump if `dump`) and gather the answer
    /// ([`gather`]).
    fn ask(&self, kind: u16, dump: bool, body: &[u8]) -> io::Result<Vec<Message>> {
        let seq = self.send(kind, if dump { libc::NLM_F_DUMP as u16 } else { 0 }, body)?;
        gather(seq, dump, || self.recv(true))
    }

    /// Every link: its index, and what's known of it.
    pub fn links(&self) -> io::Result<BTreeMap<u32, Link>> {
        let mut out = BTreeMap::new();
        for (t, m) in self.ask(RTM_GETLINK, true, &[0u8; 16])? {
            if t == RTM_NEWLINK
                && let Some((index, link)) = link(&m)
            {
                out.insert(index, link);
            }
        }
        Ok(out)
    }

    /// Every address on every link: the link's index and the address.
    pub fn addresses(&self) -> io::Result<BTreeSet<(u32, IpAddr)>> {
        let mut out = BTreeSet::new();
        for (t, m) in self.ask(RTM_GETADDR, true, &[0u8; 8])? {
            if t == RTM_NEWADDR
                && let Some(a) = address(&m)
            {
                out.insert(a);
            }
        }
        Ok(out)
    }

    /// The way a packet to `to` would go now, if there's one. An error:
    /// the question failed, which says nothing of the way ([`route`]).
    pub fn way_to(&self, to: IpAddr) -> io::Result<Option<Way>> {
        let mut body = vec![0u8; 12];
        let octets: Vec<u8> = match to {
            IpAddr::V4(a) => {
                body[0] = libc::AF_INET as u8;
                body[1] = 32;
                a.octets().to_vec()
            }
            IpAddr::V6(a) => {
                body[0] = libc::AF_INET6 as u8;
                body[1] = 128;
                a.octets().to_vec()
            }
        };
        put_attr(&mut body, RTA_DST, &octets);
        route(self.ask(RTM_GETROUTE, false, &body))
    }
}

/// The answer to request `seq` in the datagrams `next` gives: every
/// message up to a dump's end, or the one answer. A dump the kernel
/// marks as interrupted (`NLM_F_DUMP_INTR`: the table changed under it)
/// is read to its end and is an error, since it can lack an address
/// that is there. So is one the kernel ends with an error: its last
/// message (`NLMSG_DONE`) begins with the dump's result, 0 or an errno
/// negated. (Taken as whole, the connections on an address either dump
/// lacked were cut. The kernel is asked while the network changes,
/// which is when its tables do.)
fn gather(seq: u32, dump: bool, mut next: impl FnMut() -> io::Result<Vec<Received>>) -> io::Result<Vec<Message>> {
    let mut out = Vec::new();
    let mut interrupted = false;
    loop {
        for (t, s, payload, flags) in next()? {
            if s != seq {
                continue;
            }
            interrupted |= dump && flags & NLM_F_DUMP_INTR != 0;
            let status = || payload.get(..4).map_or(0, |b| i32::from_ne_bytes(b.try_into().unwrap()));
            match t {
                NLMSG_DONE if status() < 0 => return Err(io::Error::from_raw_os_error(-status())),
                NLMSG_DONE if interrupted => return Err(io::ErrorKind::Interrupted.into()),
                NLMSG_DONE => return Ok(out),
                NLMSG_ERROR if status() == 0 => return Ok(out),
                NLMSG_ERROR => return Err(io::Error::from_raw_os_error(-status())),
                _ => {
                    out.push((t, payload));
                    if !dump {
                        return Ok(out);
                    }
                }
            }
        }
    }
}

/// What the kernel's answer to "which way to an address" (`asked`) says.
/// The kernel says "no way" as an error too (`ENETUNREACH` and others),
/// so an error is no way, but for those that say the question itself
/// failed: it was interrupted, or the kernel or the socket had no room
/// for it. (Each of those read as no way out, and a program was told it
/// was offline until the network's next change.)
fn route(asked: io::Result<Vec<Message>>) -> io::Result<Option<Way>> {
    match asked {
        Ok(reply) => Ok(reply.into_iter().find(|(t, _)| *t == RTM_NEWROUTE).and_then(|(_, m)| way(&m))),
        Err(e) if e.kind() == io::ErrorKind::Interrupted || matches!(e.raw_os_error(), Some(libc::EAGAIN | libc::ENOBUFS | libc::ENOMEM | libc::EBUSY)) => Err(e),
        Err(_) => Ok(None),
    }
}

/// The messages in a datagram: each one's type, sequence number, body
/// and flags.
fn split(mut data: &[u8]) -> Vec<Received> {
    let mut out = Vec::new();
    while data.len() >= 16 {
        let len = u32::from_ne_bytes(data[0..4].try_into().unwrap()) as usize;
        if len < 16 || len > data.len() {
            break;
        }
        let kind = u16::from_ne_bytes(data[4..6].try_into().unwrap());
        let flags = u16::from_ne_bytes(data[6..8].try_into().unwrap());
        let seq = u32::from_ne_bytes(data[8..12].try_into().unwrap());
        out.push((kind, seq, data[16..len].to_vec(), flags));
        data = &data[align(len).min(data.len())..];
    }
    out
}

fn put_attr(out: &mut Vec<u8>, kind: u16, data: &[u8]) {
    let len = 4 + data.len();
    out.extend_from_slice(&(len as u16).to_ne_bytes());
    out.extend_from_slice(&kind.to_ne_bytes());
    out.extend_from_slice(data);
    out.resize(align(out.len()), 0);
}

/// A message's attributes, after its fixed part of `head` bytes.
fn attrs(m: &[u8], head: usize) -> Vec<(u16, &[u8])> {
    let mut out = Vec::new();
    let mut at = head;
    while at + 4 <= m.len() {
        let len = u16::from_ne_bytes(m[at..at + 2].try_into().unwrap()) as usize;
        let kind = u16::from_ne_bytes(m[at + 2..at + 4].try_into().unwrap()) & 0x3fff;
        if len < 4 || at + len > m.len() {
            break;
        }
        out.push((kind, &m[at + 4..at + len]));
        at += align(len);
    }
    out
}

fn ip(data: &[u8]) -> Option<IpAddr> {
    match data.len() {
        4 => Some(IpAddr::V4(Ipv4Addr::from(<[u8; 4]>::try_from(data).ok()?))),
        16 => Some(IpAddr::V6(Ipv6Addr::from(<[u8; 16]>::try_from(data).ok()?))),
        _ => None,
    }
}

/// A link (an interface).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Link {
    pub name: String,
    /// Up, and with a carrier (`IFF_RUNNING`): packets can go.
    pub running: bool,
    pub loopback: bool,
}

/// A link message (`ifinfomsg`): its index and what it says.
pub fn link(m: &[u8]) -> Option<(u32, Link)> {
    if m.len() < 16 {
        return None;
    }
    let index = i32::from_ne_bytes(m[4..8].try_into().ok()?) as u32;
    let flags = u32::from_ne_bytes(m[8..12].try_into().ok()?);
    let name = attrs(m, 16).into_iter().find(|(k, _)| *k == IFLA_IFNAME).map(|(_, v)| String::from_utf8_lossy(v.split(|b| *b == 0).next().unwrap_or_default()).into_owned()).unwrap_or_default();
    let up = flags & libc::IFF_UP as u32 != 0;
    Some((index, Link { name, running: up && flags & libc::IFF_RUNNING as u32 != 0, loopback: flags & libc::IFF_LOOPBACK as u32 != 0 }))
}

/// An address message (`ifaddrmsg`): the link's index and the address
/// (IPv4's own is `IFA_LOCAL`, `IFA_ADDRESS` being a point-to-point
/// link's other end; IPv6 has only `IFA_ADDRESS`).
pub fn address(m: &[u8]) -> Option<(u32, IpAddr)> {
    if m.len() < 8 {
        return None;
    }
    let index = u32::from_ne_bytes(m[4..8].try_into().ok()?);
    let a = attrs(m, 8);
    let local = a.iter().find(|(k, _)| *k == IFA_LOCAL).or_else(|| a.iter().find(|(k, _)| *k == IFA_ADDRESS))?;
    Some((index, ip(local.1)?))
}

/// Which way packets go: out of which link, from which address, through
/// which gateway.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Way {
    pub link: u32,
    pub from: Option<IpAddr>,
    pub gateway: Option<IpAddr>,
}

/// A route message (`rtmsg`), as `RTM_GETROUTE` answers.
pub fn way(m: &[u8]) -> Option<Way> {
    if m.len() < 12 {
        return None;
    }
    let mut w = Way { link: 0, from: None, gateway: None };
    for (k, v) in attrs(m, 12) {
        match k {
            RTA_OIF => w.link = u32::from_ne_bytes(v.get(..4)?.try_into().ok()?),
            RTA_PREFSRC => w.from = ip(v),
            RTA_GATEWAY => w.gateway = ip(v),
            _ => {}
        }
    }
    Some(w)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    #[test]
    fn messages_and_attributes_are_read() {
        // An address message: AF_INET, /24, link 3, IFA_LOCAL 192.168.1.20.
        let mut m = vec![libc::AF_INET as u8, 24, 0, 0];
        m.extend_from_slice(&3u32.to_ne_bytes());
        put_attr(&mut m, IFA_ADDRESS, &[192, 168, 1, 20]);
        put_attr(&mut m, IFA_LOCAL, &[192, 168, 1, 20]);
        assert_eq!(address(&m), Some((3, "192.168.1.20".parse().unwrap())));
        // Enough addresses to cross 64 KiB in one datagram. Losing
        // its tail would skip the last address change.
        let mut d = Vec::new();
        for seq in 1..=1800u32 {
            d.extend_from_slice(&((16 + m.len()) as u32).to_ne_bytes());
            d.extend_from_slice(&RTM_DELADDR.to_ne_bytes());
            d.extend_from_slice(&0u16.to_ne_bytes());
            d.extend_from_slice(&seq.to_ne_bytes());
            d.extend_from_slice(&0u32.to_ne_bytes());
            d.extend_from_slice(&m);
        }
        let (sender, receiver) = std::os::unix::net::UnixDatagram::pair().unwrap();
        let events = Netlink { fd: receiver.into(), seq: Default::default() };
        sender.send(&d).unwrap();
        let got = events.recv(false).unwrap();
        assert_eq!(got.len(), 1800);
        let (kind, seq, body, _) = got.last().unwrap();
        assert_eq!((*kind, *seq, address(body)), (RTM_DELADDR, 1800, address(&m)));
        assert!(events.recv(false).unwrap().is_empty());
    }

    /// The kernel's own answers, here: there's a loopback link, and a
    /// way to it.
    #[test]
    fn the_kernel_answers() {
        let nl = Netlink::open(0).unwrap();
        let links = whole(|| nl.links());
        assert!(links.values().any(|l| l.loopback && l.running), "{links:?}");
        let addrs = whole(|| nl.addresses());
        assert!(addrs.iter().any(|(_, a)| a.is_loopback()), "{addrs:?}");
        let w = nl.way_to("127.0.0.1".parse().unwrap()).unwrap().unwrap();
        assert!(links.get(&w.link).is_some_and(|l| l.loopback), "{w:?}");
    }

    /// The kernel's answer to `ask` here, asked again as often as olo_net itself asks when
    /// this computer's network changes under the dump: that is no fault of the test's.
    pub(crate) fn whole<T>(ask: impl Fn() -> io::Result<T>) -> T {
        for _ in 1..crate::READ_TRIES {
            match ask() {
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                answered => return answered.unwrap(),
            }
        }
        ask().unwrap()
    }

    /// A datagram of `messages`, each a type, flags and body, in answer to request 5.
    fn datagram(messages: &[(u16, u16, &[u8])]) -> Vec<Received> {
        let mut d = Vec::new();
        for (kind, flags, body) in messages {
            d.extend_from_slice(&((16 + body.len()) as u32).to_ne_bytes());
            d.extend_from_slice(&kind.to_ne_bytes());
            d.extend_from_slice(&flags.to_ne_bytes());
            d.extend_from_slice(&5u32.to_ne_bytes());
            d.extend_from_slice(&0u32.to_ne_bytes());
            d.extend_from_slice(body);
        }
        split(&d)
    }

    /// The kernel marks a dump of a table that changed under it. Such a dump was taken
    /// as the whole table, so an address it lacked counted as gone and its connections
    /// were cut.
    #[test]
    fn a_dump_the_kernel_interrupted_is_not_taken_for_the_whole_table() {
        let multi = libc::NLM_F_MULTI as u16;
        let address: &[u8] = &[libc::AF_INET as u8, 24, 0, 0, 3, 0, 0, 0];
        let mut whole = vec![datagram(&[(RTM_NEWADDR, multi, address), (RTM_NEWADDR, multi, address)]), datagram(&[(NLMSG_DONE, multi, &[])])].into_iter();
        assert_eq!(gather(5, true, || Ok(whole.next().unwrap())).unwrap().len(), 2);
        let mut cut_short = vec![datagram(&[(RTM_NEWADDR, multi, address), (RTM_NEWADDR, multi | NLM_F_DUMP_INTR, address)]), datagram(&[(NLMSG_DONE, multi | NLM_F_DUMP_INTR, &[])])].into_iter();
        let got = gather(5, true, || Ok(cut_short.next().unwrap()));
        assert_eq!(got.map_err(|e| e.kind()), Err(io::ErrorKind::Interrupted));
    }

    /// A dump the kernel could not finish ends with its error in the last message. That
    /// message was not read, so the part that came was taken for the whole table.
    #[test]
    fn a_dump_that_ended_in_an_error_is_not_taken_for_the_whole_table() {
        let multi = libc::NLM_F_MULTI as u16;
        let address: &[u8] = &[libc::AF_INET as u8, 24, 0, 0, 3, 0, 0, 0];
        let dump = |status: i32| {
            let mut came = vec![datagram(&[(RTM_NEWADDR, multi, address)]), datagram(&[(NLMSG_DONE, multi, &status.to_ne_bytes())])].into_iter();
            gather(5, true, || Ok(came.next().unwrap()))
        };
        assert_eq!(dump(0).unwrap().len(), 1);
        assert_eq!(dump(-libc::ENOMEM).map_err(|e| e.raw_os_error()), Err(Some(libc::ENOMEM)));
    }

    /// The kernel answers "no way there" as an error, and every error was read as that:
    /// one that meant the question had failed told a program it was offline.
    #[test]
    fn a_route_question_that_failed_is_not_no_way_there() {
        let refused = |errno: i32| gather(5, false, || Ok(datagram(&[(NLMSG_ERROR, 0, &(-errno).to_ne_bytes())])));
        assert_eq!(route(refused(libc::ENETUNREACH)).unwrap(), None);
        assert_eq!(route(refused(libc::EHOSTUNREACH)).unwrap(), None);
        assert!(route(refused(libc::ENOBUFS)).is_err(), "no room for the question was read as no way there");
        assert!(route(Err(io::ErrorKind::Interrupted.into())).is_err(), "a question interrupted was read as no way there");
    }
}
