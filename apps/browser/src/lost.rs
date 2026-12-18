//! What a window does when one of its profile's engine runs has gone.
//!
//! A window can hear of a run's end after it has opened a page on the
//! next run. It then puts away only what belonged to the lost run.

use crate::{closing::Closing, tabs::Tab};

/// What a window puts away for a lost engine run.
#[derive(Debug, PartialEq, Eq)]
pub struct Loss {
    /// The page it shows, with that page's prompt, upload and print.
    pub page: bool,
    /// The close check. The page it waits on will never answer.
    pub close: bool,
    /// The Save Download panel, which asks about a download of that run.
    pub save: bool,
}

impl Loss {
    /// `saving` is the engine run whose download the window's Save
    /// Download panel asks about, when it has one.
    pub fn of(tabs: &[Tab], selected: usize, closing: Option<&Closing>, saving: Option<u64>, run: u64) -> Self {
        // A window with nothing on another run has not gone on. It puts its page and
        // its close check away whichever tab they belong to, as it always did.
        let next = tabs.iter().any(|tab| tab.requested && !tab.on(run));
        let awaited = closing.and_then(Closing::awaited);
        Self { page: !next || tabs[selected].on(run), close: !next || awaited.is_some_and(|id| tabs.iter().any(|tab| tab.id == id && tab.on(run))), save: saving == Some(run) }
    }
}

/// Retires the tabs of engine run `run`. Each keeps its address and
/// shows `error`. A close under way keeps them as targets under their
/// new identities: they have no page left to ask and close with the rest.
pub fn retire(tabs: &mut [Tab], mut closing: Option<&mut Closing>, run: u64, error: &str) {
    for tab in tabs {
        let old = tab.id;
        if tab.lost(run, error)
            && let Some(batch) = closing.as_deref_mut()
        {
            batch.renamed(old, tab.id);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn page(run: u64) -> Tab {
        let mut tab = Tab::blank(1, 1);
        tab.committed = "http://one.test/".into();
        (tab.requested, tab.run, tab.view) = (true, run, 5);
        tab
    }

    /// Engine run 7 has gone. Some windows had already opened a page on run 8.
    #[test]
    fn a_window_puts_away_only_what_belonged_to_the_engine_run_that_went() {
        // Every page was on run 7, the ordinary order. The page and any close check go.
        let tabs = [page(7), page(7)];
        assert_eq!(Loss::of(&tabs, 0, None, None, 7), Loss { page: true, close: true, save: false });
        // The window shows a page of run 8. A background tab and the Save Download panel
        // are run 7's. The panel goes and the page stays.
        let tabs = [page(8), page(7)];
        assert_eq!(Loss::of(&tabs, 0, None, Some(7), 7), Loss { page: false, close: false, save: true });
        // An Open Page panel stays, and so does a Save Download panel that run 8 asked for.
        assert!(!Loss::of(&tabs, 0, None, None, 7).save && !Loss::of(&tabs, 0, None, Some(8), 7).save);
        // The window shows run 7's page beside a page of run 8. That page goes. An Open Page
        // panel stays, and so does a Save Download panel that run 8 asked for.
        assert_eq!(Loss::of(&tabs, 1, None, None, 7), Loss { page: true, close: false, save: false });
        assert_eq!(Loss::of(&tabs, 1, None, Some(8), 7), Loss { page: true, close: false, save: false });
    }
}
