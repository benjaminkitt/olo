//! Cursor motion uses the pane's own colours and at most six quads.
//! The live cursor always stays over the cell that accepts input.

use super::{Bounds, Hsla, Metrics, Painter, Rgb, hsla, point, px, size};
use crate::settings::{CursorEffect, MotionStyle};
use std::{
    cell::Cell,
    time::{Duration, Instant},
};

type Position = (u16, u16);

/// Only the next painted selection can receive this copy feedback. The
/// renderer keeps a frame number and a deadline, never the copied text.
#[derive(Default)]
pub(super) struct CopyPulse(Cell<Option<CopyStart>>);

#[derive(Clone, Copy)]
struct CopyStart {
    owner: u64,
    revision: Option<u64>,
    since: Instant,
    duration: Duration,
}

impl CopyPulse {
    pub(super) fn start(&self, owner: u64, since: Instant, duration: Duration) {
        self.0.set((owner != 0 && !duration.is_zero()).then_some(CopyStart { owner, revision: None, since, duration }));
    }

    fn progress(&self, now: Instant, owner: u64, revision: u64, active: bool) -> Option<f32> {
        let mut pulse = self.0.get()?;
        let elapsed = now.saturating_duration_since(pulse.since);
        if !active || owner != pulse.owner || elapsed >= pulse.duration || pulse.revision.is_some_and(|old| old != revision) {
            self.0.set(None);
            return None;
        }
        if pulse.revision.is_none() {
            pulse.revision = Some(revision);
            self.0.set(Some(pulse));
        }
        Some(elapsed.as_secs_f32() / pulse.duration.as_secs_f32())
    }

    pub(super) fn paint(&self, g: &mut Painter, frame: &crate::frame::Frame, active: bool, origin: (f32, f32), m: &Metrics, tint: Hsla) {
        if self.0.get().is_none() {
            return;
        }
        let Some(t) = self.progress(Instant::now(), frame.owner, frame.revision, active) else { return };
        let (cw, ch) = m.cell;
        let rows = frame.order.iter().enumerate().filter_map(|(r, id)| Some((r, frame.rows.get(id)?.row.selection?)));
        let count = rows.clone().count();
        if count == 0 {
            self.0.set(None);
            return;
        }
        let strength = if count > 12 { 0.16 } else { 0.26 };
        let color = tint.opacity(strength * (5. * t).min(1.) * (5. * (1. - t)).min(1.));
        for (r, (first, last)) in rows {
            let width = f32::from(last.saturating_sub(first)) + 1.;
            let extent = (width * 0.2).clamp(1., 8.);
            let center = t * (width + 2. * extent) - extent;
            for (from, to, a, b) in [(center - extent, center, 0., 1.), (center, center + extent, 1., 0.)] {
                let (x1, x2) = (from.max(0.), to.min(width));
                if x2 <= x1 {
                    continue;
                }
                let stop = |x: f32, pos| olo_kit::linear_color_stop(color.opacity(a + (b - a) * (x - from) / extent), pos);
                let fill = olo_kit::linear_gradient(100., stop(x1, 0.), stop(x2, 1.));
                let p = point(px(origin.0 + (f32::from(first) + x1) * cw), px(origin.1 + r as f32 * ch));
                g.paint_quad(olo_kit::fill(Bounds::new(p, size(px((x2 - x1) * cw), px(ch))), fill));
            }
        }
        g.paint_again_within(0.);
    }
}

/// A glide follows short moves within one row. Resizing, switching panes,
/// wrapping to a new line or hiding the cursor takes effect immediately.
#[derive(Default)]
pub(super) struct Glide(Cell<Option<Slide>>);

#[derive(Clone, Copy)]
struct Slide {
    owner: u64,
    at: Position,
    cell: (f32, f32),
    since: Duration,
    offset: f32,
    style: MotionStyle,
}

