//! Vertical wheel steps in device pixels. Each report arrives in points
//! before the platform eases it across frames.

use std::sync::Arc;

#[derive(Debug, Eq, PartialEq)]
pub(crate) enum Rows {
    Fixed(i32),
    Starts(Arc<[i32]>),
}

impl Rows {
    pub(crate) fn measured(starts: Arc<[i32]>) -> Option<Self> {
        (starts.len() >= 2 && starts[0] == 0 && starts.windows(2).all(|pair| pair[1] > pair[0])).then_some(Self::Starts(starts))
    }

    pub(crate) fn valid(&self, view: i32, end: i32) -> bool {
        match self {
            Self::Fixed(p) => *p > 0 && view >= *p && end > 0 && end % *p == 0,
            Self::Starts(starts) => view > 0 && starts.last() == Some(&end),
        }
    }

    // Headless clients can request an exact distance, such as twenty rows.
    pub(crate) fn points(&self, carry: &mut f32, at: i32, distance: f32, view: i32, end: i32, scale: f32) -> i32 {
        let notch = crate::platform::wheel_notch();
        if distance.abs() <= notch || !distance.is_finite() {
            return self.turn(carry, at, distance, view, end, scale);
        }
        let span = view.saturating_mul((distance.abs() / notch).ceil() as i32);
        let next = self.step(at, (distance * scale).round() as i32, span, end, 1);
        if next == 0 || next == end || distance.signum() != carry.signum() {
            *carry = 0.;
        }
        next
    }

    // Keep the fraction of a high-resolution turn on the stage.
    pub(crate) fn turn(&self, carry: &mut f32, at: i32, distance: f32, view: i32, end: i32, scale: f32) -> i32 {
        if (distance > 0. && at >= end) || (distance < 0. && at <= 0) || !distance.is_finite() {
            *carry = 0.;
            return at;
        }
        let notch = crate::platform::wheel_notch();
        let turns = travel(carry, distance, notch);
        if turns == 0 {
            return at;
        }
        let step = (notch.copysign(distance) * scale).round() as i32;
        let next = self.advance(at, step, view, end, turns);
        if next == 0 || next == end {
            *carry = 0.;
        }
        next
    }

    pub(crate) fn detents(&self, at: i32, distance: f32, view: i32, end: i32, scale: f32) -> i32 {
        let notch = crate::platform::WHEEL_NOTCH;
        let turns = (distance.abs() / notch).round() as i32;
        let step = (notch.copysign(distance) * scale).round() as i32;
        self.advance(at, step, view, end, turns)
    }

    fn advance(&self, at: i32, step: i32, view: i32, end: i32, turns: i32) -> i32 {
        if let Self::Starts(starts) = self
            && turns > 1
        {
            // Each turn starts at the previous stop. Skip directly to the
            // end when even one row per turn would take us there.
            let edge = if step > 0 { end } else { 0 };
            let remaining = if step > 0 { starts.len() - starts.partition_point(|&y| y <= at) } else { starts.partition_point(|&y| y < at) };
            if turns as usize >= remaining {
                edge
            } else {
                let mut next = at;
                for _ in 0..turns {
                    next = self.step(next, step, view, end, 1);
                    if next == edge {
                        break;
                    }
                }
                next
            }
        } else {
            self.step(at, step, view, end, turns)
        }
    }

    // From a partial row a single step lands on the first edge ahead.
    fn step(&self, at: i32, distance: i32, view: i32, end: i32, turns: i32) -> i32 {
        if turns <= 0 || distance == 0 || !self.valid(view, end) {
            return at;
        }
        let forward = distance > 0;
        match self {
            Self::Fixed(p) => {
                let count = (distance.unsigned_abs() as f32 / *p as f32).round().clamp(1., (view / *p) as f32) as i32;
                let count = count.saturating_mul(turns);
                let index = if forward { (at / *p).saturating_add(count) } else { at / *p + i32::from(at % *p > 0) - count };
                index.clamp(0, end / *p) * *p
            }
            Self::Starts(starts) => {
                // Count from the row edge behind the direction of travel.
                // A glide can stop one pixel before the next row.
                let row = if forward { starts.partition_point(|&y| y <= at).saturating_sub(1) } else { starts.partition_point(|&y| y < at).min(starts.len() - 1) };
                let goal = starts[row].saturating_add(distance.clamp(-view, view));
                let i = starts.partition_point(|&y| y < goal);
                let nearest = match i {
                    0 => 0,
                    n if n == starts.len() => n - 1,
                    _ => {
                        let (lower, upper) = (goal - starts[i - 1], starts[i] - goal);
                        if upper < lower || upper == lower && forward { i } else { i - 1 }
                    }
                };
                if forward {
                    let first = (row + 1).min(starts.len() - 1);
                    let limit = starts.partition_point(|&y| y <= starts[row].saturating_add(view)).saturating_sub(1);
                    starts[nearest.min(limit).max(first)]
                } else {
                    let first = row.saturating_sub(1);
                    let limit = starts.partition_point(|&y| y < starts[row].saturating_sub(view));
                    starts[nearest.max(limit).min(first)]
                }
            }
        }
    }
}

