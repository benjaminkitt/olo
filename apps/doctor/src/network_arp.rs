//! Doctor's IPv4 ARP repair. A confirmed pair gets its own rule and
//! root-owned copy of Doctor. Only that copy accepts device events.
//! The rule follows permanent addresses. The record in /run says which
//! values Doctor actually wrote on this instance of an adapter.

use olo_system::network::health::{self, Action, Adapter, Confidence, Issue, Problem, Request};
use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};
use std::{
    ffi::{CString, OsStr},
    fs::{self, File, OpenOptions},
    io::{Read, Seek, Write},
    os::{
        fd::{AsRawFd as _, FromRawFd as _, OwnedFd},
        unix::fs::{MetadataExt as _, OpenOptionsExt as _, PermissionsExt as _},
    },
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

const CHANGED: &str = /* words */ "The adapters or their settings changed. Check the network again.";
const MANUAL: &str = /* words */ "The network administrator has already set these options. Review them before making changes.";
const FILES: &str = /* words */ "Olo couldn’t verify the network repair files. Check them before trying again.";
const CANCELED: &str = /* words */ "The network repair was canceled.";
const ROLLBACK: &str = /* words */ "Olo couldn’t restore every network setting. Check the adapters before trying again.";

const RULES: &str = "etc/udev/rules.d";
const PROGRAMS: &str = "usr/local/libexec";
const PROGRAM: &str = "olo-network-arp-";
const RULE: &str = "99-zz-olo-network-arp-";
const LABEL: &str = "# Olo Doctor ARP rule 1 ";
const KEYS: [&str; 2] = ["arp_ignore", "arp_announce"];
const TARGET: [u8; 2] = [1, 2];
const FLAGS: i32 = libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_NOCTTY;
const LIMIT: usize = 4096;

type Check<T> = Result<T, &'static str>;
type Id = [u8; 32];
type Fields = [bool; 2];

/// The receipt names one generation. Neither paths, interface names nor
/// values to write are accepted from the user's Fixed history.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Undo {
    generation: Id,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Rule {
    nonce: [u8; 16],
    // Affected adapter first, then the adapter that answered for it.
    devices: [Id; 2],
    wifi: [bool; 2],
    fields: [Fields; 2],
    image: Id,
    bytes: u64,
    modified: (i64, i64),
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Instance {
    generation: Id,
    index: u32,
    node: u64,
    fields: Fields,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct Device {
    name: String,
    index: u32,
    node: u64,
    wifi: bool,
    permanent: Id,
    current: [u8; 6],
}

fn mac(text: &str) -> Check<[u8; 6]> {
    let mut parts = text.split(':');
    let mut address = [0; 6];
    for b in &mut address {
        let pair = parts.next().filter(|s| s.len() == 2 && s.bytes().all(|c| c.is_ascii_hexdigit())).ok_or(CHANGED)?;
        *b = u8::from_str_radix(pair, 16).map_err(|_| CHANGED)?;
    }
    if parts.next().is_some() || address == [0; 6] || address[0] & 1 != 0 {
        return Err(CHANGED);
    }
    Ok(address)
}

fn valid_name(name: &str) -> bool {
    !matches!(name, "" | "all" | "default" | "lo") && name.len() < libc::IFNAMSIZ && name.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
}

// Never fall back to the current MAC. It can be randomized or cloned.
// This local ioctl asks the driver for its factory address. No packet is sent.
fn permanent_address(_: &Path, name: &str) -> Check<[u8; 6]> {
    #[repr(C)]
    struct Address {
        command: u32,
        size: u32,
        bytes: [u8; 32],
    }
    const ETHTOOL_GPERMADDR: u32 = 0x20;
    let mut address = Address { command: ETHTOOL_GPERMADDR, size: 32, bytes: [0; 32] };
    // SAFETY: the name has already been bounded to IFNAMSIZ minus one.
    // ifreq starts zeroed, the driver receives a live aligned buffer of
    // the advertised length, and OwnedFd takes only a successful socket.
    unsafe {
        let fd = libc::socket(libc::AF_INET, libc::SOCK_DGRAM | libc::SOCK_CLOEXEC, 0);
        if fd < 0 {
            return Err(CHANGED);
        }
        let fd = OwnedFd::from_raw_fd(fd);
        let mut request: libc::ifreq = std::mem::zeroed();
        for (slot, byte) in request.ifr_name.iter_mut().zip(name.bytes()) {
            *slot = byte as _;
        }
        request.ifr_ifru.ifru_data = std::ptr::addr_of_mut!(address).cast();
        if libc::ioctl(fd.as_raw_fd(), 0x8946 as _, &mut request) != 0 || address.size != 6 {
            return Err(CHANGED);
        }
    }
    Ok(address.bytes[..6].try_into().unwrap())
}

fn read_small(file: &mut File, limit: usize) -> Check<Vec<u8>> {
    let mut bytes = Vec::new();
    file.rewind().map_err(|_| FILES)?;
    file.take(limit as u64 + 1).read_to_end(&mut bytes).map_err(|_| FILES)?;
    if bytes.len() > limit { Err(FILES) } else { Ok(bytes) }
}

fn text(path: &Path) -> Check<String> {
    let mut file = OpenOptions::new().read(true).custom_flags(FLAGS).open(path).map_err(|_| CHANGED)?;
    String::from_utf8(read_small(&mut file, 128)?).map_err(|_| CHANGED)
}

fn number(file: &mut File, field: usize) -> Check<u8> {
    let bytes = read_small(file, 16)?;
    let n = std::str::from_utf8(&bytes).map_err(|_| CHANGED)?.trim().parse::<u8>().map_err(|_| CHANGED)?;
    if matches!((field, n), (0, 0..=3 | 8) | (1, 0..=2)) { Ok(n) } else { Err(CHANGED) }
}

fn tag(bytes: &[u8]) -> Id {
    Sha256::digest(bytes).into()
}

fn hex(id: &Id) -> String {
    use std::fmt::Write as _;
    id.iter().fold(String::with_capacity(64), |mut s, b| {
        let _ = write!(s, "{b:02x}");
        s
    })
}

fn file_stamp(meta: &fs::Metadata) -> (u64, u64, u64, i64, i64, u32) {
    (meta.dev(), meta.ino(), meta.len(), meta.mtime(), meta.mtime_nsec(), meta.mode())
}

struct Site {
    root: PathBuf,
    image: PathBuf,
    owner: u32,
    permanent: fn(&Path, &str) -> Check<[u8; 6]>,
}

impl Site {
    // No root, program or state file can be chosen by a helper request,
    // environment variable, device event or saved Undo record.
    fn system() -> Self {
        Self { root: "/".into(), image: "/proc/self/exe".into(), owner: 0, permanent: permanent_address }
    }

    fn device(&self, name: &str) -> Check<Device> {
        if !valid_name(name) {
            return Err(CHANGED);
        }
        let path = self.root.join("sys/class/net").join(name);
        let node = fs::metadata(&path).map_err(|_| CHANGED)?.ino();
        let index: u32 = text(&path.join("ifindex"))?.trim().parse().map_err(|_| CHANGED)?;
        if index == 0
            || text(&path.join("type"))?.trim() != "1"
            || text(&path.join("iflink"))?.trim() != index.to_string()
            || !path.join("device").is_dir()
            || path.join("master").try_exists().map_err(|_| CHANGED)?
        {
            return Err(CHANGED);
        }
        // A physical port may have become part of a bond, bridge or VLAN.
        for (i, entry) in fs::read_dir(&path).map_err(|_| CHANGED)?.enumerate() {
            if i >= 512 || entry.map_err(|_| CHANGED)?.file_name().as_encoded_bytes().starts_with(b"upper_") {
                return Err(CHANGED);
            }
        }
        let wifi = path.join("wireless").try_exists().map_err(|_| CHANGED)? || path.join("phy80211").try_exists().map_err(|_| CHANGED)?;
        let current = mac(text(&path.join("address"))?.trim())?;
        let permanent = (self.permanent)(&path, name)?;
        if permanent == [0; 6] || permanent[0] & 1 != 0 || fs::metadata(&path).map_err(|_| CHANGED)?.ino() != node {
            return Err(CHANGED);
        }
        Ok(Device { name: name.into(), index, node, wifi, permanent: tag(&permanent), current })
    }

    fn find(&self, id: &Id, wifi: bool) -> Check<Option<Device>> {
        self.find_instance(id, wifi, None)
    }

    fn find_instance(&self, id: &Id, wifi: bool, restoring: Option<u64>) -> Check<Option<Device>> {
        let mut found = None;
        for (i, entry) in fs::read_dir(self.root.join("sys/class/net")).map_err(|_| CHANGED)?.enumerate() {
            if i >= 512 {
                return Err(CHANGED);
            }
            let entry = entry.map_err(|_| CHANGED)?;
            let name = entry.file_name();
            let Some(dev) = name.to_str().and_then(|s| self.device(s).ok()).filter(|d| d.wifi == wifi) else {
                // A driver may temporarily stop reporting its permanent
                // address. Keep Undo while the instance we changed is
                // still present. Follow the sysfs link as in device().
                if let Some(node) = restoring {
                    match fs::metadata(entry.path()) {
                        Ok(m) if m.ino() != node => {}
                        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                        _ => return Err(CHANGED),
                    }
                }
                continue;
            };
            if dev.permanent == *id && found.replace(dev).is_some() {
                return Err(CHANGED);
            }
        }
        Ok(found)
    }

    fn confirmed(&self, problem: &Problem) -> Check<[Device; 2]> {
        if !problem.current || problem.address.is_none() || problem.issue != Issue::SelfConflict || problem.confidence != Confidence::Confirmed || problem.action != Some(Action::LimitArp) {
            return Err(CHANGED);
        }
        let (one, other) = (problem.local.as_ref().ok_or(CHANGED)?, problem.peer.as_ref().ok_or(CHANGED)?);
        if mac(problem.conflict_mac.as_deref().ok_or(CHANGED)?)? != mac(other.current_mac.as_deref().ok_or(CHANGED)?)? {
            return Err(CHANGED);
        }
        let check = |ep: &health::Endpoint| -> Check<Device> {
            let dev = self.device(&ep.interface)?;
            if dev.index != ep.ifindex
                || dev.wifi != (ep.adapter == Adapter::Wifi)
                || dev.current != mac(ep.current_mac.as_deref().ok_or(CHANGED)?)?
                || dev.permanent != tag(&mac(ep.permanent_mac.as_deref().ok_or(CHANGED)?)?)
                || ep.arp_ignore != Some(self.effective(&dev, 0)?)
                || ep.arp_announce != Some(self.effective(&dev, 1)?)
                || self.find(&dev.permanent, dev.wifi)?.as_ref() != Some(&dev)
            {
                return Err(CHANGED);
            }
            Ok(dev)
        };
        let pair = [check(one)?, check(other)?];
        if pair[0].permanent == pair[1].permanent || pair[0].index == pair[1].index || pair[0].current == pair[1].current {
            return Err(CHANGED);
        }
        Ok(pair)
    }

    fn confirm(&self, dev: &Device) -> Check<()> {
        if self.device(&dev.name)? == *dev { Ok(()) } else { Err(CHANGED) }
    }

    fn setting(&self, name: &str, field: usize, write: bool) -> Check<File> {
        OpenOptions::new().read(true).write(write).custom_flags(FLAGS).open(self.root.join("proc/sys/net/ipv4/conf").join(name).join(KEYS[field])).map_err(|_| CHANGED)
    }

    fn effective(&self, dev: &Device, field: usize) -> Check<u8> {
        Ok(number(&mut self.setting("all", field, false)?, field)?.max(number(&mut self.setting(&dev.name, field, false)?, field)?))
    }

    // Never follow an administrator's replacement of a hook directory.
    fn directory(&self, relative: &str, create: bool) -> Check<PathBuf> {
        let mut path = self.root.clone();
        for part in relative.split('/') {
            path.push(part);
            if create
                && let Err(e) = fs::create_dir(&path)
                && e.kind() != std::io::ErrorKind::AlreadyExists
            {
                return Err(FILES);
            }
            let m = path.symlink_metadata().map_err(|_| FILES)?;
            if !m.is_dir() || m.uid() != self.owner || m.mode() & 0o022 != 0 {
                return Err(FILES);
            }
        }
        Ok(path)
    }

    fn lock(&self) -> Check<File> {
        let dir = File::open(self.directory(RULES, false)?).map_err(|_| FILES)?;
        let end = Instant::now() + Duration::from_secs(2);
        loop {
            match dir.try_lock() {
                Ok(()) => return Ok(dir),
                Err(std::fs::TryLockError::WouldBlock) if Instant::now() < end => std::thread::sleep(Duration::from_millis(10)),
                _ => return Err(FILES),
            }
        }
    }

    fn owned(&self, path: &Path, mode: u32) -> Check<File> {
        let file = OpenOptions::new().read(true).custom_flags(FLAGS).open(path).map_err(|_| FILES)?;
        let m = file.metadata().map_err(|_| FILES)?;
        if !m.is_file() || m.uid() != self.owner || m.mode() & 0o7777 != mode || m.nlink() != 1 {
            return Err(FILES);
        }
        Ok(file)
    }

    fn policy(&self, receipt: &Undo) -> Check<PathBuf> {
        Ok(self.directory(RULES, false)?.join(format!("{RULE}{}.rules", hex(&receipt.generation))))
    }

    fn program(&self, receipt: &Undo) -> Check<PathBuf> {
        Ok(self.directory(PROGRAMS, false)?.join(format!("{PROGRAM}{}", hex(&receipt.generation))))
    }

    fn instance(&self, receipt: &Undo, slot: usize) -> Check<PathBuf> {
        Ok(self.directory("run", false)?.join(format!("{PROGRAM}{}-{slot}", hex(&receipt.generation))))
    }

    fn previous(&self, receipt: &Undo, slot: usize) -> Check<Option<Instance>> {
        let path = self.instance(receipt, slot)?;
        match path.symlink_metadata() {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            _ => {}
        }
        let bytes = read_small(&mut self.owned(&path, 0o600)?, LIMIT)?;
        let last: Instance = serde_json::from_slice(&bytes).map_err(|_| FILES)?;
        if last.generation != receipt.generation || serde_json::to_vec(&last).map_err(|_| FILES)? != bytes {
            return Err(FILES);
        }
        Ok(Some(last))
    }

    fn read_rule(&self, receipt: &Undo) -> Check<Rule> {
        let body = read_small(&mut self.owned(&self.policy(receipt)?, 0o644)?, LIMIT)?;
        let first = body.split(|&b| b == b'\n').next().ok_or(FILES)?;
        let rule: Rule = serde_json::from_slice(first.strip_prefix(LABEL.as_bytes()).ok_or(FILES)?).map_err(|_| FILES)?;
        if rule.receipt()? != *receipt || rule.contents(receipt)? != body {
            return Err(FILES);
        }
        Ok(rule)
    }

    fn installed(&self, receipt: &Undo, check_image: bool) -> Check<Rule> {
        let rule = self.read_rule(receipt)?;
        let program = self.program(receipt)?;
        let mut file = self.owned(&program, 0o755)?;
        let meta = file.metadata().map_err(|_| FILES)?;
        if meta.len() != rule.bytes || (meta.mtime(), meta.mtime_nsec()) != rule.modified || check_image && image_hash(&mut file, &mut std::io::sink())? != rule.image {
            return Err(FILES);
        }
        Ok(rule)
    }

    fn check_ownership(&self, pair: &[Device; 2], fields: &[Fields; 2]) -> Check<()> {
        for (i, entry) in fs::read_dir(self.directory(RULES, false)?).map_err(|_| FILES)?.enumerate() {
            if i >= 4096 {
                return Err(FILES);
            }
            let entry = entry.map_err(|_| FILES)?;
            let name = entry.file_name();
            let Some(key) = name.to_str().and_then(|s| s.strip_prefix(RULE)).and_then(|s| s.strip_suffix(".rules")) else { continue };
            let rule = self.read_rule(&receipt(key)?)?;
            // A second dock's rule can name Wi-Fi without owning either
            // setting. Undo of the first rule may already have freed Wi-Fi.
            let owned = pair.each_ref().map(|dev| rule.devices.iter().zip(rule.fields).any(|(&id, flags)| id == dev.permanent && flags.contains(&true)));
            if owned == [true; 2] || owned.into_iter().zip(fields).any(|(held, write)| held && write.contains(&true)) {
                return Err(MANUAL);
            }
        }
        Ok(())
    }
}

fn receipt(key: &str) -> Check<Undo> {
    if key.len() != 64 || !key.bytes().all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase()) {
        return Err(FILES);
    }
    let mut generation = [0; 32];
    for (i, b) in generation.iter_mut().enumerate() {
        *b = u8::from_str_radix(&key[i * 2..i * 2 + 2], 16).map_err(|_| FILES)?;
    }
    Ok(Undo { generation })
}

impl Rule {
    fn receipt(&self) -> Check<Undo> {
        Ok(Undo { generation: tag(&serde_json::to_vec(self).map_err(|_| FILES)?) })
    }

    fn contents(&self, receipt: &Undo) -> Check<Vec<u8>> {
        // Run after the distribution's per-interface sysctl rules. IFINDEX
        // survives a udev rename. The program checks the driver identity.
        let metadata = serde_json::to_string(self).map_err(|_| FILES)?;
        let token = hex(&receipt.generation);
        Ok(format!("{LABEL}{metadata}\nACTION==\"add|move\", SUBSYSTEM==\"net\", TEST==\"device\", ATTR{{type}}==\"1\", RUN+=\"/{PROGRAMS}/{PROGRAM}{token} --added $env{{IFINDEX}}\"\n").into_bytes())
    }
}

fn image_hash(file: &mut File, out: &mut dyn Write) -> Check<Id> {
    let size = file.metadata().map_err(|_| FILES)?.len();
    if size == 0 || size > 512 * 1024 * 1024 {
        return Err(FILES);
    }
    let mut hash = Sha256::new();
    let mut left = size;
    let mut buf = vec![0; 65536];
    while left > 0 {
        let take = left.min(buf.len() as u64) as usize;
        file.read_exact(&mut buf[..take]).map_err(|_| FILES)?;
        hash.update(&buf[..take]);
        out.write_all(&buf[..take]).map_err(|_| FILES)?;
        left -= take as u64;
    }
    Ok(hash.finalize().into())
}

// A per-device zero is indistinguishable from the kernel default in
// /proc. Look for explicit assignments, glob rules and exclusions too.
// An unreadable or unusually large policy needs manual review.
struct Manual(Vec<CString>);

impl Manual {
    fn read(site: &Site) -> Check<Self> {
        let mut paths = vec![site.root.join("etc/sysctl.conf")];
        // A file in a higher-priority sysctl.d directory replaces the
        // entire file of that name below it, even for a /dev/null mask.
        let mut names = std::collections::HashSet::new();
        for part in ["etc/sysctl.d", "run/sysctl.d", "usr/local/lib/sysctl.d", "usr/lib/sysctl.d", "lib/sysctl.d"] {
            let dir = site.root.join(part);
            let entries = match fs::read_dir(dir) {
                Ok(it) => it,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
                Err(_) => return Err(MANUAL),
            };
            for (i, entry) in entries.enumerate() {
                if i >= 4096 || paths.len() > 512 {
                    return Err(MANUAL);
                }
                let entry = entry.map_err(|_| MANUAL)?;
                let path = entry.path();
                if path.extension() == Some(OsStr::new("conf")) && names.insert(entry.file_name()) {
                    paths.push(path);
                }
            }
        }
        let mut patterns = Vec::new();
        let mut left = 2 << 20;
        for path in paths {
            if let Ok(link) = fs::read_link(&path) {
                let alias = path.starts_with(site.root.join("etc/sysctl.d")) && (link == Path::new("/etc/sysctl.conf") || link == Path::new("../sysctl.conf"));
                if link == Path::new("/dev/null") || alias {
                    continue;
                }
                return Err(MANUAL);
            }
            let mut file = match OpenOptions::new().read(true).custom_flags(FLAGS).open(&path) {
                Ok(file) => file,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound && path == site.root.join("etc/sysctl.conf") => continue,
                Err(_) => return Err(MANUAL),
            };
            if !file.metadata().map_err(|_| MANUAL)?.is_file() {
                return Err(MANUAL);
            }
            let bytes = read_small(&mut file, left.min(128 << 10)).map_err(|_| MANUAL)?;
            left -= bytes.len();
            for line in std::str::from_utf8(&bytes).map_err(|_| MANUAL)?.lines() {
                let Some(key) = line.trim().trim_start_matches('-').split(['=', ' ', '\t']).next() else { continue };
                if key.starts_with(['#', ';']) || !(key.contains("arp_") || key.contains(['*', '?', '['])) {
                    continue;
                }
                let key = if key.starts_with("net.") { key.replace('.', "/") } else { key.to_owned() };
                if key.len() > 256 || patterns.len() >= 1024 {
                    return Err(MANUAL);
                }
                patterns.push(CString::new(key).map_err(|_| MANUAL)?);
            }
        }
        Ok(Self(patterns))
    }

    fn covers(&self, dev: &Device, field: usize) -> bool {
        let key = CString::new(format!("net/ipv4/conf/{}/{}", dev.name, KEYS[field])).expect("a validated interface and field");
        self.0.iter().any(|pattern| {
            // SAFETY: both strings are NUL terminated and live for the call.
            unsafe { libc::fnmatch(pattern.as_ptr(), key.as_ptr(), libc::FNM_PATHNAME) == 0 }
        })
    }
}

struct Value {
    dev: Device,
    field: usize,
    before: u8,
    after: u8,
    // Keep the proc entry open. A dock reusing the name cannot turn this
    // file into a handle for the replacement.
    file: File,
    attempted: bool,
}

impl Value {
    fn set(&mut self, value: u8) -> Check<()> {
        self.file.rewind().map_err(|_| CHANGED)?;
        if self.file.write(&[b'0' + value, b'\n']).map_err(|_| CHANGED)? != 2 || number(&mut self.file, self.field)? != value {
            return Err(CHANGED);
        }
        Ok(())
    }
}

type Stamp = (u64, u64, u64, i64, i64, u32);

enum Edit {
    Created(PathBuf, Stamp),
    Parked(PathBuf, tempfile::TempPath),
}

// All callers hold the same folder lock. Verify ownership at each step
// too, since other programs do not have to take Doctor's lock.
#[derive(Default)]
struct Changes {
    values: Vec<Value>,
    files: Vec<Edit>,
}

fn stop(closed: &dyn Fn() -> bool) -> Check<()> {
    if closed() { Err(CANCELED) } else { Ok(()) }
}

fn stamp(path: &Path) -> Check<Stamp> {
    path.symlink_metadata().map(|m| file_stamp(&m)).map_err(|_| FILES)
}

impl Changes {
    fn publish(&mut self, path: &Path, draft: tempfile::NamedTempFile, mode: u32) -> Check<()> {
        draft.as_file().set_permissions(fs::Permissions::from_mode(mode)).map_err(|_| FILES)?;
        draft.as_file().sync_all().map_err(|_| FILES)?;
        let expected = stamp(draft.path())?;
        draft.persist_noclobber(path).map_err(|_| FILES)?;
        self.files.push(Edit::Created(path.into(), expected));
        Ok(())
    }

    fn write(&mut self, path: &Path, bytes: &[u8], mode: u32) -> Check<()> {
        let mut draft = tempfile::NamedTempFile::new_in(path.parent().ok_or(FILES)?).map_err(|_| FILES)?;
        draft.write_all(bytes).map_err(|_| FILES)?;
        self.publish(path, draft, mode)
    }

    fn park(&mut self, path: PathBuf, expected: Stamp) -> Check<()> {
        let backup = tempfile::NamedTempFile::new_in(path.parent().ok_or(FILES)?).map_err(|_| FILES)?.into_temp_path();
        fs::rename(&path, &backup).map_err(|_| FILES)?;
        let same = stamp(&backup) == Ok(expected);
        self.files.push(Edit::Parked(path, backup));
        if same { Ok(()) } else { Err(FILES) }
    }

    fn change(&mut self, site: &Site, closed: &dyn Fn() -> bool) -> Check<()> {
        for value in &mut self.values {
            stop(closed)?;
            // A new assignment may leave the live value at zero.
            if Manual::read(site)?.covers(&value.dev, value.field) {
                return Err(MANUAL);
            }
            site.confirm(&value.dev)?;
            if number(&mut value.file, value.field)? != value.before {
                return Err(CHANGED);
            }
            value.attempted = true;
            value.set(value.after)?;
            site.confirm(&value.dev)?;
        }
        stop(closed)?;
        let manual = Manual::read(site)?;
        for value in &mut self.values {
            if manual.covers(&value.dev, value.field) {
                return Err(MANUAL);
            }
            if number(&mut value.file, value.field)? != value.after {
                return Err(CHANGED);
            }
            site.confirm(&value.dev)?;
        }
        Ok(())
    }

    fn rollback(mut self, site: &Site) -> bool {
        let mut restored = true;
        let mut policy = None;
        for value in self.values.iter_mut().rev().filter(|v| v.attempted) {
            restored &= match number(&mut value.file, value.field) {
                // A later explicit assignment can claim the very same
                // number. Leave that setting alone, as Undo would.
                Ok(n) if n == value.after => match policy.get_or_insert_with(|| Manual::read(site)) {
                    Ok(manual) => manual.covers(&value.dev, value.field) || value.set(value.before).is_ok(),
                    Err(_) => false,
                },
                Ok(_) => true, // unchanged, or a newer edit
                Err(_) => false,
            };
        }
        for edit in self.files.into_iter().rev() {
            restored &= match edit {
                Edit::Created(path, expected) => stamp(&path) == Ok(expected) && fs::remove_file(path).is_ok(),
                Edit::Parked(path, backup) => {
                    if let Err(e) = backup.persist_noclobber(path) {
                        // A later edit owns the name now. Leave the earlier
                        // file beside it for the administrator.
                        let _ = e.path.keep();
                        false
                    } else {
                        true
                    }
                }
            }
        }
        restored
    }
}

fn transaction<T>(site: &Site, work: impl FnOnce(&mut Changes) -> Check<T>) -> Check<T> {
    let mut changes = Changes::default();
    match work(&mut changes) {
        Ok(value) => Ok(value),
        Err(why) => {
            if changes.rollback(site) {
                Err(why)
            } else {
                Err(ROLLBACK)
            }
        }
    }
}

impl Site {
    fn plan(&self, changes: &mut Changes, dev: &Device, allowed: Fields, manual: &Manual, initial: bool) -> Check<Fields> {
        let mut fields = [false; 2];
        for field in 0..2 {
            if !allowed[field] || self.effective(dev, field)? >= TARGET[field] {
                continue;
            }
            let mut file = self.setting(&dev.name, field, true)?;
            if number(&mut file, field)? != 0 || manual.covers(dev, field) {
                if initial {
                    return Err(MANUAL);
                }
                continue;
            }
            fields[field] = true;
            changes.values.push(Value { dev: dev.clone(), field, before: 0, after: TARGET[field], file, attempted: false });
        }
        self.confirm(dev)?;
        Ok(fields)
    }

    fn remember(&self, changes: &mut Changes, receipt: &Undo, slot: usize, dev: &Device, fields: Fields) -> Check<()> {
        let state = Instance { generation: receipt.generation, index: dev.index, node: dev.node, fields };
        let bytes = serde_json::to_vec(&state).map_err(|_| FILES)?;
        changes.write(&self.instance(receipt, slot)?, &bytes, 0o600)
    }

    fn repair(&self, problem: &Problem, closed: &dyn Fn() -> bool) -> Check<Undo> {
        stop(closed)?;
        let _lock = self.lock()?;
        let pair = self.confirmed(problem)?;
        let manual = Manual::read(self)?;
        transaction(self, |changes| {
            let mut fields = [[false; 2]; 2];
            for (slot, dev) in pair.iter().enumerate() {
                fields[slot] = self.plan(changes, dev, [true; 2], &manual, true)?;
            }
            self.check_ownership(&pair, &fields)?;
            if changes.values.is_empty() {
                return Err(CHANGED);
            }
            stop(closed)?;
            let mut draft = tempfile::NamedTempFile::new_in(self.directory(PROGRAMS, true)?).map_err(|_| FILES)?;
            let image = image_hash(&mut File::open(&self.image).map_err(|_| FILES)?, &mut draft)?;
            let mut nonce = [0; 16];
            getrandom::fill(&mut nonce).map_err(|_| FILES)?;
            let meta = draft.as_file().metadata().map_err(|_| FILES)?;
            let rule =
                Rule { nonce, devices: pair.each_ref().map(|d| d.permanent), wifi: pair.each_ref().map(|d| d.wifi), fields, image, bytes: meta.len(), modified: (meta.mtime(), meta.mtime_nsec()) };
            let receipt = rule.receipt()?;
            let program = self.program(&receipt)?;
            changes.publish(&program, draft, 0o755)?;
            for (slot, dev) in pair.iter().enumerate() {
                self.remember(changes, &receipt, slot, dev, fields[slot])?;
            }
            changes.change(self, closed)?;
            for dev in &pair {
                for (field, target) in TARGET.iter().enumerate() {
                    if self.effective(dev, field)? < *target {
                        return Err(CHANGED);
                    }
                }
                self.confirm(dev)?;
            }
            // Publish the rule last. No device event can act on a
            // partially installed repair.
            stop(closed)?;
            changes.write(&self.policy(&receipt)?, &rule.contents(&receipt)?, 0o644)?;
            self.installed(&receipt, true)?;
            stop(closed)?;
            Ok(receipt)
        })
    }

    fn reverse(&self, receipt: &Undo, closed: &dyn Fn() -> bool) -> Check<()> {
        stop(closed)?;
        let _lock = self.lock()?;
        let rule = self.installed(receipt, false)?;
        let manual = Manual::read(self)?;
        transaction(self, |changes| {
            let mut remove = vec![self.policy(receipt)?];
            remove.push(self.program(receipt)?);
            for slot in 0..2 {
                let Some(previous) = self.previous(receipt, slot)? else { continue };
                remove.push(self.instance(receipt, slot)?);
                if !previous.fields.contains(&true) {
                    continue;
                }
                let Some(dev) = self.find_instance(&rule.devices[slot], rule.wifi[slot], Some(previous.node))? else { continue };
                if previous.index != dev.index || previous.node != dev.node {
                    continue;
                }
                for (field, &target) in TARGET.iter().enumerate() {
                    if !rule.fields[slot][field] || !previous.fields[field] || manual.covers(&dev, field) {
                        continue;
                    }
                    let mut file = self.setting(&dev.name, field, true)?;
                    if number(&mut file, field)? == target {
                        changes.values.push(Value { dev: dev.clone(), field, before: target, after: 0, file, attempted: false });
                    }
                }
                self.confirm(&dev)?;
            }
            let files: Vec<_> = remove.into_iter().map(|path| Ok((stamp(&path)?, path))).collect::<Check<_>>()?;
            self.installed(receipt, true)?;
            for (expected, path) in files {
                stop(closed)?;
                changes.park(path, expected)?;
            }
            changes.change(self, closed)
        })
    }

    fn added(&self, receipt: &Undo, index: u32) -> Check<()> {
        let _lock = self.lock()?;
        let rule = self.installed(receipt, false)?;
        for slot in 0..2 {
            if !rule.fields[slot].contains(&true) {
                continue;
            }
            let Some(dev) = self.find(&rule.devices[slot], rule.wifi[slot])? else { continue };
            if dev.index != index {
                continue;
            }
            let path = self.instance(receipt, slot)?;
            let previous = self.previous(receipt, slot)?;
            if let Some(previous) = &previous
                && previous.index == dev.index
                && previous.node == dev.node
            {
                // These controls survive a link going down and up. Changing
                // one on the same device is a later administrator choice.
                return Ok(());
            }
            let manual = Manual::read(self)?;
            return transaction(self, |changes| {
                let fields = self.plan(changes, &dev, rule.fields[slot], &manual, false)?;
                if previous.is_some() {
                    let expected = stamp(&path)?;
                    if self.previous(receipt, slot)? != previous {
                        return Err(FILES);
                    }
                    changes.park(path, expected)?;
                }
                self.remember(changes, receipt, slot, &dev, fields)?;
                changes.change(self, &|| false)?;
                self.confirm(&dev)
            });
        }
        Ok(())
    }
}

/// The installed copy accepts only a kernel interface index from a
/// device event. It never runs Doctor's GUI or helper protocol.
pub fn dispatch() -> Option<i32> {
    let mut args = std::env::args_os();
    let invoked = args.next().map(PathBuf::from);
    let hook = invoked.as_deref().and_then(Path::file_name).is_some_and(|name| name.as_encoded_bytes().starts_with(PROGRAM.as_bytes()));
    let added = args.next().as_deref() == Some(OsStr::new("--added"));
    // argv can only suppress normal startup. It cannot authorize a write.
    let refused = (hook || added).then_some(1);
    let Ok(executable) = std::env::current_exe() else { return refused };
    if executable.parent() != Some(Path::new("/usr/local/libexec")) {
        return refused;
    }
    let Some(key) = executable.file_name().and_then(OsStr::to_str).and_then(|name| name.strip_prefix(PROGRAM)) else { return refused };
    let mut run = || -> Check<()> {
        administrator()?;
        let receipt = receipt(key)?;
        let index = args.next().and_then(|s| s.to_str()?.parse::<u32>().ok()).filter(|n| *n > 0).ok_or(CHANGED)?;
        if !added || args.next().is_some() {
            return Err(CHANGED);
        }
        let site = Site::system();
        let running = fs::metadata(&site.image).map_err(|_| FILES)?;
        if stamp(&site.program(&receipt)?)? != file_stamp(&running) {
            return Err(FILES);
        }
        site.added(&receipt, index)
    };
    Some(match run() {
        Ok(()) => 0,
        Err(why) => {
            eprintln!("Olo Doctor: {why}");
            1
        }
    })
}

fn administrator() -> Check<()> {
    if health::private_session() {
        return Err(FILES);
    }
    // SAFETY: geteuid reads the effective user ID without arguments.
    if unsafe { libc::geteuid() } == 0 { Ok(()) } else { Err(FILES) }
}

/// Only a current, reverified self-conflict can authorize a new rule.
pub fn apply(request: &Request, closed: &dyn Fn() -> bool) -> Result<Undo, String> {
    administrator()?;
    stop(closed)?;
    if request.action != Action::LimitArp {
        return Err(CHANGED.into());
    }
    let problem = health::recheck(request)?;
    if problem.id != request.id || problem.incident != request.incident {
        return Err(CHANGED.into());
    }
    Site::system().repair(&problem, closed).map_err(str::to_owned)
}

/// An unplugged adapter still has an undoable rule.
pub fn unchanged(record: &Undo) -> bool {
    !health::private_session() && Site::system().installed(record, false).is_ok()
}

/// Restore the unchanged values on the same hardware. Removing the
/// matching rule is enough for hardware that is no longer present.
pub fn undo(record: &Undo, closed: &dyn Fn() -> bool) -> Result<(), String> {
    administrator()?;
    Site::system().reverse(record, closed).map_err(str::to_owned)
}

#[cfg(test)]
mod tests;
