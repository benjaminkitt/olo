//! The monitor last seen on each connector during this login, so that a
//! monitor that comes back without its EDID is still known by its make,
//! model and serial number.
//!
//! An HDMI monitor on Apple's DCP (Asahi) drops its connection for about a
//! second when it goes into standby. The kernel usually reads its EDID again
//! when it reconnects, but sometimes it doesn't, and then the connector
//! stays without one until the cable is plugged in again (a BenQ PD3220U on
//! a MacBook Pro, 2026-12-24: over an hour). Set up by its connector alone,
//! the monitor lost its saved place among the displays, its scale and the
//! main role, and the windows that left it stayed on the built-in panel. A
//! connector that lists exactly the modes the monitor last seen on it
//! listed is taken to be that monitor. `look_for_edid` keeps looking for
//! the EDID, and `display_identified` re-keys the display if the EDID names
//! another monitor.
//!
//! The list is kept next to the window layout
//! (`$XDG_RUNTIME_DIR/olo-layout-$WAYLAND_DISPLAY.monitors.json`), so that
//! an app_server started again by a reload or an upgrade knows the monitors
//! too. The file also remembers which card got each plain connector name.
//! A reload can find the cards in the opposite order.

use std::{collections::BTreeMap, path::PathBuf};

use serde::{Deserialize, Serialize};
use smithay::reexports::drm::control::Mode as DrmMode;
use tracing::warn;

#[derive(Default)]
pub(super) struct SeenMonitors {
    path: Option<PathBuf>,
    connectors: BTreeMap<String, Seen>,
    /// The file is not as `connectors` is: it couldn't be written.
    unsaved: bool,
}

#[derive(Debug, Default, Clone, PartialEq, Serialize, Deserialize)]
struct Seen {
    /// The card that first used this name during the session. Older
    /// servers saved only monitor details.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    card: Option<u32>,
    make: String,
    model: String,
    serial: String,
    /// The modes its connector listed, sorted: width, height, refresh rate
    /// (Hz) and pixel clock (kHz).
    modes: Vec<(u16, u16, u32, u32)>,
}

/// A monitor's make, model and serial number.
pub(super) type Who = (String, String, String);

fn modes_of(modes: &[DrmMode]) -> Vec<(u16, u16, u32, u32)> {
    let mut list: Vec<_> = modes.iter().map(|m| (m.size().0, m.size().1, m.vrefresh(), m.clock())).collect();
    list.sort_unstable();
    list.dedup();
    list
}

impl SeenMonitors {
    /// The monitors that an app_server before this one saw, from `path`.
    pub(super) fn load(path: Option<PathBuf>) -> Self {
        let connectors = path.as_ref().and_then(|p| std::fs::read(p).ok()).and_then(|bytes| serde_json::from_slice(&bytes).ok()).unwrap_or_default();
        Self { path, connectors, unsaved: false }
    }

    /// Keep the first card's name even while its display is unplugged,
    /// hidden behind a closed lid or showing another display's picture.
    pub(super) fn output_name(&mut self, connector: &str, card: u32) -> String {
        let first = self.connectors.entry(connector.to_owned()).or_default();
        let new = first.card.is_none();
        let owner = *first.card.get_or_insert(card);
        if new || self.unsaved {
            self.save();
        }
        if owner == card { connector.to_owned() } else { format!("{connector}-card{card}") }
    }

    /// `connector` shows the monitor `who`, as its EDID says, and lists
    /// `modes`. The monitor seen there before is forgotten, and so is this
    /// one on any other connector: it has moved, and what comes there
    /// without an EDID is another monitor. One that doesn't give all three
    /// of its make, model and serial number is known by its connector
    /// anyway (`olo_protocol::display_key`), so it isn't kept.
    pub(super) fn saw(&mut self, connector: &str, who: &Who, modes: &[DrmMode]) {
        let (make, model, serial) = who.clone();
        let key = olo_protocol::display_key(connector, &make, &model, &serial);
        let named = !olo_protocol::is_connector_key(&key);
        let card = self.connectors.get(connector).and_then(|s| s.card);
        let seen = Seen { card, make, model, serial, modes: modes_of(modes) };
        let mut next = self.connectors.clone();
        next.retain(|c, s| {
            if c == connector || (named && !s.modes.is_empty() && olo_protocol::display_key(c, &s.make, &s.model, &s.serial) == key) {
                // A monitor can move. Its old connector keeps its name.
                *s = Seen { card: s.card, ..Seen::default() };
            }
            s.card.is_some() || !s.modes.is_empty()
        });
        if named && !seen.modes.is_empty() {
            next.insert(connector.to_owned(), seen);
        }
        if next == self.connectors && !self.unsaved {
            return;
        }
        self.connectors = next;
        self.save();
    }

    fn save(&mut self) {
        let Some(path) = &self.path else { return };
        let saved = serde_json::to_vec(&self.connectors).map_err(std::io::Error::other).and_then(|bytes| crate::desktop::replace_file(path, 0o600, &bytes, |_| Ok::<_, std::io::Error>(())));
        self.unsaved = saved.is_err();
        if let Err(e) = saved {
            warn!(%e, path = %path.display(), "could not save the monitors seen on each connector");
        }
    }

