//! Keep the real Wayland windows and display layout. Stand in for one DRM card.
use super::{PendingOutputs, Unidentified, WakeStep, connector};
use crate::{
    input_handler::touch_input_tests::Window,
    test_panels::{Rig, isolated},
};
use smithay::reexports::drm::control::from_u32;

#[test]
fn hdmi_reconnect_waits_for_wake() {
    isolated("udev::sleep_tests::hdmi_reconnect_waits_for_wake", || {
        let mut rig = Rig::start();
        rig.state.settings.display.scale = 1.0;
        rig.state.displays_changed();
        let hdmi = from_u32(1).unwrap();
        let mut pending = PendingOutputs::default();
        assert!(pending.setup_now(hdmi, false), "an awake connection must draw immediately");
        rig.attach_sized("HDMI-A-1", 1024, 768);
        let _clients = [Window::framed(&mut rig, 0), Window::framed(&mut rig, 1)];
        let windows: Vec<_> = rig.state.space.elements().cloned().collect();
        for w in &windows {
            w.meta().placed.set(true);
        }
        let outside = windows.iter().find(|w| rig.state.display_of(w).as_ref() == Some(&rig.panels[1])).unwrap();
        rig.state.run_shortcut(olo_protocol::Shortcut::NextDisplay, Some(outside.clone()));
        let snapshot = |rig: &Rig| {
            let monitor = rig.state.space.outputs().find(|o| o.name() == "HDMI-A-1").unwrap();
            assert_eq!(rig.state.display_of(outside).as_ref(), Some(monitor));
            let places = windows.iter().map(|w| (rig.state.display_of(w).unwrap().name(), rig.state.space.element_location(w), rig.state.workspace_of(w))).collect::<Vec<_>>();
            (monitor.current_mode().unwrap(), rig.state.space.output_geometry(monitor).unwrap(), places)
        };
        let mut awake = None;
        for sleeping in [false, true] {
            let mut frames = [0, 0];
            for _ in 0..3 {
                if rig.state.space.outputs().any(|o| o.name() == "HDMI-A-1") {
                    rig.detach("HDMI-A-1");
                }
                if pending.restore_now(hdmi, sleeping) {
                    frames[0] += 1; // Restoring modifiers can submit on the panel.
                }
                if pending.setup_now(hdmi, sleeping) {
                    frames[1] += 1;
                    rig.attach_sized("HDMI-A-1", 1024, 768);
                }
            }
            if !sleeping {
                assert_eq!(frames, [3, 3]);
                awake = Some(snapshot(&rig));
                continue;
            }
            assert_eq!(frames, [0, 0], "panel and HDMI submissions while asleep");
            let mut setups = 0;
            std::mem::take(&mut pending).wake(|step| match step {
                WakeStep::Restore => frames[0] += 1,
                WakeStep::Connect(c) => {
                    assert_eq!(c, hdmi);
                    setups += 1;
                    rig.attach_sized("HDMI-A-1", 1024, 768);
                }
                WakeStep::Settle => rig.state.displays_settled(),
                WakeStep::Draw => {
                    assert_eq!(setups, 1);
                    for n in &mut frames {
                        *n += 1;
                    }
                }
            });
            assert_eq!(frames, [2, 1]);
            assert_eq!(Some(snapshot(&rig)), awake);
        }
    });
}

/// A monitor that drops its connection as it goes into standby, and comes
/// back known only by its connector because its EDID is late, gets back
/// its place among the displays, the main role and its windows once its
/// EDID names it.
#[test]
fn a_monitor_back_before_its_edid_gets_its_place_and_windows_when_named() {
    isolated("udev::sleep_tests::a_monitor_back_before_its_edid_gets_its_place_and_windows_when_named", || {
        let mut rig = Rig::start();
        rig.state.settings.display.scale = 1.0;
        let benq = ("PNP(BNQ)", "BenQ PD3220U", "ABC1234567");
        let key = olo_protocol::display_key("HDMI-A-1", benq.0, benq.1, benq.2);
        // Arranged left of the panels, and the main display.
        let width = crate::test_panels::WIDTH;
        rig.state.settings.display.config_mut(&key, "HDMI-A-1").position = Some((0, 0));
        for (n, panel) in rig.panels.clone().iter().enumerate() {
            rig.state.settings.display.config_mut(&crate::desktop::display_key(panel), &panel.name()).position = Some((1024 + n as i32 * width, 0));
        }
        rig.state.settings.display.main = Some(key);
        rig.state.displays_changed();
        let monitor = rig.attach_as("HDMI-A-1", 1024, 768, benq);
        let _client = Window::framed(&mut rig, 0);
        let w = rig.state.space.elements().next().unwrap().clone();
        w.meta().placed.set(true);
        for _ in 0..3 {
            if rig.state.display_of(&w).as_ref() != Some(&monitor) {
                rig.state.run_shortcut(olo_protocol::Shortcut::NextDisplay, Some(w.clone()));
            }
        }
        let snapshot = |rig: &Rig| {
            let monitor = rig.state.space.outputs().find(|o| o.name() == "HDMI-A-1").cloned();
            let main = rig.state.main_output().map(|o| o.name());
            let geometry = monitor.as_ref().and_then(|m| rig.state.space.output_geometry(m));
            (geometry, main, rig.state.display_of(&w).map(|o| o.name()), rig.state.space.element_location(&w))
        };
        let before = snapshot(&rig);
        assert_eq!(before.2.as_deref(), Some("HDMI-A-1"));
        assert_eq!(before.1.as_deref(), Some("HDMI-A-1"));

        rig.detach("HDMI-A-1");
        let anonymous = rig.attach_as("HDMI-A-1", 1024, 768, ("Unknown", "Unknown", "Unknown"));
        assert_ne!(rig.state.display_of(&w).as_ref(), Some(&anonymous), "known only by its connector: not yet its windows");

        rig.state.display_identified(&anonymous, benq.0.into(), benq.1.into(), benq.2.into());
        assert_eq!(snapshot(&rig), before);
    });
}

