//! What the person arranged, kept for the app from one run to the
//! next, as BeOS's apps kept their windows' frames: the size each
//! window that asks was last left at (`WindowOptions::keep_size`; one
//! the compositor chose, a tile or maximized, isn't the person's and
//! isn't kept), and each table's columns ([`TableLayout`]: their order
//! and widths, by the table's id). Noted as they change (in memory: a
//! live resize or a drag writes nothing) and written when a window
//! closes or the program quits (`store`), a file of each for each app
//! in the state folder.

use std::{collections::BTreeMap, path::PathBuf, sync::OnceLock};

use olo_sync::Mutex;

#[derive(Default)]
struct Kept {
    /// Read from disk yet.
    read: bool,
    sizes: BTreeMap<String, (f32, f32)>,
    /// Changed since written.
    dirty: bool,
    tables: BTreeMap<String, TableLayout>,
    tables_dirty: bool,
}

/// A table's columns as the person left them: by their titles, so a
/// column added or taken away since leaves the others as they were.
#[derive(Debug, Clone, Default, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(default)]
pub(crate) struct TableLayout {
    /// Left to right.
    pub order: Vec<String>,
    /// Those dragged to another width.
    pub widths: BTreeMap<String, f32>,
}

static KEPT: OnceLock<Mutex<Kept>> = OnceLock::new();

/// Only a kit app with a compositor keeps sizes. Cargo can build
/// desktop programs and the headless layout tests with the same kit.
pub(crate) fn start(has_compositor: bool) {
    if has_compositor {
        KEPT.get_or_init(|| Mutex::new(Kept::default()));
    }
}

fn path() -> PathBuf {
    olo_xdg::state_dir().join("windows").join(format!("{}.json", olo_kit_base::keys::app_id()))
}

fn tables_path() -> PathBuf {
    olo_xdg::state_dir().join("tables").join(format!("{}.json", olo_kit_base::keys::app_id()))
}

fn with<R: Default>(f: impl FnOnce(&mut Kept) -> R) -> R {
    let Some(kept) = KEPT.get() else { return R::default() };
    let mut kept = kept.lock().unwrap_or_else(|e| e.into_inner());
    if !kept.read {
        kept.read = true;
        kept.sizes = olo_kit_base::store::load(&path()).unwrap_or_default();
        kept.tables = olo_kit_base::store::load(&tables_path()).unwrap_or_default();
    }
    f(&mut kept)
}

/// Table `id`'s columns as they were left, if they were arranged.
pub(crate) fn table(id: &str) -> Option<TableLayout> {
    with(|k| k.tables.get(id).cloned())
}

/// Table `id`'s columns are arranged so now.
pub(crate) fn note_table(id: &str, layout: TableLayout) {
    with(|k| {
        if k.tables.get(id) != Some(&layout) {
            k.tables.insert(id.to_owned(), layout);
            k.tables_dirty = true;
        }
    })
}

/// The size window `name` was last left at, if it was.
pub(crate) fn size(name: &str) -> Option<(f32, f32)> {
    with(|k| k.sizes.get(name).copied()).filter(|&(w, h)| w >= 1.0 && h >= 1.0)
}

/// Window `name` is this size now (the person's doing, not the
/// compositor's).
pub(crate) fn note_size(name: &str, size: (f32, f32)) {
    with(|k| {
        if k.sizes.get(name) != Some(&size) {
            k.sizes.insert(name.to_owned(), size);
            k.dirty = true;
        }
    })
}

/// What was noted since it was last written, written (off the calling
/// thread: `store`).
pub(crate) fn write() {
    let Some(kept) = KEPT.get() else { return };
    let mut kept = kept.lock().unwrap_or_else(|e| e.into_inner());
    if std::mem::take(&mut kept.dirty) {
        olo_kit_base::store::save(path(), &kept.sizes);
    }
    if std::mem::take(&mut kept.tables_dirty) {
        olo_kit_base::store::save(tables_path(), &kept.tables);
    }
}

#[cfg(all(test, feature = "lint"))]
mod tests {
    use super::*;
    use olo_kit_base::store;

    fn own_state(test: &str) -> bool {
        let own = crate::lint::own_program_in_own_state(test, |child| {
            child.env_remove("WAYLAND_DISPLAY").env_remove("WAYLAND_SOCKET").env("OLO_HEADLESS", "1");
        });
        if own {
            olo_kit_base::keys::set_app_id("olo.kept-test");
            assert_eq!(path(), crate::lint::own_state_dir().join("windows/olo.kept-test.json"));
            assert_eq!(tables_path(), crate::lint::own_state_dir().join("tables/olo.kept-test.json"));
        }
        own
    }

    fn change_layout() {
        note_size("panel", (704., 412.));
        note_table("list", TableLayout { order: vec!["Size".into()], ..Default::default() });
        write();
        store::flush();
    }

    #[test]
    fn a_lint_build_keeps_sizes_for_desktop_apps() {
        if !own_state("kept::tests::a_lint_build_keeps_sizes_for_desktop_apps") {
            return;
        }
        store::write(&path(), br#"{"panel":[550,300]}"#).unwrap();
        start(true);
        assert_eq!(size("panel"), Some((550., 300.)));
        change_layout();
        assert_eq!(size("panel"), Some((704., 412.)));
        assert_eq!(store::load::<BTreeMap<String, (f32, f32)>>(&path()).unwrap()["panel"], (704., 412.));
        assert_eq!(store::load::<BTreeMap<String, TableLayout>>(&tables_path()).unwrap()["list"], table("list").unwrap());
    }

    #[test]
    fn headless_windows_ignore_saved_layouts() {
        if !own_state("kept::tests::headless_windows_ignore_saved_layouts") {
            return;
        }
        let saved = br#"{"panel":[550,300]}"#;
        store::write(&path(), saved).unwrap();
        assert_eq!(size("panel"), None);
        let _lint = crate::lint::Lint::new();
        assert!(!olo_interface::has_compositor());
        start(olo_interface::has_compositor());
        change_layout();
        assert_eq!(size("panel"), None);
        assert_eq!(table("list"), None);
        assert_eq!(std::fs::read(path()).unwrap().as_slice(), saved);
        assert!(!tables_path().exists());
    }
}