    /// Older files can name one monitor twice if the EDID strings had
    /// different padding. Never guess a key another display already uses.
    pub(super) fn recall_if_free<B: crate::state::Backend>(&self, connector: &str, modes: &[DrmMode], state: &crate::state::AnvilState<B>) -> Option<Who> {
        let who = self.recall(connector, modes)?;
        let key = olo_protocol::display_key(connector, &who.0, &who.1, &who.2);
        let mut connected = state.space.outputs().chain(&state.mirrors).chain(&state.displays_off).chain(&state.lid_hidden).chain(&state.remote_desktop.hidden);
        (!connected.any(|o| crate::desktop::display_key(o) == key)).then_some(who)
    }

    /// The monitor last seen on `connector`, if the connector lists the
    /// same modes now as it did for that monitor.
    fn recall(&self, connector: &str, modes: &[DrmMode]) -> Option<Who> {
        let seen = self.connectors.get(connector)?;
        (!seen.modes.is_empty() && seen.modes == modes_of(modes)).then(|| (seen.make.clone(), seen.model.clone(), seen.serial.clone()))
    }
}

#[cfg(test)]
mod tests {
    use super::{DrmMode, SeenMonitors};

    fn mode(w: u16, h: u16, clock: u32) -> DrmMode {
        let mut m: drm_ffi::drm_mode_modeinfo = unsafe { std::mem::zeroed() };
        (m.clock, m.hdisplay, m.vdisplay, m.vrefresh) = (clock, w, h, 60);
        DrmMode::from(m)
    }

    #[test]
    fn a_monitor_that_moves_keeps_one_trimmed_key() {
        let scratch = crate::test_panels::test_dir::new("monitors.");
        let path = scratch.path().join("monitors.json");
        let mut monitors = SeenMonitors::load(Some(path.clone()));
        let modes = [mode(1920, 1080, 148_500)];
        assert_eq!(monitors.output_name("DP-1", 2), "DP-1");
        monitors.saw("DP-1", &("AAA".into(), "Screen".into(), "123 ".into()), &modes);
        let moved = ("AAA".into(), " Screen".into(), "123".into());
        monitors.saw("DP-2", &moved, &modes);
        let mut next = SeenMonitors::load(Some(path));
        assert_eq!(next.recall("DP-1", &modes), None);
        assert_eq!(next.recall("DP-2", &modes), Some(moved));
        assert_eq!(next.output_name("DP-1", 0), "DP-1-card0");
    }

    #[test]
    fn a_cached_monitor_cannot_take_a_live_displays_key() {
        use crate::test_panels::{Rig, isolated};

        isolated("udev::seen_monitors::tests::a_cached_monitor_cannot_take_a_live_displays_key", || {
            let mut rig = Rig::start();
            let live = rig.attach_as("DP-2", 1920, 1080, ("AAA", "Screen", "123"));
            let path = std::env::temp_dir().join("monitors.json");
            let modes = [mode(1920, 1080, 148_500)];
            let who = ("AAA".into(), "Screen".into(), "123 ".into());
            let mut monitors = SeenMonitors::load(Some(path.clone()));
            monitors.saw("DP-1", &who, &modes);
            // A previous version could store the same monitor on both ports.
            monitors.connectors.insert("DP-2".into(), monitors.connectors["DP-1"].clone());
            monitors.save();
            let next = SeenMonitors::load(Some(path));
            assert_eq!(next.recall_if_free("DP-1", &modes, &rig.state), None);
            rig.state.space.unmap_output(&live);
            rig.state.mirrors.push(live.clone());
            assert_eq!(next.recall_if_free("DP-1", &modes, &rig.state), None);
            rig.state.mirrors.clear();
            rig.state.lid_hidden.push(live.clone());
            assert_eq!(next.recall_if_free("DP-1", &modes, &rig.state), None);
            rig.state.lid_hidden.clear();
            rig.state.remote_desktop.hidden.push(live.clone());
            assert_eq!(next.recall_if_free("DP-1", &modes, &rig.state), None);
            super::super::unmap_display(&mut rig.state, &live);
            assert_eq!(next.recall_if_free("DP-1", &modes, &rig.state), Some(who));
        });
    }

    #[test]
    fn a_second_card_retries_saving_the_first_cards_name() {
        let scratch = crate::test_panels::test_dir::new("cards.");
        let folder = scratch.path().join("run");
        let path = folder.join("monitors.json");
        let mut monitors = SeenMonitors::load(Some(path.clone()));
        std::fs::write(&folder, "in the way").unwrap();
        assert_eq!(monitors.output_name("eDP-1", 2), "eDP-1");
        assert!(monitors.unsaved);
        std::fs::remove_file(&folder).unwrap();
        assert_eq!(monitors.output_name("eDP-1", 0), "eDP-1-card0");
        let mut next = SeenMonitors::load(Some(path));
        assert_eq!(next.output_name("eDP-1", 0), "eDP-1-card0");
        assert_eq!(next.output_name("eDP-1", 2), "eDP-1");
    }