/// A monitor that gives no serial number is known by its connector, also
/// once its EDID has come late. Its make and model are told all the same
/// (Preferences shows them).
#[test]
fn a_late_edid_without_a_serial_number_tells_the_make_and_model() {
    isolated("udev::sleep_tests::a_late_edid_without_a_serial_number_tells_the_make_and_model", || {
        let mut rig = Rig::start();
        let late = rig.attach_as("HDMI-A-1", 1024, 768, ("Unknown", "Unknown", "Unknown"));
        rig.state.display_identified(&late, "PNP(AOC)".into(), "24B2W1".into(), String::new());
        let info = rig.state.output_infos().into_iter().find(|o| o.name == "HDMI-A-1").unwrap();
        assert_eq!((info.key.as_str(), info.make.as_str(), info.model.as_str()), ("HDMI-A-1", "PNP(AOC)", "24B2W1"));
    });
}

/// A display without an EDID is taken for the monitor last seen on its
/// connector. When that monitor's EDID comes on another display, only that
/// one is the monitor. The other keeps its window and goes by its
/// connector.
#[test]
fn a_monitor_named_by_its_edid_is_no_longer_guessed_elsewhere() {
    isolated("udev::sleep_tests::a_monitor_named_by_its_edid_is_no_longer_guessed_elsewhere", || {
        let mut rig = Rig::start();
        let benq = ("PNP(BNQ)", "BenQ PD3220U", "ABC1234567");
        let key = "PNP(BNQ) BenQ PD3220U ABC1234567";
        rig.state.settings.display.main = Some(key.into());
        rig.state.settings.display.config_mut(key, "DP-1").scale = Some(1.25);
        rig.state.settings.display.config_mut("DP-1", "DP-1").scale = Some(1.0);
        let guess = rig.attach_as("DP-1", 1024, 768, benq);
        crate::desktop::guess_monitor(&guess);
        rig.state.apply_output_settings(&guess);
        rig.state.displays_settled();
        let _client = Window::framed(&mut rig, 0);
        let window = rig.state.space.elements().next().cloned().unwrap();
        let from = rig.state.display_of(&window).unwrap();
        rig.state.move_to_output(&window, &from, &guess, false);

        let late = rig.attach_as("DP-2", 1024, 768, ("Unknown", "Unknown", "Unknown"));
        rig.state.display_identified(&late, benq.0.into(), benq.1.into(), benq.2.into());
        let told = |name: &str| rig.state.output_infos().into_iter().find(|o| o.name == name).map(|o| (o.key, o.scale, o.main)).unwrap();
        assert_eq!([told("DP-1"), told("DP-2")], [("DP-1".into(), 1.0, false), (key.into(), 1.25, true)]);
        assert_eq!(rig.state.display_of(&window).as_ref(), Some(&guess), "the window stays where it is");
    });
}

/// An EDID looked for after set-up is told to the display on that
/// connector only, though another has taken the place of one that left.
#[test]
fn a_late_edid_goes_only_to_the_display_on_its_connector() {
    isolated("udev::sleep_tests::a_late_edid_goes_only_to_the_display_on_its_connector", || {
        let mut rig = Rig::start();
        let mut waiting = Unidentified::default();
        rig.attach("DP-1");
        waiting.displays.push((from_u32(1).unwrap(), "DP-1".into(), std::time::Instant::now()));
        let look = |waiting: &mut Unidentified, rig: &Rig, edid: Option<&'static str>| {
            waiting.told(|name| rig.state.space.outputs().find(|o| o.name() == name).cloned(), |_, _| edid).into_iter().map(|(o, edid)| (o.name(), edid)).collect::<Vec<_>>()
        };
        assert_eq!(look(&mut waiting, &rig, None), [], "none yet");
        rig.detach("DP-1");
        rig.attach("DP-2");
        assert_eq!(look(&mut waiting, &rig, Some("DP-1's")), [], "DP-1 has left");
        rig.attach("DP-1");
        waiting.displays.push((from_u32(1).unwrap(), "DP-1".into(), std::time::Instant::now()));
        assert_eq!(look(&mut waiting, &rig, Some("DP-1's")), [("DP-1".into(), "DP-1's")]);
    });
}

#[test]
fn hdmi_reconnect_bandwidth_failure_does_not_block_wake() {
    let [hdmi, gone, new]: [connector::Handle; 3] = [1, 2, 3].map(|n| from_u32(n).unwrap());
    let mut pending = PendingOutputs::default();
    let mut frames = Vec::new();
    let setup = |c, frames: &mut Vec<_>| {
        if c == hdmi {
            // The driver refuses the mode even after a retry on the panel.
            frames.push("panel retry");
            return;
        }
        if c == gone {
            frames.push("temporary monitor");
            return;
        }
        assert_eq!(c, new);
        frames.push("first frame");
    };
    for c in [hdmi, gone, new] {
        if pending.setup_now(c, true) {
            setup(c, &mut frames);
        }
    }
    if pending.restore_now(gone, true) {
        frames.push("panel restore");
    }
    assert!(frames.is_empty(), "submissions during sleep: {frames:?}");
    pending.wake(|step| match step {
        WakeStep::Restore => frames.push("panel restore"),
        WakeStep::Connect(c) => setup(c, &mut frames),
        WakeStep::Settle => {}
        WakeStep::Draw => frames.push("panel draw"),
    });
    assert_eq!(frames, ["panel restore", "panel retry", "first frame", "panel draw"]);
}
