//! Doctor and the healer share one reset at a time. A name can point to a
//! different adapter by the time a queued request or a bind retry runs.

use std::{
    fs::{self, File, Metadata, OpenOptions, TryLockError},
    io::{self, Write as _},
    os::unix::fs::{MetadataExt as _, OpenOptionsExt as _},
    path::{Path, PathBuf},
};

use serde::{Deserialize, Serialize};

type Node = (u64, u64);

fn node(meta: Metadata) -> Node {
    (meta.dev(), meta.ino())
}

fn changed() -> io::Error {
    io::Error::other("the device or its driver changed")
}

// The bus directory is the same inode for both programs and survives
// hotplug. A shared read excludes a transient unbind from new findings.
fn lock(sys: &Path, exclusive: bool) -> io::Result<File> {
    let dir = File::open(sys.join("bus"))?;
    match if exclusive { dir.try_lock() } else { dir.try_lock_shared() } {
        Ok(()) => Ok(dir),
        Err(TryLockError::WouldBlock) => Err(io::Error::new(io::ErrorKind::WouldBlock, "another device reset is in progress")),
        Err(TryLockError::Error(e)) => Err(e),
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Adapter {
    Bluetooth(String),
    Wifi(String),
    UnboundPci(String),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Target {
    adapter: Adapter,
    device: PathBuf,
    driver: PathBuf,
    device_node: Node,
    driver_node: Node,
    binding: Option<Node>,
}

fn binding(device: &Path) -> io::Result<Option<Node>> {
    match fs::symlink_metadata(device.join("driver")) {
        Ok(link) if link.is_symlink() => Ok(Some(node(link))),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        _ => Err(changed()),
    }
}

fn component(name: &str) -> io::Result<&str> {
    Path::new(name).file_name().and_then(|s| s.to_str()).filter(|s| *s == name).ok_or_else(changed)
}

impl Target {
    pub fn observe(sys: &Path, adapter: Adapter) -> io::Result<Self> {
        let _read = lock(sys, false)?;
        Self::read(sys, adapter)
    }

    fn read(sys: &Path, adapter: Adapter) -> io::Result<Self> {
        let path = match &adapter {
            Adapter::Bluetooth(hci) => sys.join("class/bluetooth").join(component(hci)?).join("device"),
            Adapter::Wifi(name) => sys.join("class/net").join(component(name)?).join("device"),
            Adapter::UnboundPci(addr) => sys.join("bus/pci/devices").join(component(addr)?),
        };
        let device = path.canonicalize()?;
        let device_node = node(fs::metadata(&device)?);
        let link = binding(&device)?;
        let driver = match &adapter {
            Adapter::UnboundPci(_) => {
                // Only Intel PCI Bluetooth has a known recovery driver.
                let hex = |name: &str| fs::read_to_string(device.join(name)).ok().and_then(|v| u32::from_str_radix(v.trim().trim_start_matches("0x"), 16).ok());
                if link.is_some() || hex("vendor") != Some(0x8086) || hex("class").map(|v| v >> 8) != Some(0x0d11) {
                    return Err(changed());
                }
                sys.join("bus/pci/drivers/btintel_pcie").canonicalize()?
            }
            _ if link.is_some() => device.join("driver").canonicalize()?,
            _ => return Err(changed()),
        };
        let driver_node = node(fs::metadata(&driver)?);
        if path.canonicalize()? != device || node(fs::metadata(&device)?) != device_node || binding(&device)? != link {
            return Err(changed());
        }
        Ok(Self { adapter, device, driver, device_node, driver_node, binding: link })
    }

    pub fn adapter(&self) -> &Adapter {
        &self.adapter
    }

    pub fn device(&self) -> &Path {
        &self.device
    }

    pub fn id(&self) -> &str {
        self.device.file_name().and_then(|s| s.to_str()).unwrap_or_default()
    }

    pub fn driver(&self) -> &str {
        self.driver.file_name().and_then(|s| s.to_str()).unwrap_or_default()
    }

    pub fn was_bound(&self) -> bool {
        self.binding.is_some()
    }

    pub fn same_hardware(&self, other: &Self) -> bool {
        self.device_node == other.device_node && self.driver_node == other.driver_node
    }

    pub fn begin(&self, sys: &Path) -> io::Result<Reset<'_>> {
        let lock = lock(sys, true)?;
        // Resolve from the class or bus again. Never open a control from
        // paths in a helper request until the whole observation matches.
        let check = || {
            if self.id().is_empty() || Self::read(sys, self.adapter.clone())? != *self {
                return Err(changed());
            }
            Ok(())
        };
        check()?;
        let reset = Reset { target: self, _lock: lock, device: File::open(&self.device)?, driver: File::open(&self.driver)? };
        if node(reset.device.metadata()?) != self.device_node || node(reset.driver.metadata()?) != self.driver_node {
            return Err(changed());
        }
        if self.was_bound() {
            let file = control(&self.driver, "unbind")?;
            check()?;
            send(file, self.id())?;
        }
        Ok(reset)
    }
}

fn control(dir: &Path, name: &str) -> io::Result<File> {
    OpenOptions::new().write(true).custom_flags(libc::O_NOFOLLOW).open(dir.join(name))
}

fn send(mut file: File, value: &str) -> io::Result<()> {
    // A second write of a suffix would be a separate sysfs request.
    if file.write(value.as_bytes())? != value.len() {
        return Err(io::Error::new(io::ErrorKind::WriteZero, "incomplete driver request"));
    }
    Ok(())
}

pub struct Reset<'a> {
    target: &'a Target,
    _lock: File,
    device: File,
    driver: File,
}

impl Reset<'_> {
    fn unbound(&self) -> io::Result<()> {
        let t = self.target;
        if node(fs::metadata(&t.driver)?) != t.driver_node || node(fs::metadata(&t.device)?) != t.device_node || binding(&t.device)?.is_some() {
            return Err(changed());
        }
        Ok(())
    }

    /// A failed optional PCI reset need not prevent a bind. A stale
    /// observation must stop the whole operation.
    pub fn reset_if_available(&self, failed: impl FnOnce(io::Error)) -> io::Result<()> {
        self.unbound()?;
        let file = control(&self.target.device, "reset");
        self.unbound()?;
        match file {
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            file => {
                if let Err(e) = file.and_then(|f| send(f, "1")) {
                    failed(e);
                }
            }
        }
        Ok(())
    }

    pub fn bind(&self) -> io::Result<()> {
        self.unbound()?;
        let file = control(&self.target.driver, "bind")?;
        self.unbound()?;
        send(file, self.target.id())
    }
}
