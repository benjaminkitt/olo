//! Fingers swiped sideways on the touchpad change the workspace on the
//! display under the pointer, as on a Mac: fingers moving left show the
//! next workspace, moving right the previous one, the same steps as the
//! Next and Previous Workspace shortcuts (no wrapping round).
//!
//! How many fingers is the owner's choice, in Preferences ▸ Touchpad ▸
//! Gestures ("Switch workspaces with:" three fingers, the default, four,
//! or off; `fork.json`, `fork/settings.rs`). The compositor keeps every
//! swipe of that count for itself: the window under the pointer never
//! sees one. Swipes of other counts go to the window as before, where
//! the kit reads a sideways one as Back or Forward.
//!
//! Fork only (FORK.md). It hooks into input_handler.rs with one line at
//! the top of `on_gesture_swipe_begin` (after `stop_glide`),
//! `on_gesture_swipe_update`, `on_gesture_swipe_end` and the synthetic
//! `S::Swipe` arm, each returning early when the swipe is this one's.

use std::cell::Cell;

use smithay::utils::{Logical, Point};

use crate::state::{AnvilState, Backend};

/// The fingers that change workspaces, as chosen (0: none do).
pub fn fingers() -> u32 {
    super::settings::with(|s| u32::from(s.workspace_swipe))
}

/// How far the fingers must travel sideways, in points, for a swipe to
/// count: the kit's rule for Back and Forward (`SWIPE_TRAVEL` and
/// `swiped_to` in its Wayland client), so the two feel the same.
pub const TRAVEL: f64 = 80.0;

/// Which way a swipe moves.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Step {
    Next,
    Previous,
}

/// What a finished swipe of `fingers` that travelled `dx`, `dy` does,
/// when `chosen` fingers change workspaces: nothing unless it is that
/// many, not cancelled, far enough and mostly sideways (at least twice
/// as far across as down).
pub fn step(fingers: u32, chosen: u32, dx: f64, dy: f64, cancelled: bool) -> Option<Step> {
    if cancelled || chosen == 0 || fingers != chosen || dx.abs() < TRAVEL || dx.abs() < 2.0 * dy.abs() {
        return None;
    }
    Some(if dx < 0.0 { Step::Next } else { Step::Previous })
}

/// The workspace a step from `from` lands on, of `count`.
pub fn target(from: u32, step: Step, count: u32) -> u32 {
    let last = count.max(1) - 1;
    match step {
        Step::Next => from.saturating_add(1).min(last),
        Step::Previous => from.saturating_sub(1).min(last),
    }
}

thread_local! {
    /// How far the workspace swipe under way has gone, if there is one.
    static TRAVELLED: Cell<Option<(f64, f64)>> = const { Cell::new(None) };
    /// Its fingers (the choice can change mid-swipe; the swipe keeps the
    /// count it began with).
    static BEGUN: Cell<u32> = const { Cell::new(0) };
}

/// A swipe began. True when it is this one's, and the window mustn't
/// see it.
pub fn begin(fingers: u32) -> bool {
    let chosen = self::fingers();
    let ours = chosen != 0 && fingers == chosen;
    BEGUN.set(fingers);
    TRAVELLED.set(ours.then_some((0.0, 0.0)));
    ours
}

/// The fingers moved. True when the swipe is this one's.
pub fn update(delta: Point<f64, Logical>) -> bool {
    let Some((dx, dy)) = TRAVELLED.get() else { return false };
    TRAVELLED.set(Some((dx + delta.x, dy + delta.y)));
    true
}

/// The fingers lifted (or libinput cancelled the swipe). True when the
/// swipe was this one's; then, if it went far enough, the workspace
/// changes.
pub fn end<B: Backend>(state: &mut AnvilState<B>, cancelled: bool) -> bool {
    let Some((dx, dy)) = TRAVELLED.take() else { return false };
    let fingers = BEGUN.get();
    if let Some(step) = step(fingers, fingers, dx, dy, cancelled) {
        switch(state, step);
    }
    true
}

/// An agent's or a test's swipe (`SyntheticEvent::Swipe`): begun, moved
/// and ended at once. True when it was this one's.
pub fn synthetic<B: Backend>(state: &mut AnvilState<B>, fingers: u32, dx: f64, dy: f64) -> bool {
    if !begin(fingers) {
        return false;
    }
    update((dx, dy).into());
    end(state, false)
}

/// Show the next or previous workspace on the display under the pointer.
fn switch<B: Backend>(state: &mut AnvilState<B>, step: Step) {
    let at = state.pointer.current_location();
    let Some(output) = state.space.output_under(at).next().or_else(|| state.space.outputs().next()).cloned() else { return };
    let to = target(state.showing(&output), step, state.settings.workspace_count);
    state.switch_workspace_on(&output, to);
}

#[cfg(test)]
mod tests {
    use olo_fork_settings::ForkSettings;

    use super::*;

    fn choose(fingers: u8) {
        super::super::settings::give(Some(ForkSettings { workspace_swipe: fingers, ..Default::default() }));
    }

    #[test]
    fn three_fingers_sideways_step_through_workspaces() {
        assert_eq!(step(3, 3, -120.0, 10.0, false), Some(Step::Next));
        assert_eq!(step(3, 3, 120.0, -10.0, false), Some(Step::Previous));
        // Exactly the kit's travel counts.
        assert_eq!(step(3, 3, -TRAVEL, 0.0, false), Some(Step::Next));
    }

    #[test]
    fn short_steep_or_cancelled_swipes_do_nothing() {
        assert_eq!(step(3, 3, -79.0, 0.0, false), None);
        assert_eq!(step(3, 3, -120.0, 61.0, false), None);
        assert_eq!(step(3, 3, -120.0, 0.0, true), None);
    }

    #[test]
    fn other_finger_counts_are_left_to_the_window() {
        choose(3);
        assert_eq!(step(4, 3, -200.0, 0.0, false), None);
        assert_eq!(step(2, 3, -200.0, 0.0, false), None);
        assert!(!begin(4));
        assert!(!update((10.0, 0.0).into()));
        assert!(!begin(2));
    }

    #[test]
    fn a_three_finger_swipe_is_kept_from_begin_to_end() {
        choose(3);
        assert!(begin(3));
        assert!(update((-50.0, 3.0).into()));
        assert!(update((-50.0, 3.0).into()));
        assert_eq!(TRAVELLED.get(), Some((-100.0, 6.0)));
        // A four-finger swipe after it starts clean.
        assert!(!begin(4));
        assert_eq!(TRAVELLED.get(), None);
    }

    #[test]
    fn four_fingers_when_chosen_and_three_go_to_the_window() {
        choose(4);
        assert!(!begin(3));
        assert!(begin(4));
        assert_eq!(step(4, 4, -120.0, 0.0, false), Some(Step::Next));
        assert_eq!(step(3, 4, -120.0, 0.0, false), None);
    }

    #[test]
    fn off_leaves_every_swipe_to_the_window() {
        choose(0);
        assert!(!begin(3));
        assert!(!begin(4));
        assert!(!begin(0));
        assert_eq!(step(0, 0, -120.0, 0.0, false), None);
    }

    #[test]
    fn steps_stop_at_the_first_and_last_workspace() {
        assert_eq!(target(0, Step::Next, 4), 1);
        assert_eq!(target(3, Step::Next, 4), 3);
        assert_eq!(target(0, Step::Previous, 4), 0);
        assert_eq!(target(2, Step::Previous, 4), 1);
        assert_eq!(target(0, Step::Next, 1), 0);
        assert_eq!(target(0, Step::Next, 0), 0);
    }
}
