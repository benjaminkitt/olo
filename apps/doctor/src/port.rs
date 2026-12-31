//! Doctor must check the device the person approved, including after
//! waiting for authorization or for a reply from boltd.

use std::{
    fs::{self, File, Metadata, OpenOptions},
    io::{self, Write as _},
    os::unix::fs::{MetadataExt as _, OpenOptionsExt as _},
    path::{Path, PathBuf},
};

use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};

use crate::fix::Step;

type Node = (u64, u64);

fn node(meta: Metadata) -> Node {
    (meta.dev(), meta.ino())
}

fn changed() -> io::Error {
    io::Error::other("the device or its setting changed")
}

fn attribute(path: &Path) -> io::Result<String> {
    fs::read_to_string(path).map(|v| v.trim().to_owned())
}

fn optional(path: &Path) -> io::Result<Option<String>> {
    match attribute(path) {
        Ok(value) => Ok((!value.is_empty()).then_some(value)),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

/// Neither a USB port nor the PCI address of a controller identifies
/// one attachment. Even an identical replacement gets new sysfs nodes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Attachment {
    boot: Option<String>,
    device: Node,
    control: Node,
}

impl Attachment {
    fn read(root: &Path, device: &Path, control: &Path) -> io::Result<Self> {
        let boot = optional(&root.join("proc/sys/kernel/random/boot_id"))?;
        Ok(Self { boot, device: node(device.metadata()?), control: node(control.symlink_metadata()?) })
    }

    fn open(&self, path: &Path) -> io::Result<File> {
        let file = OpenOptions::new().write(true).custom_flags(libc::O_NOFOLLOW).open(path)?;
        if node(file.metadata()?) != self.control {
            return Err(changed());
        }
        Ok(file)
    }
}

fn dock(root: &Path, name: &str) -> io::Result<(PathBuf, String, Attachment)> {
    if Path::new(name).file_name().and_then(|v| v.to_str()) != Some(name) || name.ends_with("-0") || name.starts_with("domain") || name.contains(':') {
        return Err(changed());
    }
    let dir = root.join("sys/bus/thunderbolt/devices").join(name);
    let control = dir.join("authorized");
    let seen = Attachment::read(root, &dir, &control)?;
    let uid = optional(&dir.join("unique_id"))?.unwrap_or_default();
    if attribute(&control)? != "0" || Attachment::read(root, &dir, &control)? != seen {
        return Err(changed());
    }
    Ok((control, uid, seen))
}

pub(crate) fn waiting(root: &Path, device: String) -> io::Result<Step> {
    let (_, uid, seen) = dock(root, &device)?;
    Ok(Step::AllowThunderbolt { device, uid, seen: Some(seen) })
}

fn check_dock(root: &Path, device: &str, uid: &str, seen: &Option<Attachment>) -> io::Result<(PathBuf, Attachment)> {
    let (path, now, plug) = dock(root, device)?;
    if uid != now || seen.as_ref() != Some(&plug) {
        return Err(changed());
    }
    Ok((path, plug))
}

pub(crate) fn authorize(root: &Path, device: &str, uid: &str, seen: &Option<Attachment>, enroll: impl FnOnce(&str) -> Result<(), String>) -> io::Result<()> {
    let (path, plug) = check_dock(root, device, uid, seen)?;
    if !uid.is_empty() {
        match enroll(uid) {
            Ok(()) => return Ok(()),
            Err(why) => tracing::warn!("doctor: boltd didn't remember Thunderbolt device {device}: {why}"),
        }
    }
    // The dock could have been unplugged while boltd was deciding.
    let mut file = plug.open(&path)?;
    check_dock(root, device, uid, seen)?;
    file.write_all(b"1")
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
enum Hardware {
    Receiver { vendor: String, product: String, serial: Option<[u8; 32]> },
    Controller { slot: Node },
}

// The steps appear in reports as well as in the private Undo file.
fn receiver_serial(device: &Path) -> io::Result<Option<[u8; 32]>> {
    Ok(optional(&device.join("serial"))?.filter(|s| !s.chars().all(|c| matches!(c, '0' | '-' | ':' | ' '))).map(|s| Sha256::digest(s.as_bytes()).into()))
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Power {
    seen: Attachment,
    hardware: Hardware,
    before: String,
    restore: bool,
    #[serde(default)]
    follow: bool,
}

impl Power {
    pub(crate) fn read(root: &Path, path: &Path) -> io::Result<Self> {
        let control = root.join(path.strip_prefix("/").map_err(|_| changed())?);
        let device = control.parent().and_then(Path::parent).ok_or_else(changed)?;
        if !path.ends_with("power/control") || path.components().any(|p| p == std::path::Component::ParentDir) {
            return Err(changed());
        }
        let seen = Attachment::read(root, device, &control)?;
        let hardware = if path.starts_with("/sys/bus/usb/devices") {
            Hardware::Receiver { vendor: attribute(&device.join("idVendor"))?, product: attribute(&device.join("idProduct"))?, serial: receiver_serial(device)? }
        } else if path.starts_with("/sys/bus/pci/devices") {
            let slot =
                if device.file_name().and_then(|s| s.to_str()).and_then(|s| s.strip_prefix("usb")).is_some_and(|n| n.parse::<u32>().is_ok()) { device.parent().ok_or_else(changed)? } else { device };
            if attribute(&slot.join("vendor"))? != "0x8086" || attribute(&slot.join("device"))? != "0x5782" {
                return Err(changed());
            }
            Hardware::Controller { slot: node(slot.metadata()?) }
        } else {
            return Err(changed());
        };
        let before = attribute(&control)?;
        if !matches!(before.as_str(), "on" | "auto") || seen != Attachment::read(root, device, &control)? {
            return Err(changed());
        }
        Ok(Self { seen, hardware, before, restore: false, follow: false })
    }

    pub(crate) fn setting(&self) -> &str {
        &self.before
    }

    pub(crate) fn step(&self, path: PathBuf, value: &str) -> Step {
        Step::UsbPower { path, value: value.into(), check: Box::new(self.clone()) }
    }

    // Identical receivers sometimes report the same serial number.
    // Check for duplicates both when saving the change and on return.
    fn distinct_receiver(&self, root: &Path) -> io::Result<bool> {
        let Hardware::Receiver { vendor, product, serial: Some(serial) } = &self.hardware else { return Ok(false) };
        for entry in fs::read_dir(root.join("sys/bus/usb/devices"))? {
            let entry = entry?;
            if entry.file_name().as_encoded_bytes().contains(&b':') {
                continue;
            }
            let dir = entry.path();
            if node(dir.metadata()?) != self.seen.device
                && attribute(&dir.join("idVendor"))? == *vendor
                && attribute(&dir.join("idProduct"))? == *product
                && receiver_serial(&dir)?.as_ref() == Some(serial)
            {
                return Ok(false);
            }
        }
        Ok(true)
    }

    // A boot ends every previous sysfs attachment. Never let an
    // expired value prevent restoring an independently verified rule.
    fn expired(&self, root: &Path) -> bool {
        self.restore && !self.follow && self.seen.boot.as_ref().is_some_and(|boot| optional(&root.join("proc/sys/kernel/random/boot_id")).is_ok_and(|now| now.is_some_and(|id| id != *boot)))
    }

    fn check(&self, root: &Path, path: &Path, value: &str) -> io::Result<Self> {
        let now = Self::read(root, path)?;
        if !matches!(value, "on" | "auto") || self.hardware != now.hardware || (self.before != now.before && value != now.before) {
            return Err(changed());
        }
        if self.seen != now.seen && !(self.restore && self.follow && now.distinct_receiver(root)?) {
            return Err(changed());
        }
        Ok(now)
    }

    /// Return the exact inverse only when this operation changed a setting.
    pub(crate) fn apply(&self, root: &Path, path: &Path, value: &str) -> io::Result<Option<Step>> {
        let now = self.check(root, path, value)?;
        if now.before == value {
            return Ok(None);
        }
        let follow = now.distinct_receiver(root).unwrap_or(false);
        let mut file = now.seen.open(&root.join(path.strip_prefix("/").map_err(|_| changed())?))?;
        if self.check(root, path, value)? != now {
            return Err(changed());
        }
        if file.write(value.as_bytes())? != value.len() {
            return Err(io::Error::other("incomplete power setting"));
        }
        let mut inverse = now;
        let before = std::mem::replace(&mut inverse.before, value.into());
        inverse.restore = true;
        inverse.follow = follow;
        Ok(Some(inverse.step(path.to_owned(), &before)))
    }
}

/// Preflight the whole repair. A stale last port must not install or
/// remove a rule, or allow the first of a pair of docks.
pub(crate) fn ready(root: &Path, step: &Step) -> bool {
    match step {
        Step::UsbPower { path, value, check } => check.check(root, path, value).is_ok(),
        Step::AllowThunderbolt { device, uid, seen } => check_dock(root, device, uid, seen).is_ok(),
        _ => check_write(root, step).is_ok(),
    }
}

pub(crate) fn check_write(root: &Path, step: &Step) -> io::Result<()> {
    if let Step::WriteSysfs { path, .. } = step
        && path.ends_with("power/control")
    {
        if path.starts_with("/sys/bus/usb/devices") {
            return Err(changed());
        }
        // Older windows could send a raw PCI controller write without
        // a hub. Only graphics cards still use raw PCI power steps.
        if let Ok(part) = path.strip_prefix("/sys/bus/pci/devices") {
            let slot = part.parent().and_then(Path::parent).ok_or_else(changed)?;
            if slot.components().count() != 1 {
                return Err(changed());
            }
            let class = attribute(&root.join("sys/bus/pci/devices").join(slot).join("class"))?;
            if !u32::from_str_radix(class.trim_start_matches("0x"), 16).is_ok_and(|v| v >> 16 == 0x03) {
                return Err(changed());
            }
        }
    }
    if rule_target(step).is_some_and(|path| !rule_ready(root, path, step)) {
        return Err(changed());
    }
    Ok(())
}

fn rule_target(step: &Step) -> Option<&Path> {
    match step {
        Step::RemoveFile { path } | Step::WriteFile { path, .. } | Step::CopyFile { to: path, .. } => Some(path),
        _ => None,
    }
}

const INPUT: &str = "/etc/udev/rules.d/95-olo-input.rules";
const OLD_INPUT: &str = "/etc/udev/rules.d/71-olo-input.rules";
const THUNDERBOLT: &str = "/etc/udev/rules.d/75-olo-thunderbolt-usb.rules";

fn rule_ready(root: &Path, path: &Path, step: &Step) -> bool {
    let expected = match path.to_str() {
        Some(INPUT) => crate::checks::INPUT_RULE,
        Some(THUNDERBOLT) => crate::checks::THUNDERBOLT_USB_RULE,
        Some(name) if name.strip_prefix('/') == Some(crate::checks::NVIDIA_CONSOLE_PATH) => {
            if let Step::WriteFile { content, mode, .. } = step
                && content == crate::checks::NVIDIA_CONSOLE
            {
                return *mode == 0o644 && crate::checks::can_set_nvidia_console(root);
            }
            // Older Undo records can restore a file or remove the option.
            // Both require the exact file Doctor installed.
            crate::checks::NVIDIA_CONSOLE
        }
        Some(OLD_INPUT) => {
            let old = root.join(&OLD_INPUT[1..]);
            // Doctor removed this file during migration. A later file at
            // the same location belongs to whoever created it.
            if !matches!(step, Step::RemoveFile { .. }) {
                return old.symlink_metadata().is_err_and(|e| e.kind() == io::ErrorKind::NotFound);
            }
            // Only the old Olo rule, with no additional instructions.
            return old.symlink_metadata().is_ok_and(|m| m.is_file())
                && fs::read_to_string(old).is_ok_and(|text| text.lines().filter(|s| !s.is_empty() && !s.starts_with('#')).eq(crate::checks::INPUT_RULE.lines().next_back()));
        }
        _ => return true,
    };
    let path = root.join(path.strip_prefix("/").unwrap());
    match path.symlink_metadata() {
        Ok(m) => m.is_file() && m.mode() & 0o7777 == 0o644 && fs::read_to_string(path).is_ok_and(|s| s == expected),
        Err(e) => e.kind() == io::ErrorKind::NotFound && matches!(step, Step::WriteFile { content, .. } if content == expected),
    }
}

fn input(id: &str) -> bool {
    id == "rule:input" || id.starts_with("rule:input:saved:") || id.starts_with("autosuspend:")
}

pub(crate) fn controller_history(id: &str, undo: &[Step]) -> bool {
    id.starts_with("usb2:thunderbolt5:") && power_history(id, undo)
}

pub(crate) fn power_history(id: &str, undo: &[Step]) -> bool {
    undo.iter().any(|s| {
        matches!(s, Step::UsbPower { .. })
            || legacy(id, s)
            || match rule_target(s).and_then(Path::to_str) {
                Some(INPUT | OLD_INPUT) => input(id),
                Some(THUNDERBOLT) => id.starts_with("usb2:thunderbolt5:"),
                _ => false,
            }
    })
}

fn legacy(id: &str, step: &Step) -> bool {
    matches!(step, Step::WriteSysfs { path, .. } if path.ends_with("power/control")
        && ((input(id) && path.starts_with("/sys/bus/usb/devices"))
            || (id.starts_with("usb2:thunderbolt5:") && path.starts_with("/sys/bus/pci/devices"))))
}

/// Keep the receipt intact. Old records named only a bus address. They
/// can still restore the persistent rule without writing a temporary
/// value to an unverified port. Newly recorded steps wait for the device.
pub(crate) fn undo_steps(root: &Path, id: &str, undo: &[Step]) -> Option<Vec<Step>> {
    let mut steps = Vec::new();
    for step in undo {
        if legacy(id, step) || matches!(step, Step::UsbPower { check, .. } if check.expired(root)) {
            continue;
        }
        if !ready(root, step) {
            return None;
        }
        steps.push(step.clone());
    }
    (!steps.is_empty()).then_some(steps)
}

#[cfg(test)]
mod tests;
