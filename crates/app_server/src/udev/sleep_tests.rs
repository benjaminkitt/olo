//! Keep the real Wayland windows and display layout. Stand in for one DRM card.
use super::{PendingOutputs, WakeStep, connector};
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
