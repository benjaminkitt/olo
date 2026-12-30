//! Olo Doctor and Deskbar use the same list of ignored findings.
use olo_system::doctor_ignored::read;
pub use olo_system::doctor_ignored::{Ignored, all, load, path};
use std::io;

/// Ignore finding `id` (`on`), or stop.
pub fn set(id: &str, on: bool) -> io::Result<()> {
    let path = path();
    let old = read(&path)?;
    let new = old.with(id, on);
    if new == old {
        return Ok(());
    }
    olo_kit_base::store::write(&path, &serde_json::to_vec_pretty(&new)?)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Suggestions' list, from before, is read with Doctor's and written
    /// into it.
    #[test]
    fn the_two_lists_are_one() {
        let old: Ignored = serde_json::from_str(r#"{"doctor":["rtkit"],"suggestions":["tool:mise"]}"#).unwrap();
        assert_eq!(old.ids(), ["rtkit".to_owned(), "tool:mise".to_owned()].into());
        // Brought back, a suggestion leaves both lists.
        let new = old.with("tool:mise", false);
        assert_eq!(serde_json::to_string(&new).unwrap(), r#"{"doctor":["rtkit"]}"#);
        let new = old.with("brush-shell", true);
        assert_eq!(serde_json::to_string(&new).unwrap(), r#"{"doctor":["brush-shell","rtkit","tool:mise"]}"#);
    }
}
