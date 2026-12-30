//! The compositor blends the picture with the window underneath. Keep the
//! multiplier on the subsurface so new video frames need no extra requests.

use super::{External, Globals, WaylandClientStatePtr};
use crate::{Bounds, Size};
use wayland_client::{
    QueueHandle, delegate_noop,
    protocol::{wl_buffer::WlBuffer, wl_subsurface::WlSubsurface, wl_surface::WlSurface},
};
use wayland_protocols::wp::{
    alpha_modifier::v1::client::{wp_alpha_modifier_surface_v1::WpAlphaModifierSurfaceV1, wp_alpha_modifier_v1::WpAlphaModifierV1},
    single_pixel_buffer::v1::client::wp_single_pixel_buffer_manager_v1::WpSinglePixelBufferManagerV1,
    viewporter::client::wp_viewport::WpViewport,
};

delegate_noop!(WaylandClientStatePtr: ignore WpAlphaModifierV1);
delegate_noop!(WaylandClientStatePtr: ignore WpAlphaModifierSurfaceV1);
delegate_noop!(WaylandClientStatePtr: ignore WpSinglePixelBufferManagerV1);

impl External {
    /// Commit placement with the parent's frame even when the page has
    /// stopped painting. A pending picture carries the change on its commit.
    pub(super) fn place(&mut self, place: Bounds<i32>, opacity: u32, bind: impl FnOnce(&WlSurface) -> Control) -> bool {
        let moved = self.place != Some(place);
        let changed = self.opacity.as_ref().map_or(u32::MAX, |(value, _)| *value) != opacity;
        if !moved && !changed {
            return false;
        }
        if changed {
            let (value, control) = self.opacity.get_or_insert_with(|| (u32::MAX, bind(&self.surface)));
            *value = opacity;
            if !moved && matches!(control, Control::Unavailable) {
                return false;
            }
        }
        self.sub.set_sync();
        if let Some((_, control)) = &mut self.opacity {
            match control {
                Control::Modifier(modifier) if changed => modifier.set_multiplier(opacity),
                Control::Shade(shade) => shade.update(place.size, opacity, changed),
                _ => {}
            }
        }
        if moved {
            self.sub.set_position(place.origin.x, place.origin.y);
            self.viewport.set_destination(place.size.width, place.size.height);
            self.place = Some(place);
        }
        if !self.frames.waiting() && self.pending.is_none() {
            self.surface.commit();
        }
        true
    }
}

pub(super) enum Control {
    Modifier(WpAlphaModifierSurfaceV1),
    Shade(Box<Shade>),
    Unavailable,
}

impl Control {
    pub(super) fn bind(g: &Globals, parent: &WlSurface) -> Self {
        if let Ok(manager) = g.registry.bind::<WpAlphaModifierV1, _, _>(&g.qh, 1..=1, ()) {
            let modifier = manager.get_surface(parent, &g.qh, ());
            manager.destroy();
            return Self::Modifier(modifier);
        }
        let (Some(subs), Some(viewporter)) = (&g.subcompositor, &g.viewporter) else { return Self::Unavailable };
        let Ok(manager) = g.registry.bind::<WpSinglePixelBufferManagerV1, _, _>(&g.qh, 1..=1, ()) else { return Self::Unavailable };
        // This child stays synchronized with the picture. Its default
        // position is (0, 0), above the picture, with no input of its own.
        let surface = g.compositor.create_surface(&g.qh, ());
        let sub = subs.get_subsurface(&surface, parent, &g.qh, ());
        let viewport = viewporter.get_viewport(&surface, &g.qh, ());
        let region = g.compositor.create_region(&g.qh, ());
        surface.set_input_region(Some(&region));
        region.destroy();
        Self::Shade(Box::new(Shade { surface, sub, viewport, manager, qh: g.qh.clone(), buffer: None, size: None }))
    }
}

impl Drop for Control {
    fn drop(&mut self) {
        // Wayland requires the modifier to go before the surface it affects.
        match self {
            Self::Modifier(modifier) => modifier.destroy(),
            Self::Shade(shade) => {
                shade.viewport.destroy();
                shade.sub.destroy();
                shade.surface.destroy();
                if let Some(buffer) = shade.buffer.take() {
                    buffer.destroy();
                }
                shade.manager.destroy();
            }
            Self::Unavailable => {}
        }
    }
}

/// Older compositors can stretch one translucent black pixel over the
/// picture. This gives the same result as blending onto a black background.
pub(super) struct Shade {
    surface: WlSurface,
    sub: WlSubsurface,
    viewport: WpViewport,
    manager: WpSinglePixelBufferManagerV1,
    qh: QueueHandle<WaylandClientStatePtr>,
    buffer: Option<WlBuffer>,
    size: Option<Size<i32>>,
}

impl Shade {
    fn update(&mut self, size: Size<i32>, opacity: u32, changed: bool) {
        let resized = self.size != Some(size);
        if resized {
            self.viewport.set_destination(size.width, size.height);
            self.size = Some(size);
        }
        if changed {
            let pixel = (opacity != u32::MAX).then(|| self.manager.create_u32_rgba_buffer(0, 0, 0, u32::MAX - opacity, &self.qh, ()));
            self.surface.attach(pixel.as_ref(), 0, 0);
            self.surface.damage_buffer(0, 0, 1, 1);
            if let Some(old) = std::mem::replace(&mut self.buffer, pixel) {
                old.destroy();
            }
        }
        if resized || changed {
            self.surface.commit();
        }
    }
}
