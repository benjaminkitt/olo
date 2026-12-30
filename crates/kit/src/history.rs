//! Back and Forward through where an app has been (Ben, 2026-11-20:
//! "navigate forward and back should work in passwords app (and every
//! app for that matter)"). A place is whatever the app says it is (a
//! folder; an item, with the search it was found by; a panel), visited
//! as the person goes there; Back and Forward go along the visits
//! without being visits themselves, as a browser's and BeOS's
//! NetPositive's do, and a visit after going back drops what was ahead.
//!
//! An app keeps one `History` of its places, shows Go ▸ Back and Forward
//! (`go_items`: the commands `back` and `forward`, dimmed where there's
//! nowhere to go, their keys every app's in `app_keys`: ⌘[ and ⌘] on a
//! Mac, Alt+← and Alt+→ on Windows), and takes the mouse's back and
//! forward buttons on its window's root
//! (`MouseButton::Navigate(NavigationDirection::Back)`, as Tracker's
//! folder windows do), each going where its command goes.
//!
//! Where a place can go away while it is in the history (a tab closed, a
//! host disconnected), `step` and `can_step` take what says whether a
//! place is still there, and pass over the ones that aren't. `places`
//! and `with_places` are for keeping a history across a reload.

use crate::Menu;

/// The places an app has shown, and which of them it shows now.
#[derive(Clone, Debug)]
pub struct History<T> {
    places: Vec<T>,
    at: usize,
}

/// The most places kept: the oldest go first.
pub const MOST: usize = 100;

impl<T: Clone + PartialEq> History<T> {
    /// A history starting `here`.
    pub fn new(here: T) -> Self {
        History { places: vec![here], at: 0 }
    }

    /// Where it is now.
    pub fn here(&self) -> &T {
        &self.places[self.at]
    }

    /// The person went to `place` (not by Back or Forward): what was ahead
    /// is let go; going where it already is isn't another visit.
    pub fn visit(&mut self, place: T) {
        if self.places[self.at] == place {
            return;
        }
        self.places.truncate(self.at + 1);
        self.places.push(place);
        if self.places.len() > MOST {
            self.places.remove(0);
        }
        self.at = self.places.len() - 1;
    }

    /// The place shown changed in itself (a search typed in it, a list
    /// scrolled) without the person going anywhere: kept as it is now, so
    /// Back to it comes back to that.
    pub fn update(&mut self, place: T) {
        self.places[self.at] = place;
    }

    /// Follow a rename in past and future visits. If adjacent visits now
    /// lead to the same place, keep one and leave the cursor on its place.
    pub fn remap(&mut self, change: impl FnMut(&mut T)) {
        self.places.iter_mut().for_each(change);
        let merged = self.places[..=self.at].windows(2).filter(|pair| pair[0] == pair[1]).count();
        self.at -= merged;
        self.places.dedup();
    }

    pub fn can_back(&self) -> bool {
        self.at > 0
    }

    pub fn can_forward(&self) -> bool {
        self.at + 1 < self.places.len()
    }

    /// The place before, now here; none at the first.
    pub fn back(&mut self) -> Option<T> {
        self.go(-1)
    }

    /// The place after, now here; none at the last.
    pub fn forward(&mut self) -> Option<T> {
        self.go(1)
    }

    /// `by` places along (back when negative), now here.
    pub fn go(&mut self, by: isize) -> Option<T> {
        let to = self.at.checked_add_signed(by).filter(|&i| i < self.places.len())?;
        self.at = to;
        Some(self.places[to].clone())
    }

    /// The nearest place back (`by` negative) or forward that `still` is
    /// there, now here: the ones that are gone are passed over (and kept:
    /// a host comes back). None, and it stays where it is, where there
    /// is none.
    pub fn step(&mut self, by: isize, still: impl Fn(&T) -> bool) -> Option<T> {
        let to = self.nearest(by, still)?;
        self.at = to;
        Some(self.places[to].clone())
    }

    /// Whether `step` that way would go anywhere.
    pub fn can_step(&self, by: isize, still: impl Fn(&T) -> bool) -> bool {
        self.nearest(by, still).is_some()
    }

    fn nearest(&self, by: isize, still: impl Fn(&T) -> bool) -> Option<usize> {
        if by < 0 { (0..self.at).rev().find(|&i| still(&self.places[i])) } else { (self.at + 1..self.places.len()).find(|&i| still(&self.places[i])) }
    }

    /// Every place, oldest first, and which of them it is at: what to
    /// save, for `with_places` to make it again.
    pub fn places(&self) -> (&[T], usize) {
        (&self.places, self.at)
    }

    /// A history of `places`, at the `at`th (the last, if there is no
    /// such); none of no places.
    pub fn with_places(mut places: Vec<T>, at: usize) -> Option<Self> {
        if places.len() > MOST {
            places.drain(..places.len() - MOST);
        }
        let last = places.len().checked_sub(1)?;
        Some(History { at: at.min(last), places })
    }
}

/// Back and Forward, for an app's Go menu: the commands `back` and
/// `forward` (their keys every app's, `app_keys`), dimmed where there's
/// nowhere to go.
pub fn go_items(menu: Menu, can_back: bool, can_forward: bool) -> Menu {
    // (⌘[ and ⌘] declared, as every app's own keys are: the profile's
    // platform gives them their keys there, Alt+← and Alt+→ on Windows.)
    menu.item("Back", "back").key("[").enabled(can_back).item("Forward", "forward").key("]").enabled(can_forward)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Back and Forward go along the visits without being visits; a
    /// visit after going back lets go of what was ahead; the same place
    /// twice is one visit; an update changes where it is, not how many.
    #[test]
    fn back_and_forward_go_along_the_visits() {
        let mut h = History::new("all");
        assert!(!h.can_back() && !h.can_forward());
        h.visit("github");
        h.visit("github");
        h.visit("aws");
        assert_eq!(h.back(), Some("github"));
        assert_eq!(h.back(), Some("all"));
        assert_eq!(h.back(), None);
        assert_eq!(h.forward(), Some("github"));
        assert!(h.can_back() && h.can_forward());
        h.visit("mail");
        assert!(!h.can_forward());
        assert_eq!(h.back(), Some("github"));
        h.update("github, searched");
        assert_eq!(h.forward(), Some("mail"));
        assert_eq!(h.back(), Some("github, searched"));
        assert_eq!(h.here(), &"github, searched");
    }

    /// A place that is gone is passed over, either way, and where
    /// nothing is left that way it stays where it is; what was saved
    /// comes back as it was.
    #[test]
    fn places_that_are_gone_are_passed_over() {
        let mut h = History::new("a");
        for p in ["b", "c", "d"] {
            h.visit(p);
        }
        let still = |p: &&str| *p != "c" && *p != "a";
        assert_eq!(h.step(-1, still), Some("b"));
        assert!(!h.can_step(-1, still));
        assert_eq!((h.step(-1, still), *h.here()), (None, "b"));
        assert_eq!(h.step(1, still), Some("d"));
        let (places, at) = h.places();
        let mut again = History::with_places(places.to_vec(), at).unwrap();
        assert_eq!((*again.here(), again.back()), ("d", Some("c")));
        assert!(History::<u8>::with_places(Vec::new(), 0).is_none());
    }

    /// The oldest go first past the most kept.
    #[test]
    fn it_keeps_the_last_hundred() {
        let mut h = History::new(0);
        for i in 1..=150 {
            h.visit(i);
        }
        let mut n = 0;
        while h.back().is_some() {
            n += 1;
        }
        assert_eq!(n, MOST - 1);
        assert_eq!(h.here(), &51);
    }
}
