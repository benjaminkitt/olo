use std::collections::{HashMap, HashSet};

use drm::control::{Device as ControlDevice, connector};

/// Responsible for tracking connected/disconnected events.
///
/// ### Example
/// ```no_run
/// # mod helpers { include!("../docs/doctest_helpers.rs"); };
/// # let drm_device: helpers::FakeDevice = todo!();
/// use smithay_drm_extras::drm_scanner::{ConnectorScanner, ConnectorScanEvent};
///
/// let mut scanner = ConnectorScanner::new();
///
/// for event in scanner.scan(&drm_device).expect("failed to scan connectors") {
///     match event {
///         ConnectorScanEvent::Connected(conn) => {},
///         ConnectorScanEvent::Disconnected(conn) => {},
///         ConnectorScanEvent::Changed(conn) => {},
///     }
/// }
#[derive(Debug, Default)]
pub struct ConnectorScanner {
    connectors: HashMap<connector::Handle, connector::Info>,
}

impl ConnectorScanner {
    /// Create new [`ConnectorScanner`]
    pub fn new() -> Self {
        Default::default()
    }

    /// Should be called on every device changed event
    pub fn scan(&mut self, drm: &impl ControlDevice) -> std::io::Result<ConnectorScanResult> {
        let scan = self.probe(drm, |_| false)?;
        Ok(ConnectorScanResult { connected: scan.connected, disconnected: scan.disconnected, changed: scan.changed })
    }

    pub(super) fn probe(&mut self, drm: &impl ControlDevice, waiting: impl Fn(connector::Handle) -> bool) -> std::io::Result<Changes<connector::Info>> {
        let res_handles = drm.resource_handles()?;
        Ok(probe(&mut self.connectors, res_handles.connectors(), |handle| drm.get_connector(handle, true).ok(), connector::Info::state, |old, new| old.modes() == new.modes(), waiting))
    }

    /// Get map of all connectors, connected and disconnected ones.
    pub fn connectors(&self) -> &HashMap<connector::Handle, connector::Info> {
        &self.connectors
    }
}

pub(super) struct Changes<C> {
    pub(super) connected: Vec<C>,
    pub(super) disconnected: Vec<C>,
    pub(super) changed: Vec<C>,
    waiting: Vec<(connector::Handle, C)>,
}

impl<C> Changes<C> {
    // A sibling's removal can free a CRTC even when this display's
    // modes stayed the same. A real mode change already has an event.
    pub(super) fn newly_assigned(&mut self, assigned: impl Fn(connector::Handle) -> bool) {
        self.changed.extend(self.waiting.drain(..).filter_map(|(handle, conn)| assigned(handle).then_some(conn)));
    }
}

// Keep failed reads distinct from vanished connectors. The former are
// still in the device's list and may answer on the next scan.
fn probe<C: Clone>(
    known: &mut HashMap<connector::Handle, C>,
    handles: &[connector::Handle],
    mut read: impl FnMut(connector::Handle) -> Option<C>,
    state: impl Fn(&C) -> connector::State,
    same_modes: impl Fn(&C, &C) -> bool,
    waiting: impl Fn(connector::Handle) -> bool,
) -> Changes<C> {
    use connector::State;
    let mut changes = Changes { connected: Vec::new(), disconnected: Vec::new(), changed: Vec::new(), waiting: Vec::new() };
    for &handle in handles {
        let Some(conn) = read(handle).or_else(|| known.get(&handle).cloned()) else { continue };
        let old = known.insert(handle, conn.clone()).filter(|old| state(old) == State::Connected);
        match (old, state(&conn)) {
            // The mapper frees the old CRTC as soon as the kernel
            // reports Unknown. Remove its output before reusing it.
            (Some(_), State::Disconnected | State::Unknown) => changes.disconnected.push(conn),
            (Some(old), State::Connected) => {
                // A later scan can replace the kernel's fallback modes
                // with the monitor's own once its EDID arrives.
                if !same_modes(&old, &conn) {
                    changes.changed.push(conn);
                } else if waiting(handle) {
                    changes.waiting.push((handle, conn));
                }
            }
            (_, State::Connected) => changes.connected.push(conn),
            _ => {}
        }
    }

    let present: HashSet<_> = handles.iter().copied().collect();
    known.retain(|handle, conn| {
        if present.contains(handle) {
            return true;
        }
        if state(conn) == State::Connected {
            changes.disconnected.push(conn.clone());
        }
        false
    });
    changes
}

