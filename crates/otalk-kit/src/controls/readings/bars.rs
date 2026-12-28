//! Meter segments share the native status bar's recessed track.

use olo_kit::{
    Bounds, Painter, Pixels,
    palette::Palette,
    point, px, style, theme,
    widgets::{WARNING_AMBER, level_bar},
};

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub(super) enum Mode {
    Level,
    Steps(u32),
    Audio,
}

impl Mode {
    pub(super) fn new(steps: Option<u64>, audio: bool) -> Self {
        match (steps, audio) {
            (_, true) => Self::Audio,
            (Some(n @ 2..=64), false) => Self::Steps(n as u32),
            _ => Self::Level,
        }
    }

    pub(super) fn paint(self, g: &mut Painter, bounds: Bounds<Pixels>, share: f32) {
        let p = theme::palette();
        let slate = style::neutral_bar(&p);
        let inner = style::inset(g, bounds, 2.);
        if inner.size.width <= px(0.) || inner.size.height <= px(0.) {
            return;
        }
        let scale = g.scale_factor();
        let width = (f32::from(inner.size.width) * scale).round() as u32;
        let Some(cells) = Cells::fit(self, width, scale) else {
            level_bar(g, bounds, share, Some(slate), &p);
            return;
        };
        level_bar(g, bounds, 0., Some(slate), &p);
        let x = |at: u32| inner.left() + px(at as f32 / scale);
        let block = |left, right| Bounds::from_corners(point(x(left), inner.top()), point(x(right), inner.bottom()));
        let quiet = slate.opacity(0.23);
        for i in 0..cells.count {
            let (left, split, right) = cells.edges(i, share);
            if split > left {
                let ink = if self == Self::Audio { style::c(cells.level_color(i, &p)) } else { slate };
                style::fill_rect(g, block(left, split), ink);
            }
            if right > split {
                style::fill_rect(g, block(split, right), quiet);
            }
        }
    }
}

// Positions are whole device pixels. Only the cells share the rounding
// remainder, so the gaps stay even and the last cell meets the edge.
struct Cells {
    count: u32,
    gap: u32,
    room: u32,
}

impl Cells {
    fn fit(mode: Mode, width: u32, scale: f32) -> Option<Self> {
        let mut gap = style::line_pixels(scale) as u32;
        let count = match mode {
            Mode::Level => return None,
            Mode::Steps(n) => {
                if width < n * (5. * scale).ceil() as u32 + (n - 1) * gap {
                    return None;
                }
                n
            }
            Mode::Audio => {
                // Groups of twenty place the 75% and 90% transitions
                // between cells, independent of the current volume.
                let n = 20 * ((width as f32 / (120. * scale)) as u32).clamp(1, 3);
                if width < n * (gap + 1) {
                    gap = 0;
                }
                n
            }
        };
        Some(Self { count, gap, room: width - (count - 1) * gap })
    }

    fn edges(&self, i: u32, share: f32) -> (u32, u32, u32) {
        let edge = |n: u32| (u64::from(n) * u64::from(self.room) / u64::from(self.count)) as u32 + i * self.gap;
        let (left, right) = (edge(i), edge(i + 1));
        let filled = (share * self.count as f32 - i as f32).clamp(0., 1.);
        (left, left + ((right - left) as f32 * filled).round() as u32, right)
    }

    fn level_color(&self, i: u32, p: &Palette) -> [u8; 4] {
        match 100 * i / self.count {
            0..75 => p.success,
            75..90 => WARNING_AMBER,
            _ => p.failure,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn steps_need_five_points_each_after_the_gaps() {
        for steps in [None, Some(0), Some(1), Some(65), Some(u64::MAX)] {
            assert_eq!(Mode::new(steps, false), Mode::Level);
        }
        for scale in [1., 1.25, 1.5, 1.75, 2.] {
            let gap = style::line_pixels(scale) as u32;
            let minimum = (5. * scale).ceil() as u32;
            for count in [2u32, 6, 64] {
                let mode = Mode::new(Some(u64::from(count)), false);
                let exact = count * minimum + (count - 1) * gap;
                assert!(Cells::fit(mode, exact - 1, scale).is_none());
                for width in [exact, exact + 7, exact + 119] {
                    let cells = Cells::fit(mode, width, scale).unwrap();
                    let mut end = 0;
                    for i in 0..count {
                        let (left, split, right) = cells.edges(i, 1. / count as f32);
                        assert_eq!(left, if i == 0 { 0 } else { end + gap });
                        assert!(right - left >= minimum);
                        assert_eq!(split, if i == 0 { right } else { left });
                        end = right;
                    }
                    assert_eq!(end, width);
                }
            }
        }
    }

    #[test]
    fn audio_thresholds_stay_fixed_across_widths_and_channel_levels() {
        let p = Palette::light();
        for width in [7, 142, 281, 509] {
            let cells = Cells::fit(Mode::new(None, true), width, 1.).unwrap();
            let n = cells.count;
            assert_eq!(cells.level_color(3 * n / 4 - 1, &p), p.success);
            assert_eq!(cells.level_color(3 * n / 4, &p), WARNING_AMBER);
            assert_eq!(cells.level_color(9 * n / 10 - 1, &p), WARNING_AMBER);
            assert_eq!(cells.level_color(9 * n / 10, &p), p.failure);
            assert_eq!(cells.edges(n - 1, 1.).1, width);
            for i in 0..n {
                let (left, split, right) = cells.edges(i, 0.46);
                assert_eq!(cells.edges(i, 0.).1, left);
                assert!(left <= split && split <= right && right <= width);
                if split > left {
                    assert_eq!(cells.level_color(i, &p), p.success);
                }
            }
        }
    }
}