    #[test]
    fn two_cards_keep_their_output_names_across_hotplug_and_reload() {
        let scratch = crate::test_panels::test_dir::new("cards.");
        let path = scratch.path().join("monitors.json");
        let open = || SeenMonitors::load(Some(path.clone()));
        let modes = [mode(1920, 1080, 148_500)];
        let first = ("AAA".to_owned(), "Screen".to_owned(), "123".to_owned());
        let second = ("AAA".to_owned(), "Screen".to_owned(), "456".to_owned());
        let mut monitors = open();
        // A server from before card numbers were saved.
        monitors.saw("DP-1", &first, &modes);
        let mut monitors = open();
        assert_eq!(monitors.output_name("DP-1", 2), "DP-1");
        let other = monitors.output_name("DP-1", 0);
        assert_eq!(other, "DP-1-card0");
        assert!(olo_protocol::is_connector_key(&olo_protocol::display_key(&other, "", "", "")));
        monitors.saw(&other, &second, &modes);
        assert_eq!(monitors.output_name("DP-1", 2), "DP-1");
        assert_eq!(monitors.output_name("DP-1", 0), other);

        let mut monitors = open();
        assert_eq!(monitors.output_name("DP-1", 0), other);
        assert_eq!(monitors.output_name("DP-1", 2), "DP-1");
        assert_eq!(monitors.recall(&other, &modes), Some(second));
        assert_eq!(monitors.recall("DP-1", &modes), Some(first.clone()));
        monitors.saw("HDMI-A-1", &first, &modes);
        assert_eq!(open().recall("DP-1", &modes), None);
        assert_eq!(open().output_name("DP-1", 0), other);
        assert_eq!(open().output_name("DP-1", 1), "DP-1-card1");
    }

    /// A monitor seen on a connector is known again by the next app_server
    /// (a reload, an upgrade) on that connector, when the connector lists
    /// the same modes in any order. A connector that lists other modes, or
    /// none, is not taken for it, and neither is another connector.
    #[test]
    fn a_monitor_is_recalled_after_a_restart_only_by_its_own_modes() {
        let scratch = crate::test_panels::test_dir::new("seen-monitors.");
        let path = scratch.path().join("olo-layout-wayland-1.monitors.json");
        let benq = ("PNP(BNQ)".to_owned(), "BenQ PD3220U".to_owned(), "ABC1234567".to_owned());
        let modes = [mode(3840, 2160, 533_250), mode(2560, 1440, 241_500), mode(1920, 1080, 148_500)];
        SeenMonitors::load(Some(path.clone())).saw("HDMI-A-1", &benq, &modes);

        let next = SeenMonitors::load(Some(path));
        let reordered = [modes[2], modes[0], modes[1]];
        assert_eq!(next.recall("HDMI-A-1", &reordered), Some(benq));
        assert_eq!(next.recall("HDMI-A-1", &modes[..2]), None, "another monitor's modes");
        assert_eq!(next.recall("HDMI-A-1", &[]), None, "no modes listed");
        assert_eq!(next.recall("DP-1", &modes), None, "another connector");
    }

    /// A monitor that moved, or was replaced by one without a serial
    /// number, isn't recalled where it was. The list is private, and one
    /// that couldn't be saved is saved the next time a monitor is seen.
    #[test]
    fn a_monitor_moved_or_replaced_is_forgotten_where_it_was() {
        use std::os::unix::fs::PermissionsExt;
        let scratch = crate::test_panels::test_dir::new("seen-monitors.");
        let folder = scratch.path().join("run");
        let path = folder.join("olo-layout-wayland-1.monitors.json");
        let modes = [mode(3840, 2160, 594_000)];
        let who = |make: &str, model: &str, serial: &str| (make.to_owned(), model.to_owned(), serial.to_owned());
        let benq = who("PNP(BNQ)", "BenQ PD3220U", "ABC1234567");
        let restarted = || SeenMonitors::load(Some(path.clone()));

        let mut monitors = restarted();
        std::fs::write(&folder, "in the way").unwrap();
        monitors.saw("HDMI-A-1", &benq, &modes);
        std::fs::remove_file(&folder).unwrap();
        monitors.saw("HDMI-A-1", &benq, &modes);
        assert_eq!(restarted().recall("HDMI-A-1", &modes), Some(benq.clone()), "saved the second time");
        assert_eq!(std::fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o600);

        monitors.saw("DP-1", &benq, &modes);
        assert_eq!([restarted().recall("HDMI-A-1", &modes), restarted().recall("DP-1", &modes)], [None, Some(benq)], "moved");
        monitors.saw("DP-1", &who("PNP(AOC)", "24B2W1", "Unknown"), &modes);
        assert_eq!(restarted().recall("DP-1", &modes), None, "replaced");
    }
}