#[cfg(test)]
mod tests {
    use super::*;
    use drm::control::{
        connector::State::{Connected, Disconnected, Unknown},
        from_u32,
    };

    #[test]
    fn an_unknown_connector_releases_its_display_once() {
        let handle = from_u32(1).unwrap();
        for gone in [false, true] {
            let mut known = HashMap::new();
            let mut scan = |handles: &[connector::Handle], reply| probe(&mut known, handles, |_| reply, |s| *s, |_, _| true, |_| false);
            assert_eq!(scan(&[handle], Some(Connected)).connected, [Connected]);
            assert!(scan(&[handle], None).disconnected.is_empty());
            assert_eq!(scan(&[handle], Some(Unknown)).disconnected.len(), 1);
            let removal = if gone { scan(&[], None) } else { scan(&[handle], Some(Disconnected)) };
            assert!(removal.disconnected.is_empty());
            assert_eq!(scan(&[handle], Some(Connected)).connected, [Connected]);
        }
    }

    #[test]
    fn a_sibling_can_take_a_freed_crtc_without_changing_modes() {
        let [left, right] = [1, 2].map(|id| from_u32(id).unwrap());
        let mut known = HashMap::from([(left, (Connected, 1)), (right, (Connected, 2))]);
        for (released, mode) in [(false, 2), (true, 2), (true, 3)] {
            let mut changes = probe(
                &mut known,
                &[left, right],
                |handle| Some(if handle == left { (if released { Disconnected } else { Connected }, 1) } else { (Connected, mode) }),
                |conn| conn.0,
                |old, new| old.1 == new.1,
                |handle| handle == right,
            );
            changes.newly_assigned(|handle| handle == right && released);
            if released {
                assert_eq!(changes.changed, [(Connected, mode)]);
            } else {
                assert!(changes.changed.is_empty());
            }
        }
    }
}

/// Result of [`ConnectorScanner::scan`]
///
/// You can use `added` and `removed` fields of this result manually,
/// or you can just iterate (using [`IntoIterator`] or [`ConnectorScanResult::iter`])
/// over this result to get [`ConnectorScanEvent`].
#[derive(Debug, Default, Clone)]
pub struct ConnectorScanResult {
    /// Connectors that got plugged in since last scan
    pub connected: Vec<connector::Info>,
    /// Connectors that got unplugged since last scan
    pub disconnected: Vec<connector::Info>,
    /// Connectors whose mode list changed while staying connected
    pub changed: Vec<connector::Info>,
}

/// Created from [`ConnectorScanResult`], informs about connector events.
#[derive(Debug, Clone)]
pub enum ConnectorScanEvent {
    /// A new connector got plugged in since last scan
    Connected(connector::Info),
    /// A connector got unplugged in since last scan
    Disconnected(connector::Info),
    /// The connector's mode list changed while staying connected
    Changed(connector::Info),
}

impl ConnectorScanResult {
    /// Creates event iterator for this result
    ///
    /// Internally this clones the data so it is equivalent to [`IntoIterator`]
    pub fn iter(&self) -> impl Iterator<Item = ConnectorScanEvent> {
        self.clone().into_iter()
    }
}

impl IntoIterator for ConnectorScanResult {
    type Item = ConnectorScanEvent;
    type IntoIter = std::vec::IntoIter<ConnectorScanEvent>;

    fn into_iter(self) -> Self::IntoIter {
        self.disconnected
            .into_iter()
            .map(ConnectorScanEvent::Disconnected)
            .chain(self.connected.into_iter().map(ConnectorScanEvent::Connected))
            .chain(self.changed.into_iter().map(ConnectorScanEvent::Changed))
            .collect::<Vec<_>>()
            .into_iter()
    }
}
