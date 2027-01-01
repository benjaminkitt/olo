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
        || d.behind_portal()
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

// A dock can inherit the name and profile of an unplugged adapter. The
// kernel index in a route message identifies the link within this boot.
pub(super) fn journal(snapshot: &Snapshot<'_>) -> Vec<u64> {
    const CHANGE_US: u64 = 5_000_000;
    let d = snapshot.link;
    let inputs = snapshot.inputs;
    let Some(id) = &d.uuid else { return Vec::new() };
    if snapshot.local.ifindex == 0 || !expected_v4(&d.v4) || !inputs.order.first().is_some_and(|s| s.kind() == d.device.kind) {
        return Vec::new();
    }
    // A missing default can leave Gateway empty. A single DHCP router
    // still identifies it when the gateway property was readable.
    let f = &d.v4;
    if !f.gateway_known || f.multiple_lease_routers {
        return Vec::new();
    }
    let Some(router) = f.gateway.as_deref().or(f.lease_router.as_deref()).and_then(address) else { return Vec::new() };
    let preferred = f.metric.or_else(|| f.route_metric.and_then(|v| u32::try_from(v).ok()));
    let events: Vec<_> = inputs.history.events.iter().filter(|e| e.interface == d.device.interface && e.monotonic_us <= inputs.now && inputs.now - e.monotonic_us <= DAY_US).collect();
    let mut activating = false;
    let mut active = false;
    let mut losses = HashMap::<u32, Vec<&Event>>::new();
    for (i, &event) in events.iter().enumerate() {
        if event.profile.as_ref().is_some_and(|other| other != id) {
            active = false;
            activating = false;
            continue;
        }
        match event.kind {
            EventKind::Activating => {
                activating = event.profile.is_some();
                active = false;
            }
            EventKind::Activated => {
                active = activating || event.profile.is_some();
                activating = false;
            }
            EventKind::Disconnected => {
                activating = false;
                active = false;
            }
            EventKind::DefaultRoute { ifindex, gateway, metric, removed: true } if active && ifindex == snapshot.local.ifindex && gateway == router && preferred.is_none_or(|m| m == metric) => {
                // Service Order can replace a route in either order. Only
                // pair adjacent changes of metric on this link and gateway.
                let replaced = [events[..i].last(), events.get(i + 1)].into_iter().flatten().any(|e| {
                    e.monotonic_us.abs_diff(event.monotonic_us) < CHANGE_US
                        && e.profile.as_ref().is_none_or(|other| other == id)
                        && matches!(e.kind, EventKind::DefaultRoute { ifindex: index, gateway: via, metric: next, removed: false } if index == ifindex && via == gateway && next != metric)
                });
                // A loss immediately after activation is still relevant.
                // Ignore withdrawals that precede teardown instead.
                let teardown = events[i + 1..]
                    .iter()
                    .any(|e| e.monotonic_us >= event.monotonic_us && e.monotonic_us - event.monotonic_us < CHANGE_US && matches!(e.kind, EventKind::Disconnected | EventKind::Activating));
                if replaced || teardown {
                    continue;
                }
                let group = losses.entry(metric).or_default();
                if group.last().is_none_or(|e| event.monotonic_us.saturating_sub(e.monotonic_us) > CHANGE_US) {
                    group.push(event);
                }
            }
            _ => {}
        }
    }
    // With an automatic metric a missing route can leave its priority
    // unknown. Never combine withdrawals of different priorities.
    let best = losses.into_iter().max_by_key(|(metric, g)| (g.len() >= 2, g.last().map(|e| e.monotonic_us), std::cmp::Reverse(*metric)));
    let Some((_, group)) = best else { return Vec::new() };
    group.iter().skip(group.len().saturating_sub(6)).map(|e| e.at_ms).collect()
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
