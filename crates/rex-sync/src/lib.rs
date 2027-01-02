//! Files kept in step between this computer and a Rex host (TODO, "Files
//! from a host, and folders kept in step"; HACKING, Rex, "Files kept in
//! step"): what one side has (`Index`: each file's size, time, mode,
//! BLAKE3, and its content-defined chunks), the cheapest recipe for each
//! file the other side lacks or holds in another form, and the wire
//! between them. Built by `olo-rex-link sync` on a host and by the app.

#[cfg(test)]
#[path = "../../../tools/dev/test_dir.rs"]
mod test_dir;

/// A test can pass owned paths to workers. Keep their common parent until the test ends.
#[cfg(test)]
fn scratch_dirs() -> impl Fn(&str) -> std::path::PathBuf {
    let root = test_dir::new("sync-");
    move |name| {
        let dir = root.path().join(name);
        std::fs::create_dir(&dir).unwrap();
        dir
    }
}

pub mod chunk;
mod folder;
pub mod index;
pub mod recipe;
pub mod twoway;
pub mod watch;
pub mod wire;

pub use chunk::{ChunkId, ChunkRef, FileDigest};
pub use index::{Entry, EntryKind, Filter, Index, MAX_SKIPPED_PATHS, Skipped, SkippedKind};
pub use recipe::{DataCodec, Piece, Plan, PlanOp, Recipe, RecipeKind, SuperChunk};
pub use twoway::{Conflict, TwoWayPlan, Winner};
pub use watch::{DEFAULT_SETTLE_MS, MAX_WAIT_MS, WatchEvent, WatchHandle};
pub use wire::{FolderSource, ListEntry, ListSource, Options, PathError, Phase, Progress, Report, Source, receive, send};