impl Glide {
    pub(super) fn offset(&self, now: Duration, owner: u64, at: Option<Position>, cell: (f32, f32), style: Option<MotionStyle>) -> Option<f32> {
        let Some((at, style)) = at.zip(style) else {
            self.0.set(None);
            return None;
        };
        let duration = style.duration();
        let previous = self.0.get().filter(|s| s.owner == owner && s.style == style && s.cell == cell && s.at.1 == at.1 && s.at.0.abs_diff(at.0) <= 3);
        let slide = match previous {
            Some(old) if old.at == at => old,
            _ => {
                let offset = previous.map_or(0., |s| (f32::from(s.at.0) - f32::from(at.0)) * cell.0);
                Slide { owner, at, cell, since: now, offset, style }
            }
        };
        self.0.set(Some(slide));
        if slide.offset == 0. {
            return None;
        }
        let elapsed = now.saturating_sub(slide.since);
        if elapsed >= duration {
            return None;
        }
        Some(slide.offset * (1. - style.travel(elapsed.as_secs_f32() / duration.as_secs_f32())))
    }
}

/// The last visible caret in one window. Unfocused panes never replace it.
#[derive(Default)]
pub struct FocusTrail(Cell<Option<(u64, (f32, f32))>>);

impl FocusTrail {
    pub(super) fn clear(&self) {
        self.0.set(None);
    }

    pub(super) fn arrival(&self, owner: u64, at: Position, origin: (f32, f32), cell: (f32, f32)) -> Option<(f32, f32)> {
        let position = (origin.0 + f32::from(at.0) * cell.0, origin.1 + f32::from(at.1) * cell.1);
        let (old, from) = self.0.replace(Some((owner, position)))?;
        (old != owner && from != position).then(|| ((from.0 - origin.0) / cell.0, (from.1 - origin.1) / cell.1))
    }
}

#[derive(Default)]
pub(super) struct Track(Cell<Option<Motion>>);

#[derive(Clone, Copy)]
struct Motion {
    owner: u64,
    from: (f32, f32),
    to: Position,
    since: Duration,
    effect: CursorEffect,
}

pub(super) struct Step {
    movement: Motion,
    elapsed: f32,
}

impl Track {
    pub(super) fn step(&self, now: Duration, owner: u64, at: Option<Position>, choice: Option<(CursorEffect, Duration)>, arrival: Option<(f32, f32)>) -> Option<Step> {
        let Some((to, (effect, duration))) = at.zip(choice).filter(|(_, (_, duration))| !duration.is_zero()) else {
            self.0.set(None);
            return None;
        };
        let previous = self.0.get().filter(|last| last.owner == owner && last.effect == effect);
        let cell = |(x, y): Position| (f32::from(x), f32::from(y));
        let movement = match (arrival, previous) {
            (None, Some(last)) if last.to == to => last,
            (from, last) => Motion { owner, from: from.unwrap_or_else(|| cell(last.map_or(to, |last| last.to))), to, since: now, effect },
        };
        self.0.set(Some(movement));
        let elapsed = now.saturating_sub(movement.since);
        if movement.from == cell(to) || elapsed >= duration {
            return None;
        }
        Some(Step { movement, elapsed: elapsed.as_secs_f32() / duration.as_secs_f32() })
    }
}

impl Step {
    pub(super) fn paint(&self, g: &mut Painter, origin: (f32, f32), m: &Metrics, cursor: Hsla, palette: &[Rgb; 16]) {
        let snap = |value: f32| (value * m.scale).round() / m.scale;
        let (cw, ch) = m.cell;
        self.marks(cursor, palette, |x, y, w, h, colour| {
            let left = snap(origin.0 + (x - w * 0.5) * cw);
            let top = snap(origin.1 + (y - h * 0.5) * ch);
            let width = snap(w * cw).max(1.0 / m.scale);
            let height = snap(h * ch).max(1.0 / m.scale);
            let bounds = Bounds::new(point(px(left), px(top)), size(px(width), px(height)));
            g.paint_quad(olo_kit::fill(bounds, colour).corner_radii(px(width.min(height) * 0.35)));
        });
        g.paint_again_within(0.0);
    }

