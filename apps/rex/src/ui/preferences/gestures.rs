//! Only a horizontal finger gesture changes the sidebar. A wheel and
//! the glide after the fingers lift stay with the original scroller.

use super::*;
use olo_kit::{PinchEvent, ScrollKind, TouchPhase};

#[derive(Default)]
struct Width(Option<(f32, f32)>);

impl Width {
    fn change(&mut self, pane: &SidePane, total: f32, fixed: bool) -> Option<f32> {
        let restoring = self.0.take().filter(|(narrow, _)| *narrow == total && pane.collapsed());
        if fixed || (pane.alone() && restoring.is_none()) {
            pane.toggle();
            return None;
        }
        if pane.collapsed() {
            pane.set_collapsed(false);
            Some(restoring.map_or(total + pane.width(), |(_, previous)| previous))
        } else {
            let narrow = total - pane.shown(total, 460.0);
            self.0 = Some((narrow, total));
            pane.show_rest();
            pane.set_collapsed(true);
            Some(narrow)
        }
    }
}

pub(in crate::ui) fn toggle(window: &mut RexWindow, cx: &mut olo_kit::Cx<RexWindow>) {
    let Some(_) = crate::alternate::profile() else {
        window.side_pane.toggle();
        return;
    };
    let fixed = cx.held_state().held() || cx.resize_pending() || window.presentation.pinned.is_some() || otalk::current().flag("client.setting.interface.window.window_width");
    let mut size = cx.viewport_size();
    if let Some(new) = cx.window_state::<Width>().change(&window.side_pane, f32::from(size.width), fixed) {
        size.width = px(new);
        cx.resize_window(size);
    }
}

#[derive(Default, Clone, Copy, PartialEq)]
pub(in crate::ui) enum Swipe {
    #[default]
    Off,
    Plain,
    Alt,
}

impl Swipe {
    pub(in crate::ui) fn mode(model: &SettingsModel) -> Self {
        if !model.flag("client.setting.interface.keyboard_trackpad.use_gestures") {
            return Self::Off;
        }
        match model.text("client.setting.interface.window.sidebar_swipe") {
            "swipe" => Self::Plain,
            "option_swipe" => Self::Alt,
            _ => Self::Off,
        }
    }

    pub(in crate::ui) fn matches(self, e: &ScrollWheelEvent) -> bool {
        let m = e.modifiers;
        let delta = e.delta.pixel_delta(px(1.0));
        self != Self::Off && e.kind == ScrollKind::Fingers && !m.platform && !m.control && !m.shift && m.alt == (self == Self::Alt) && f32::from(delta.x).abs() > f32::from(delta.y).abs() * 2.0
    }

    pub(in crate::ui) fn scroll(self, window: &mut RexWindow, e: &ScrollWheelEvent, cx: &mut olo_kit::Cx<RexWindow>) {
        let matches = self.matches(e);
        let next = cx.window_state::<Distance>().step(e, matches);
        if next.is_some_and(|show| show != window.side_pane.showing()) && window.presentation.pinned.is_none() && window.preedit.is_none() && window.overlay.is_none() {
            window.execute_action("app.toggle_sidebar", None, cx);
        }
        if matches {
            cx.stop_propagation();
        }
    }
}

#[derive(Default)]
struct Distance(Option<f32>);

impl Distance {
    fn step(&mut self, e: &ScrollWheelEvent, matches: bool) -> Option<bool> {
        if matches!(e.touch_phase, TouchPhase::Started) {
            self.0 = matches.then_some(0.0);
        }
        if matches!(e.touch_phase, TouchPhase::Ended) || !matches {
            self.0 = None;
        }
        let distance = self.0.as_mut()?;
        *distance += f32::from(e.delta.pixel_delta(px(1.0)).x);
        if distance.abs() < 48.0 {
            return None;
        }
        self.0.take().map(|x| x > 0.0)
    }
}

#[derive(Default)]
pub(in crate::ui) struct Pinch(Option<(BlockKey, bool)>);

impl Pinch {
    pub(in crate::ui) fn cancel(&mut self) {
        self.0 = None;
    }

