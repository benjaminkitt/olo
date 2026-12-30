//! Some NetworkManager log levels omit route changes altogether. Remember
//! the losses Olo sees between two good routes on the same activation.
//! These observations can explain a pattern. They cannot authorize a fix.

use super::*;
use std::{
    collections::HashMap,
    fs::File,
    io::{Read, Write},
    os::unix::fs::OpenOptionsExt,
    path::PathBuf,
    time::{SystemTime, UNIX_EPOCH},
};

const DAY_US: u64 = 24 * 60 * MINUTE_US;
const MAX: usize = 48;

#[derive(Serialize, Deserialize)]
pub(super) struct Loss {
    key: String,
    at_ms: u64,
    start_us: u64,
    end_us: u64,
}

#[derive(Default)]
pub(in crate::network) struct Watch {
    // Some only while a previously observed default route is missing.
    active: HashMap<String, Option<Loss>>,
}

fn key(d: &ObservedDevice, inputs: &Readings) -> Option<String> {
    if inputs.boot.is_empty()
        || !profile_ok(d)
        || !dhcp(d)
        || !expected_v4(&d.v4)
        || !inputs.order.first().is_some_and(|s| s.kind() == d.device.kind)
        || [d.v4.connectivity, d.v6.connectivity].contains(&Some(2))
        || !assigned(&d.v4, address(d.v4.lease_address.as_deref()?)?)
    {
        return None;
    }
    let permanent = d.permanent_mac.as_deref()?;
    mac(permanent)?;
    let uuid = d.uuid.as_deref().filter(|s| !s.is_empty())?;
    Some(fingerprint(&[&inputs.boot, uuid, &permanent.to_ascii_lowercase()]))
}

fn location() -> Option<PathBuf> {
    if let Some(root) = evidence::fixture() {
        return Some(root.join("run/olo-nm-test/route-losses"));
    }
    // Privileged rechecks read system evidence only. A private desktop
    // cannot contribute observations to the user's desktop.
    // SAFETY: geteuid has no arguments or memory requirements.
    if private_session() || unsafe { libc::geteuid() } == 0 {
        return None;
    }
    let runtime = PathBuf::from(std::env::var_os("XDG_RUNTIME_DIR")?);
    runtime.is_absolute().then(|| olo_xdg::state_runtime_dir().join("network-route-losses"))
}

fn recent(path: &Path, now: u64, wall: u64) -> Vec<Loss> {
    let Some(file) = evidence::file(path) else { return Vec::new() };
    let mut bytes = Vec::new();
    if file.take(16385).read_to_end(&mut bytes).is_err() || bytes.len() > 16384 {
        return Vec::new();
    }
    let Ok(mut entries) = serde_json::from_slice::<Vec<Loss>>(&bytes) else { return Vec::new() };
    entries
        .retain(|e| valid_id(&e.key) && e.start_us > 0 && e.start_us <= e.end_us && e.end_us <= now && now - e.start_us <= DAY_US && e.at_ms > 0 && e.at_ms <= wall && wall - e.at_ms <= DAY_US / 1000);
    entries.truncate(MAX);
    entries
}

fn save(path: &Path, now: u64, wall: u64, finished: Vec<Loss>) -> Option<Vec<Loss>> {
    // Deskbar and Remote Desktop can see the same transition. Merge
    // overlapping intervals under a short lock, never block a reader.
    let guard = File::options().write(true).create(true).mode(0o600).custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_NOCTTY).open(path.with_extension("lock")).ok()?;
    if !guard.metadata().ok()?.is_file() {
        return None;
    }
    guard.try_lock().ok()?;
    let mut entries = recent(path, now, wall);
    for loss in finished {
        if !entries.iter().any(|e| e.key == loss.key && e.start_us <= loss.end_us && loss.start_us <= e.end_us) {
            entries.push(loss);
        }
    }
    entries.sort_by_key(|e| std::cmp::Reverse(e.start_us));
    entries.truncate(MAX);
    let mut out = tempfile::NamedTempFile::new_in(path.parent()?).ok()?;
    out.write_all(&serde_json::to_vec(&entries).ok()?).ok()?;
    out.persist(path).ok()?;
    Some(entries)
}

impl Watch {
    pub(super) fn read(&mut self, scan: &Observation, inputs: &Readings) -> Vec<Loss> {
        let mut previous = std::mem::take(&mut self.active);
        if scan.complex || inputs.now == 0 {
            return Vec::new();
        }
        let Some(owner) = scan.owner.as_deref() else { return Vec::new() };
        let Some(path) = location() else { return Vec::new() };
        let Ok(age) = SystemTime::now().duration_since(UNIX_EPOCH) else { return Vec::new() };
        let wall = age.as_millis() as u64;
        let mut completed = Vec::new();
        for d in &scan.devices {
            let Some(key) = key(d, inputs) else { continue };
            let Some(default) = d.v4.default else { continue };
            let token = fingerprint(&[
                &key,
                owner,
                &d.device.path,
                d.active.as_deref().unwrap_or_default(),
                d.current_mac.as_deref().unwrap_or_default(),
                d.v4.lease_address.as_deref().unwrap_or_default(),
                d.v4.lease_router.as_deref().unwrap_or_default(),
                &format!("{:?}", d.v4.route_metric),
            ]);
            let before = previous.remove(&token);
            if default {
                if let Some(Some(mut lost)) = before
                    && inputs.now.saturating_sub(lost.start_us) <= DAY_US
                {
                    lost.end_us = inputs.now;
                    completed.push(lost);
                }
                if scan.primary_device.as_deref() == Some(&d.device.path) {
                    self.active.insert(token, None);
                }
            } else if let Some(pending) = before {
                self.active.insert(token, Some(pending.unwrap_or(Loss { key, at_ms: wall, start_us: inputs.now, end_us: inputs.now })));
            }
        }
        if !completed.is_empty()
            && let Some(entries) = save(&path, inputs.now, wall, completed)
        {
            return entries;
        }
        recent(&path, inputs.now, wall)
    }
}

pub(super) fn merge(snapshot: &Snapshot<'_>, times: &mut Vec<u64>) -> bool {
    let entries = &snapshot.inputs.losses;
    if entries.is_empty() {
        return false;
    }
    let Some(key) = key(snapshot.link, snapshot.inputs) else { return false };
    // Allow a journal line and a D-Bus signal to describe the same
    // transition. Distinct observed recoveries stay distinct.
    let journal = times.len();
    for event in entries.iter().filter(|e| e.key == key) {
        if !times[..journal].iter().any(|t| t.abs_diff(event.at_ms) <= 5_000) {
            times.push(event.at_ms);
        }
    }
    if times.len() == journal {
        return false;
    }
    times.sort_unstable();
    times.drain(..times.len().saturating_sub(6));
    true
}
