//! app_server and the kit draw controls with different painters.
//! They share the colours for each state of a control.

use super::{Palette, Rgba, WHITE, mix, tint};

pub struct Face {
    /// Top to bottom, or left to right on a vertical scroll bar.
    pub gradient: (Rgba, Rgba),
    pub border: Rgba,
    /// Top and left, then bottom and right, inside the border.
    pub bevel: (Rgba, Rgba),
}

pub struct Heading {
    pub gradient: (Rgba, Rgba),
    pub rule: Rgba,
    pub divider: Rgba,
    pub pressed: Rgba,
}

impl Palette {
    pub fn button_face(&self, pressed: bool, hovered: bool) -> Face {
        let base = self.control_background;
        let gradient = if pressed {
            if self.is_dark() {
                let hole = self.document_background;
                (hole, mix(hole, base, 0.25))
            } else {
                (self.shade(base, 1.24), self.shade(base, 1.14))
            }
        } else if hovered {
            (tint(base, 0.7), self.shade(base, 1.02))
        } else {
            (tint(base, 0.85), self.shade(base, 1.06))
        };
        let bevel = if !pressed {
            (self.shine, self.shade(base, 1.2))
        } else if self.is_dark() {
            ([0, 0, 0, 180], mix(base, self.panel_text, 0.22))
        } else {
            (self.shade(base, 1.38), self.shine)
        };
        Face { gradient, border: self.shade(self.panel_background, 1.6), bevel }
    }

    pub fn column_heading(&self) -> Heading {
        let bg = self.panel_background;
        Heading { gradient: (tint(bg, 0.8), self.shade(bg, 1.04)), rule: self.shade(bg, 1.45), divider: self.shade(bg, 1.3), pressed: self.shade(bg, 1.1) }
    }

    /// Track and the line along its near edge.
    pub fn scroll_track(&self) -> (Rgba, Rgba) {
        (self.shade(self.panel_background, 1.1), self.shade(self.panel_background, 1.35))
    }

    pub fn scroll_grip(&self) -> (Rgba, Rgba) {
        (self.shade(self.control_background, 1.3), self.shine)
    }

    pub fn scroll_arrow(&self, pressed: bool) -> Face {
        let base = self.control_background;
        let fill = if pressed { self.shade(base, 1.15) } else { tint(base, 0.9) };
        let bevel = if pressed { (self.shade(base, 1.3), self.shade(base, 1.05)) } else { (self.shine, self.shade(base, 1.18)) };
        Face { gradient: (fill, fill), border: self.shade(self.panel_background, 1.55), bevel }
    }

    pub fn scroll_thumb(&self, pressed: bool) -> Face {
        let base = self.control_background;
        let gradient = if self.is_dark() {
            // Keep a dark thumb lighter than the track even when pressed.
            (mix(base, self.panel_text, if pressed { 0.08 } else { 0.14 }), mix(base, self.panel_text, if pressed { 0.04 } else { 0.08 }))
        } else if pressed {
            (self.shade(base, 1.12), self.shade(base, 1.05))
        } else {
            (tint(base, 0.85), self.shade(base, 1.04))
        };
        let shine = if self.is_dark() { mix(base, WHITE, 0.24) } else { self.shine };
        Face { gradient, border: self.shade(self.panel_background, 1.55), bevel: (shine, self.shade(base, 1.18)) }
    }
}