    pub(in crate::ui) fn zoom(&mut self, e: &PinchEvent, key: &BlockKey, zoomed: bool) -> bool {
        match e.phase {
            TouchPhase::Started => self.0 = Some((key.clone(), zoomed)),
            TouchPhase::Ended => self.0 = None,
            TouchPhase::Moved => {
                if !self.0.as_ref().is_some_and(|(pane, was)| pane == key && *was == zoomed) {
                    self.cancel();
                    return false;
                }
                let crossed = if zoomed { e.scale <= 0.8 } else { e.scale >= 1.25 };
                if crossed {
                    self.cancel();
                    return true;
                }
            }
        }
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use olo_kit::ScrollDelta;

    #[test]
    fn a_collapsed_sidebar_restores_the_measured_width_even_when_constrained() {
        let pane = SidePane::new(240.0, 140.0).first(Front::Rest);
        let mut width = Width::default();
        assert_eq!(pane.panes(620.0, 460.0).width(), 160.0);
        assert_eq!(width.change(&pane, 620.0, false), Some(460.0));
        assert!(matches!(pane.panes(460.0, 460.0), SidePanes::Rest));
        assert_eq!(width.change(&pane, 460.0, false), Some(620.0));
        assert_eq!(pane.panes(620.0, 460.0).width(), 160.0);
        assert_eq!(width.change(&pane, 620.0, true), None);
        assert!(pane.collapsed());
        assert_eq!(width.change(&pane, 620.0, true), None);
        assert!(!pane.collapsed());
    }

    #[test]
    fn swipe_respects_alt_and_ignores_glide_wheel_and_vertical_scroll() {
        let mut e = ScrollWheelEvent { kind: ScrollKind::Fingers, delta: ScrollDelta::Pixels(point(px(25.0), px(2.0))), touch_phase: TouchPhase::Started, ..Default::default() };
        let mut swipe = Distance::default();
        assert!(Swipe::Plain.matches(&e));
        assert!(!Swipe::Alt.matches(&e));
        e.modifiers.alt = true;
        assert!(!Swipe::Plain.matches(&e));
        assert!(Swipe::Alt.matches(&e));
        assert_eq!(swipe.step(&e, true), None);
        e.touch_phase = TouchPhase::Moved;
        assert_eq!(swipe.step(&e, true), Some(true));
        assert_eq!(swipe.step(&e, true), None);
        e.kind = ScrollKind::Glide;
        assert!(!Swipe::Alt.matches(&e));
        e.kind = ScrollKind::Wheel;
        assert!(!Swipe::Alt.matches(&e));
        e.kind = ScrollKind::Fingers;
        e.delta = ScrollDelta::Pixels(point(px(10.0), px(25.0)));
        assert!(!Swipe::Alt.matches(&e));
    }

    #[test]
    fn a_pinch_can_only_zoom_the_original_pane_once() {
        let key = BlockKey { host_key: "h".into(), session_id: "s".into(), block_id: "b".into() };
        let other = BlockKey { host_key: "other".into(), ..key.clone() };
        let mut pinch = Pinch::default();
        let mut e = PinchEvent { phase: TouchPhase::Started, scale: 1.0, ..Default::default() };
        assert!(!pinch.zoom(&e, &key, false));
        e.phase = TouchPhase::Moved;
        e.scale = 1.3;
        assert!(!pinch.zoom(&e, &other, false));
        assert!(!pinch.zoom(&e, &key, false));
        e.phase = TouchPhase::Started;
        assert!(!pinch.zoom(&e, &key, false));
        pinch.cancel();
        e.phase = TouchPhase::Moved;
        assert!(!pinch.zoom(&e, &key, false));
        e.phase = TouchPhase::Started;
        assert!(!pinch.zoom(&e, &key, false));
        e.phase = TouchPhase::Moved;
        assert!(pinch.zoom(&e, &key, false));
        assert!(!pinch.zoom(&e, &key, false));
        e.phase = TouchPhase::Started;
        assert!(!pinch.zoom(&e, &key, true));
        e.phase = TouchPhase::Moved;
        e.scale = 0.75;
        assert!(pinch.zoom(&e, &key, true));
    }
}