fn travel(carry: &mut f32, by: f32, notch: f32) -> i32 {
    if by.signum() != carry.signum() {
        *carry = 0.;
    }
    // Count complete turns even when one report contains both a whole
    // turn and a fraction. Round away accumulated floating-point noise.
    *carry += by / notch;
    let count = (carry.abs() + 0.00001).floor();
    *carry -= count.copysign(by);
    count as i32
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pitch_is_constant_across_device_scales() {
        for (scale, pitch) in [(1_f32, 28), (1.25, 35), (1.5, 43), (1.75, 50), (2., 57)] {
            let rows = Rows::Fixed(pitch);
            let end = 6 * pitch;
            let next = |at, distance| rows.step(at, distance, 2 * pitch, end, 1);
            let notch = (48. * scale).round() as i32;
            assert_eq!(next(0, notch), 2 * pitch);
            assert_eq!(next(0, notch * 3), 2 * pitch);
            assert_eq!(next(pitch + 1, pitch), pitch * 2);
            assert_eq!(next(pitch - 1, -pitch), 0);
            assert_eq!(next(end, notch), end);
            assert_eq!(next(end, -notch), 4 * pitch);
            assert_eq!(next(0, -notch), 0);
            assert!(!rows.valid(pitch - 1, end));
        }
    }

    #[test]
    fn each_channel_has_its_own_measured_start() {
        let rows = Rows::measured(Arc::from([0, 44, 88, 135])).unwrap();
        let step = |at, distance| rows.step(at, distance, 38, 135, 1);
        assert_eq!(step(0, 48), 44);
        assert_eq!(step(44, 48), 88);
        assert_eq!(step(88, 48), 135);
        assert_eq!(step(135, 48), 135);
        assert_eq!(step(135, -48), 88);
        assert_eq!(step(135, -96), 88);
        assert_eq!(step(60, -48), 44);
        assert_eq!(step(60, 48), 88);
        assert!(!rows.valid(38, 130));
        assert!(Rows::measured(Arc::from([0, 0, 80])).is_none());
    }

    #[test]
    fn a_slow_notch_and_its_fractions_reach_the_same_row() {
        for notch in [12., 48., 192.] {
            let mut carry = 0.;
            assert_eq!(travel(&mut carry, notch, notch), 1);
            assert_eq!(travel(&mut carry, notch / 2., notch), 0);
            assert_eq!(travel(&mut carry, notch, notch), 1);
            assert_eq!(travel(&mut carry, notch / 2., notch), 1);
            assert_eq!(carry, 0.);
            assert_eq!(travel(&mut carry, 1.5 * notch, notch), 1);
            assert_eq!(carry, 0.5);
            assert_eq!(travel(&mut carry, 1.5 * notch, notch), 2);
            assert_eq!(carry, 0.);
        }
    }

    #[test]
    fn changing_wheel_speed_keeps_only_the_fraction_already_turned() {
        let mut carry = 0.;
        assert_eq!(travel(&mut carry, 96., 192.), 0);
        assert_eq!(travel(&mut carry, 6., 12.), 1);
        assert_eq!(travel(&mut carry, 6., 12.), 0);
    }

    #[test]
    fn partial_turns_follow_one_target_and_never_accumulate_at_the_edge() {
        for scale in [1_f32, 1.25, 1.5, 1.75, 2.] {
            let pitch = (28. * scale).round() as i32;
            let rows = Rows::Fixed(pitch);
            let mut carry = 0.;
            let mut next = |at, by| rows.turn(&mut carry, at, by, pitch * 2, pitch * 8, scale);
            let whole = next(0, 48.);
            assert_eq!(whole, pitch * 2);
            let mut at = 0;
            for _ in 0..120 {
                at = next(at, 0.4);
            }
            assert_eq!(at, whole);
            assert_eq!(next(at, -12.), at);
            assert_eq!(next(at, 12.), at);
            assert_eq!(next(at, 12.), at);
            assert_eq!(next(at, 24.), at + 2 * pitch);
            assert_eq!(next(0, -12.), 0);
            assert_eq!(next(0, 12.), 0);
        }
    }

    #[test]
    fn a_turn_and_a_half_moves_one_card_and_keeps_the_half() {
        for rows in [Rows::Fixed(36), Rows::measured(Arc::from([0, 44, 88, 132, 176])).unwrap()] {
            let (view, end) = match rows {
                Rows::Fixed(_) => (36, 144),
                _ => (51, 176),
            };
            for direction in [-1., 1.] {
                let start = if direction > 0. { 0 } else { end };
                let run = |parts: &[f32]| {
                    let mut carry = 0.;
                    let at = parts.iter().fold(start, |at, part| rows.turn(&mut carry, at, direction * part, view, end, 1.));
                    (at, carry)
                };
                // A high-resolution wheel can report 180 or three times 60 in value120.
                assert_eq!(run(&[72.]), run(&[24., 24., 24.]));
                assert_eq!(run(&[72., 24.]), run(&[48., 48.]));
                assert_eq!(run(&[24., 72.]), run(&[48., 48.]));
            }
        }
    }
}
