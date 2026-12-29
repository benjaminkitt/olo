//! A named floating panel can reopen where it was moved. Keep only the
//! offset in desktop points. The new window gets its own focus and workspace.

use smithay::{
    utils::{Logical, Point},
    wayland::{compositor::with_states, xdg_toplevel_tag::XdgToplevelTagSurfaceData},
};

use super::{WindowElement, xdg::kept_in};
use crate::state::{AnvilState, Backend};

const PER_APP: usize = 8;
const TOTAL: usize = 64;

#[derive(Debug, Default)]
pub(crate) struct PanelPositions(Vec<(String, String, Point<i32, Logical>)>);

impl PanelPositions {
    fn remember(&mut self, app: String, key: String, offset: Point<i32, Logical>) {
        // Most recent first. A new key can displace only the oldest
        // entry for this app when it has reached its own limit.
        let mut count = 0;
        self.0.retain(|(owner, name, _)| {
            if *owner != app {
                return true;
            }
            if *name == key {
                return false;
            }
            count += 1;
            count < PER_APP
        });
        self.0.truncate(TOTAL - 1);
        self.0.insert(0, (app, key, offset));
    }

    fn offset(&self, app: &str, key: &str) -> Option<Point<i32, Logical>> {
        self.0.iter().find(|(owner, name, _)| owner == app && name == key).map(|(_, _, p)| *p)
    }
}

fn panel_name(tags: &str) -> Option<&str> {
    if !tags.split_whitespace().any(|t| t == "floating") || tags.split_whitespace().any(|t| t == "under-pointer") {
        return None;
    }
    let mut names = tags.split_whitespace().filter_map(|t| t.strip_prefix("position:"));
    let name = names.next()?;
    (!name.is_empty() && name.len() <= 128 && names.next().is_none()).then_some(name)
}

impl<B: Backend + 'static> AnvilState<B> {
    fn panel_key(&self, window: &WindowElement) -> Option<(String, String)> {
        let surface = window.0.toplevel()?.wl_surface();
        let key = with_states(surface, |s| {
            let tags = s.data_map.get::<XdgToplevelTagSurfaceData>()?.tag()?;
            panel_name(&tags).map(str::to_owned)
        })?;
        let app = window.app_id();
        if app.is_empty()
            || app.len() > 256
            || self.settings.tiling.app_pin(&app).is_some()
            || window.meta().fullscreen.get()
            || window.drawn_fullscreen()
            || Self::floats_always(window)
            || self.arranged(window)
        {
            return None;
        }
        Some((app, key))
    }

    pub(super) fn remember_panel_position(&mut self, window: &WindowElement) {
        // A temporary fit on a smaller display must not overwrite the
        // last position chosen by hand.
        if window.meta().moves_by_hand.get() != 0
            && let Some((app, key)) = self.panel_key(window)
            && let Some(at) = self.space.element_location(window)
            && let Some(area) = self.window_output(window).and_then(|output| self.usable_area(&output))
        {
            self.panel_positions.remember(app, key, at - area.loc);
        }
    }

    pub(super) fn reopen_panel(&mut self, window: &WindowElement) -> bool {
        if !self.panel_positions.0.is_empty()
            && let Some((app, key)) = self.panel_key(window)
            && let Some(offset) = self.panel_positions.offset(&app, &key)
            && let Some(mut frame) = self.space.element_geometry(window)
            && let Some(area) = self.window_output(window).and_then(|output| self.usable_area(&output))
        {
            frame.loc = area.loc + offset;
            self.space.relocate_element(window, kept_in(frame, area));
            return true;
        }
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_panel_needs_one_key_and_must_allow_ordinary_placement() {
        assert_eq!(panel_name("floating position:fonts local-chords"), Some("fonts"));
        for tags in ["position:fonts", "floating", "floating position:", "floating position:a position:b", "floating position:a under-pointer"] {
            assert_eq!(panel_name(tags), None);
        }
        assert_eq!(panel_name(&format!("floating position:{}", "k".repeat(129))), None);
    }

    #[test]
    fn panel_positions_keep_the_latest_move_within_both_limits() {
        let mut places = PanelPositions::default();
        let at = Point::from((76, 131));
        places.remember("one".into(), "p".into(), at);
        for i in 0..PER_APP {
            places.remember("two".into(), i.to_string(), at);
        }
        let latest = Point::from((91, 42));
        places.remember("two".into(), "0".into(), latest);
        places.remember("two".into(), "another".into(), at);
        assert_eq!(places.offset("two", "0"), Some(latest));
        assert_eq!(places.offset("two", "1"), None);
        assert_eq!(places.offset("one", "p"), Some(at));
        assert_eq!(places.0.len(), PER_APP + 1);
        for i in 0..TOTAL {
            places.remember(i.to_string(), "p".into(), at);
        }
        assert_eq!(places.0.len(), TOTAL);
        assert_eq!(places.offset("one", "p"), None);
        assert_eq!(places.offset("0", "p"), Some(at));
    }
}