    fn marks(&self, cursor: Hsla, palette: &[Rgb; 16], mut draw: impl FnMut(f32, f32, f32, f32, Hsla)) {
        use CursorEffect::*;
        let Motion { from, to, effect, .. } = self.movement;
        let t = self.elapsed;
        let fade = 1.0 - t;
        let (x, y) = (f32::from(to.0) + 0.5, f32::from(to.1) + 0.5);
        let (dx, dy) = (from.0 - f32::from(to.0), from.1 - f32::from(to.1));
        // A wrap or jump across the screen leaves a short trail too.
        let length = (dx.abs().max(dy.abs()) / 3.0).max(1.0);
        let (dx, dy) = (dx / length, dy / length);
        match effect {
            Warp => draw(x + dx * fade * fade, y + dy * fade * fade, fade, 1.0, cursor.opacity(0.42 * fade)),
            Sweep => draw(x + t - 0.5, y, 0.23, 1.0, cursor.opacity(0.65 * fade)),
            BlazeNoTrail => draw(x, y - 0.25 * t, 1.0 + t, 1.0 + 0.5 * t, hsla(palette[3]).opacity(0.45 * fade)),
            Frozen => draw(x + dx, y + dy, 0.9, fade, hsla(palette[14]).opacity(0.45 * fade)),
            Comet | Blaze | BlazeTapered | Rainbow | Gradient => {
                for (i, hue) in [1, 3, 2, 6, 4, 5].into_iter().enumerate() {
                    let distance = (i + 1) as f32 / 6.0;
                    let tail = 1.0 - distance * 0.8;
                    let (w, h, colour) = match effect {
                        Comet => (0.7 * tail, 0.35 * tail, cursor),
                        Blaze | BlazeTapered => (0.45, if effect == Blaze { 0.8 } else { tail }, hsla(palette[if i < 3 { 11 } else { 9 }])),
                        Rainbow => (0.4, 0.55, hsla(palette[hue])),
                        _ => (0.45, 0.75, cursor.blend(hsla(palette[6]).alpha(distance))),
                    };
                    draw(x + dx * fade * distance, y + dy * fade * distance, w, h, colour.opacity(0.5 * tail * fade));
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use CursorEffect::*;

    #[test]
    fn a_copy_pulse_stops_on_timeout_blur_or_a_different_selection() {
        let pulse = CopyPulse::default();
        let t = Instant::now();
        let ms = Duration::from_millis;
        pulse.start(1, t, ms(100));
        assert_eq!(pulse.progress(t + ms(50), 1, 7, true), Some(0.5));
        assert_eq!(pulse.progress(t + ms(100), 1, 7, true), None);
        for (owner, revision, active) in [(1, 7, false), (2, 7, true), (1, 8, true)] {
            pulse.start(1, t, ms(100));
            assert_eq!(pulse.progress(t, 1, 7, true), Some(0.));
            assert_eq!(pulse.progress(t + ms(5), owner, revision, active), None);
            assert_eq!(pulse.progress(t + ms(10), 1, 7, true), None);
        }
        pulse.start(1, t, Duration::ZERO);
        assert_eq!(pulse.progress(t, 1, 7, true), None);
    }

    #[test]
    fn a_cursor_springs_once_and_cannot_resume_a_suppressed_move() {
        let glide = Glide::default();
        let natural = Some(MotionStyle::Natural);
        let step = |ms, col, style| glide.offset(Duration::from_millis(ms), 1, Some((col, 0)), (10., 18.), style);
        assert_eq!(step(0, 1, natural), None);
        assert_eq!(step(1, 4, natural), Some(-30.));
        let peak = step(115, 4, natural).unwrap();
        assert!(peak > 1. && peak < 1.4);
        assert_eq!(step(201, 4, natural), None);
        assert_eq!(step(210, 2, natural), Some(20.));
        assert_eq!(step(230, 2, None), None);
        assert_eq!(step(240, 2, natural), None);
        assert_eq!(step(250, 3, natural), Some(-10.));
        assert_eq!(step(260, 3, Some(MotionStyle::Snappy)), None);
    }

    #[test]
    fn glide_has_a_deadline_and_never_crosses_a_wrap_blur_or_new_grid() {
        let glide = Glide::default();
        let step = |ms, owner, at, width| glide.offset(Duration::from_millis(ms), owner, at, (width, 16.), Some(MotionStyle::Snappy));
        assert_eq!(step(0, 1, Some((3, 0)), 8.), None);
        assert_eq!(step(1, 1, Some((4, 0)), 8.), Some(-8.));
        assert_eq!(step(51, 1, Some((4, 0)), 8.), Some(-2.));
        assert_eq!(step(101, 1, Some((4, 0)), 8.), None);
        assert_eq!(step(110, 1, Some((8, 0)), 8.), None);
        assert_eq!(step(120, 1, Some((7, 1)), 8.), None);
        assert_eq!(step(130, 1, Some((6, 1)), 9.), None);
        assert_eq!(step(140, 2, Some((5, 1)), 9.), None);
        assert_eq!(step(150, 2, Some((4, 1)), 9.), Some(9.));
        assert_eq!(step(160, 2, None, 9.), None);
        assert_eq!(step(170, 2, Some((3, 1)), 9.), None);
        assert_eq!(glide.offset(Duration::ZERO, 2, Some((2, 1)), (9., 16.), None), None);
    }

    #[test]
    fn motion_runs_only_after_a_move_and_stops_on_blur_or_replacement() {
        let track = Track::default();
        let ms = Duration::from_millis;
        let choice = Some((Warp, ms(100)));
        assert!(track.step(ms(0), 1, Some((1, 1)), choice, None).is_none());
        assert!(track.step(ms(1), 1, Some((2, 1)), choice, None).is_some());
        assert!(track.step(ms(100), 1, Some((2, 1)), choice, None).is_some());
        assert!(track.step(ms(101), 1, Some((2, 1)), choice, None).is_none());
        assert!(track.step(ms(110), 1, None, choice, None).is_none());
        assert!(track.step(ms(120), 1, Some((9, 2)), choice, None).is_none());
        assert!(track.step(ms(130), 2, Some((8, 2)), choice, None).is_none());
        assert!(track.step(ms(140), 2, Some((7, 2)), None, None).is_none());
        assert!(track.step(ms(150), 2, Some((6, 2)), Some((Warp, Duration::ZERO)), None).is_none());
    }

    #[test]
    fn returning_to_a_stationary_pane_draws_one_trail_then_stops() {
        let trail = FocusTrail::default();
        let (left, right) = (Track::default(), Track::default());
        let ms = Duration::from_millis;
        let enter = |track: &Track, at, id, x| {
            let caret = (0, 0);
            let from = trail.arrival(id, caret, (x, 0.), (8., 16.));
            track.step(ms(at), id, Some(caret), Some((Sweep, ms(100))), from)
        };
        assert!(enter(&left, 0, 1, 0.).is_none());
        assert!(enter(&right, 5000, 2, 160.).is_some());
        assert!(enter(&right, 5100, 2, 160.).is_none());
        assert!(enter(&left, 8000, 1, 0.).is_some());
        assert!(enter(&left, 8100, 1, 0.).is_none());
        trail.clear();
        assert!(enter(&right, 12000, 2, 160.).is_none());
    }

    #[test]
    fn every_effect_stays_near_the_new_cell_after_long_jumps() {
        for effect in [Warp, Sweep, Comet, Blaze, BlazeTapered, BlazeNoTrail, Rainbow, Gradient, Frozen] {
            let movement = Motion { owner: 1, from: (f32::from(u16::MAX), 0.), to: (2, 200), since: Duration::ZERO, effect };
            let mut count = 0;
            let palette = [Rgb::new(0, 0, 0); 16];
            Step { movement, elapsed: 0.3 }.marks(hsla(palette[0]), &palette, |x, y, w, h, colour| {
                count += 1;
                assert!((x - 2.5).abs() <= 3.0 && (y - 200.5).abs() <= 3.0);
                assert!(w > 0.0 && h > 0.0 && colour.a > 0.0 && colour.a < 1.0);
            });
            assert!((1..=6).contains(&count));
        }
    }
}
