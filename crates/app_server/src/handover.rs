//! The window server saves returning apps, caffeine, rescue, which apps may
//! capture the keyboard and the simulated power mode in the runtime
//! directory for the next version. Approval of a program's requests for a
//! secret stays out of these files.

use std::{collections::HashMap, time::{SystemTime, UNIX_EPOCH}};

use serde::{Deserialize, Serialize};
use tracing::info;

use crate::state::{AnvilState, Backend};

#[derive(Debug, Default, Serialize, Deserialize)]
struct Handover {
    #[serde(default)]
    simulated_mode: Option<olo_protocol::power_mode::Mode>,
    #[serde(default)]
    returning: std::collections::HashMap<i32, crate::state::ReturningApp>,
    caffeinated: bool,
    caffeinated_until: Option<u64>,
    caffeinated_lid: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    saver: Option<crate::saver::Saved>,
    /// In Olo Rescue (it goes on): the workspace each display showed
    /// before it, by the display's key.
    #[serde(default)]
    rescue: Option<HashMap<String, u32>>,
    /// The modes that worked before Rescue. The settings file can
    /// already contain choices that the driver hasn't tried yet.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    rescue_modes: Option<HashMap<String, olo_protocol::Mode>>,
    /// What the person answered the apps that asked for the keyboard, for
    /// as long as each one runs (`keyboard_capture`).
    #[serde(default)]
    keyboard_capture: Vec<crate::keyboard_capture::Kept>,
}

fn paths() -> Option<(std::path::PathBuf, std::path::PathBuf)> {
    let dir = std::env::var_os("XDG_RUNTIME_DIR")?;
    let display = std::env::var("WAYLAND_DISPLAY").ok()?;
    let dir = std::path::Path::new(&dir);
    Some((dir.join(format!("olo-handover-{display}.json")), dir.join(format!("olo-handover-{display}.secret"))))
}

impl<B: Backend + 'static> AnvilState<B> {
    /// Written as this app_server exits (with the window layout).
    pub fn save_handover(&mut self) {
        self.save_pending_brightness();
        self.cancel_check();
        self.cancel_proof();
        let Some((state_path, secret_path)) = paths() else { return };
        let (caffeinated, caffeinated_until, caffeinated_lid) = self.power.caffeine_handover();
        let _ = std::fs::remove_file(&secret_path);
        let h = Handover {
            simulated_mode: (!B::IS_SESSION).then(|| self.power.policy.modes.as_ref().map(|m| m.active)).flatten(),
            returning: self.returning_apps(),
            caffeinated,
            caffeinated_until,
            caffeinated_lid,
            saver: self.saver_handover(),
            rescue: self.rescue.as_ref().map(|r| r.before.clone()),
            rescue_modes: self.rescue.as_ref().map(|r| r.modes.clone()),
            keyboard_capture: self.keyboard_capture_kept(),
        };
        if h.returning.is_empty()
            && h.keyboard_capture.is_empty()
            && !h.caffeinated
            && h.saver.is_none()
            && h.rescue.is_none()
            && h.simulated_mode.is_none_or(|m| m == olo_protocol::power_mode::Mode::Balanced)
        {
            let _ = std::fs::remove_file(&state_path);
            return;
        }
        if let Ok(text) = serde_json::to_string(&h) {
            let _ = std::fs::write(&state_path, text);
        }
    }

    /// Read as this app_server starts, and taken on where still due.
    pub fn restore_handover(&mut self) {
        let handover = paths().and_then(|(state_path, secret_path)| {
            let text = std::fs::read_to_string(&state_path);
            let _ = std::fs::remove_file(&state_path);
            let _ = std::fs::remove_file(&secret_path);
            serde_json::from_str::<Handover>(&text.ok()?).ok()
        });
        // Started in Rescue (`OLO_RESCUE`): once the displays are up.
        if crate::rescue::starts_in_rescue() && handover.as_ref().is_none_or(|h| h.rescue.is_none()) {
            info!("starting in Olo Rescue");
            self.enter_rescue_soon(None, None);
        }
        let Some(h) = handover else { return };
        self.expect_returning_apps(h.returning);
        self.restore_keyboard_capture(h.keyboard_capture);
        let now = SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs());
        if !B::IS_SESSION
            && let Some(m) = h.simulated_mode
        {
            let _ = self.select_power_mode(m);
        }
        if h.caffeinated {
            // A timed stretch goes on for what is left of it (whole minutes
            // up); one past its time is over.
            match h.caffeinated_until {
                Some(until) if until <= now => {}
                Some(until) => self.set_caffeinated(true, Some(((until - now).div_ceil(60)).max(1) as u32), h.caffeinated_lid),
                None => self.set_caffeinated(true, None, h.caffeinated_lid),
            }
            info!(lid = h.caffeinated_lid, "caffeinated, as before the restart");
        }
        if let Some(saver) = h.saver {
            self.resume_saver(saver);
        }
        if let Some(before) = h.rescue {
            info!("in Olo Rescue, as before the restart");
            self.enter_rescue_soon(Some(before), h.rescue_modes);
        }
    }

    /// Into Rescue once the loop runs (the displays set up by then), the
    /// displays' workspaces from before it as they were (`before`).
    fn enter_rescue_soon(&mut self, before: Option<HashMap<String, u32>>, modes: Option<HashMap<String, olo_protocol::Mode>>) {
        self.handle.insert_idle(move |state| {
            state.enter_rescue_from(before);
            if let (Some(rescue), Some(modes)) = (&mut state.rescue, modes) {
                rescue.modes = modes;
            }
        });
    }
}

#[cfg(all(test, feature = "udev"))]
mod tests {
    use super::*;
    use crate::test_panels::{HEIGHT, Rig, WIDTH, isolated_with_env};
    use olo_protocol::{Mode, OutputConfig};

    #[test]
    fn a_reload_in_rescue_keeps_the_last_working_mode() {
        isolated_with_env("handover::tests::a_reload_in_rescue_keeps_the_last_working_mode", &[("WAYLAND_DISPLAY", "wayland-rescue")], || {
            let start = || {
                let rig = Rig::start();
                for refresh in [75_000, 90_000] {
                    rig.panels[0].add_mode(smithay::output::Mode { size: (WIDTH, HEIGHT).into(), refresh });
                }
                rig
            };
            let choose = |rig: &mut Rig, refresh| {
                let mode = Mode { width: WIDTH, height: HEIGHT, refresh };
                rig.state.configure_output("DSI-1", OutputConfig { mode: Some(mode), ..Default::default() }).unwrap();
            };
            let mut rig = start();
            choose(&mut rig, 75_000);
            rig.state.rescue_chord();
            choose(&mut rig, 90_000);
            rig.state.save_handover();
            drop(rig);

            // The settings have the queued mode already. The driver
            // gets its first chance to refuse it when Rescue ends.
            for older in [false, true] {
                if older {
                    // Earlier versions handed over only the workspaces.
                    std::fs::write(paths().unwrap().0, r#"{"caffeinated":false,"caffeinated_lid":false,"rescue":{}}"#).unwrap();
                }
                let mut next = start();
                next.until("Rescue did not return", |r| r.state.rescue.is_some());
                if older {
                    choose(&mut next, 90_000);
                }
                next.state.backend_data.refused_refresh = Some(90_000);
                next.state.leave_rescue();
                assert_eq!(next.panels[0].current_mode().unwrap().refresh, 75_000);
                let saved = next.state.told_settings().display.config(&crate::desktop::display_key(&next.panels[0]), "DSI-1").unwrap();
                assert_eq!(saved.mode.unwrap().refresh, 75_000);
            }
        });
    }
}
