//! The fork's own code (benjaminkitt/olo), kept apart from upstream's
//! (benmyles/olo) so that merging upstream touches as little as
//! possible. What each module does, and where it hooks into upstream's
//! code, is in FORK.md at the repository's root.

pub mod app_shortcuts;
pub mod dismiss;
pub mod frozen;
pub mod lock_display;
pub mod settings;
pub mod shortcuts_inhibit;
pub mod workspace_swipe;

#[cfg(test)]
pub(crate) mod test_client;
