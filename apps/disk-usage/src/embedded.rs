//! The host owns the window and toolbar. The picker, scan, file names,
//! selection and Collector stay together in one child view.

use olo_kit::{Bounds, Cx, FontWeight, Menu, Painter, Pixels, Size, WindowHandle, agent, file_panel::PanelView, files::format_size, metrics, point, px, style, theme, widgets};
use olo_theme::{Palette, Rgba, readable};
use serde_json::Value;
use std::sync::{Arc, atomic::Ordering};

use super::{
    ROOT, Saved, UsagePane, chart,
    scan::{NodeId, Tree},
};

fn capacity_colors(total: u64, free: u64, read_only: bool, p: &Palette) -> (Rgba, Option<Rgba>) {
    let used = 100 * u128::from(total.saturating_sub(free));
    if read_only || total == 0 || used < 85 * u128::from(total) {
        return (style::neutral_bar_rgba(p), None);
    }
    let (fill, ink) = if used >= 95 * u128::from(total) { (p.failure, p.failure) } else { (widgets::WARNING_AMBER, p.warning) };
    (fill, Some(readable(ink, p.panel_background, 4.5)))
}

pub(super) fn meter(g: &mut Painter, row: Bounds<Pixels>, name: &str, (total, free, read_only): (u64, u64, bool)) {
    let p = theme::palette();
    let (fill, warning) = capacity_colors(total, free, read_only, &p);
    let mut report = olo_kit::tr!("{} free of {}", format_size(free), format_size(total));
    let compact = if warning.is_some() {
        let percent = 100 * u128::from(free) / u128::from(total);
        let amount = if percent == 0 && free > 0 { "<1%".into() } else { format!("{percent}%") };
        let word = olo_kit::tr!("Warning");
        report = format!("{word} · {report} ({amount})");
        format!("{word} · {}", olo_kit::tr!("{} free", amount))
    } else {
        olo_kit::tr!("{} free", format_size(free))
    };
    let font = style::ui_font(FontWeight::NORMAL);
    let room = (row.size.width - px(metrics::CONTROL_HEIGHT + metrics::TIGHT)).max(px(0.));
    let label = if style::text_width(report.clone(), style::PLAIN_SIZE, font.clone()) <= room { report.clone() } else { compact };
    let ink = warning.map_or_else(|| style::secondary_text(&p), style::c);
    let text = style::label_fit(g, row.right(), row.center().y, style::Align::Right, label, style::PLAIN_SIZE, font, ink, room);
    let bar = Bounds::from_corners(row.origin, point(text.left() - px(metrics::TIGHT), row.bottom()));
    if bar.size.width >= px(metrics::CONTROL_HEIGHT) {
        let used = total.saturating_sub(free) as f32 / total.max(1) as f32;
        widgets::level_bar(g, bar, used, Some(style::c(fill)), &p);
    }
    g.agent(agent::Node { role: "ProgressBar", name: Some(name.to_owned().into()), value: Some(report.into()), bounds: row, enabled: true, ..Default::default() });
}

pub(super) struct Host {
    pub(super) panel: Option<WindowHandle<PanelView>>,
    pub(super) composition: Option<Arc<olo_kit::parts::Part>>,
    pub(super) collector: bool,
    room: Option<Size<Pixels>>,
    pub(super) last: &'static str,
    map: Option<MapLayout>,
}

struct MapLayout {
    source: (u64, NodeId, u64, usize),
    palette: Arc<Palette>,
    depth: usize,
}

impl Default for Host {
    fn default() -> Self {
        Self { panel: None, collector: true, room: None, last: "", map: None, composition: None }
    }
}

impl UsagePane {
    // A hover or a selection changes the paint but not the slices.
    pub(super) fn refresh_chart(&mut self, tree: &Tree, palette: &Arc<Palette>, rings: usize) {
        let source = (self.epoch, self.folder, tree.generation, rings);
        if let Some(map) = self.host.as_ref().and_then(|host| host.map.as_ref())
            && map.source == source
            && Arc::ptr_eq(&map.palette, palette)
        {
            return;
        }
        self.slices = Arc::new(chart::layout(tree, self.folder, palette, rings, self.host.is_some()));
        if let Some(host) = &mut self.host {
            let depth = self.slices.iter().map(|s| s.ring).max().unwrap_or(1);
            host.map = Some(MapLayout { source, palette: palette.clone(), depth });
        }
    }

    pub(super) fn visible_rings(&self) -> Option<usize> {
        self.host.as_ref()?.map.as_ref().map(|layout| layout.depth)
    }

    /// Make one child for the picker and map. Keep it when the toolbar changes.
    pub fn embedded(cx: &mut Cx<Self>) -> Self {
        let mut view = Self::new(None, cx);
        view.host = Some(Host::default());
        view
    }

    /// Hiding the Collector leaves its contents intact.
    pub fn configure(&mut self, collector: bool, cx: &mut Cx<Self>) {
        if let Some(host) = &mut self.host
            && host.collector != collector
        {
            host.collector = collector;
            cx.invalidate();
        }
    }

    pub(super) fn room(&self, cx: &Cx<Self>) -> (f32, f32) {
        if let Some(host) = &self.host {
            let room = host.room.unwrap_or_default();
            return (room.width.into(), room.height.into());
        }
        let size = cx.viewport_size();
        (f32::from(size.width) - 2.0 * metrics::WINDOW_INSET, size.height.into())
    }

    pub(super) fn resized(&mut self, bounds: &Bounds<Pixels>, cx: &mut Cx<Self>) {
        if let Some(host) = &mut self.host
            && host.room != Some(bounds.size)
        {
            host.room = Some(bounds.size);
            cx.invalidate();
        }
    }

    fn state(&self) -> &'static str {
        let Some(scan) = &self.scan else { return "volumes" };
        if self.busy.is_some() {
            return "busy";
        }
        match (scan.running(), self.folder == ROOT) {
            (true, true) => "scanning",
            (true, false) => "scanning-inside",
            (false, true) => "ready",
            (false, false) => "ready-inside",
        }
    }

    // Counts and paths change throughout a scan. Only changes to the
    // controls available in the toolbar need a round trip to the host.
    pub(super) fn tell_host(&mut self, cx: &mut Cx<Self>) {
        let state = self.state();
        if let Some(host) = &mut self.host
            && host.last != state
        {
            host.last = state;
            cx.emit(state.to_owned());
        }
    }

    /// The native window may offer these menus beside its own.
    pub fn otalk_menus(&self) -> Vec<Menu> {
        if self.host.is_some() { self.menus() } else { Vec::new() }
    }

    fn accepts_menu_command(&self, command: &str, invoked: bool) -> bool {
        !invoked && !matches!(command, "close" | "quit") && self.otalk_menus().iter().any(|m| m.find_action(command).is_some_and(|a| a.enabled))
    }

    /// For commands from the host's native menus only. Recheck the menu
    /// because the selection or volumes may have changed since it opened.
    pub fn otalk_command(&mut self, command: &str, cx: &mut Cx<Self>) -> bool {
        if !self.accepts_menu_command(command, olo_kit::agent::invoking()) {
            return false;
        }
        self.do_command(command, cx);
        true
    }

    /// The app may ask to navigate, stop, rescan or show a native picker.
    /// Paths and file operations are never accepted here.
    pub fn otalk_action(&mut self, command: &str, cx: &mut Cx<Self>) {
        if let Some(action) = self.navigation(command) {
            self.do_command(action, cx);
        }
    }

    fn navigation(&self, command: &str) -> Option<&'static str> {
        let host = self.host.as_ref()?;
        if self.busy.is_some() {
            return (command == "stop").then_some("stop-removing");
        }
        if host.panel.is_some() {
            return None;
        }
        match command {
            "scan-folder" => Some("scan-folder"),
            "volumes" if self.scan.is_some() => Some("volumes"),
            "up" if self.scan.is_some() && self.folder != ROOT => Some("up"),
            "rescan" if self.scan.as_ref().is_some_and(|s| !s.running()) => Some("rescan"),
            "stop" if self.scan.as_ref().is_some_and(|s| s.running()) => Some("stop"),
            _ => None,
        }
    }

    pub(super) fn saved(&self) -> Saved {
        let Some(scan) = &self.scan else { return Saved::default() };
        let tree = scan.tree.read().unwrap();
        let mut saved = match &self.restore {
            Some(pending) => pending.clone(),
            None => Saved { review: self.review.clone(), ..Default::default() },
        };
        saved.folder.get_or_insert_with(|| tree.path(self.folder));
        saved.root = Some(tree.root.clone());
        saved.separate_unverified();
        for &id in &self.collected {
            saved.collected.push(tree.path(id));
            saved.identities.push(tree.nodes[id as usize].identity());
        }
        saved
    }

    /// Keep this in the host's private reload state. It contains local paths.
    pub fn otalk_save(&self) -> Value {
        serde_json::to_value(self.saved()).unwrap_or_default()
    }

    /// Restore only state the trusted host saved for this window. A script
    /// must never supply the value. Selection waits until the scan finishes.
    pub fn otalk_restore(&mut self, saved: &Value, cx: &mut Cx<Self>) {
        if self.host.is_none() || self.busy.is_some() {
            return;
        }
        let Ok(saved) = serde_json::from_value::<Saved>(saved.clone()) else { return };
        match saved.root.as_ref() {
            Some(root) if root.is_absolute() => {
                self.start_scan(root.clone(), cx);
                self.restore = Some(saved);
            }
            None if self.scan.is_some() => self.show_volumes(cx),
            _ => {}
        }
    }
}

impl Drop for UsagePane {
    fn drop(&mut self) {
        if let Some(host) = &mut self.host {
            if let Some(panel) = host.panel.take() {
                panel.close();
            }
            if let Some(scan) = &self.scan {
                scan.cancel();
            }
            if let Some((_, stop)) = &self.busy {
                stop.store(true, Ordering::Relaxed);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::{
        path::Path,
        sync::{Arc, atomic::AtomicBool},
    };

    use olo_sync::RwLock;

    use super::*;
    use crate::scan::{Progress, Scan, Tree};

    #[test]
    fn only_writable_volumes_warn_and_their_words_stay_readable() {
        for p in [Palette::light(), Palette::dark()] {
            let normal = (style::neutral_bar_rgba(&p), None);
            for (total, free) in [(100, 16), (0, 0), (100, 101), (u64::MAX, u64::MAX / 2)] {
                assert_eq!(capacity_colors(total, free, false, &p), normal);
            }
            for (free, color) in [(15, widgets::WARNING_AMBER), (6, widgets::WARNING_AMBER), (5, p.failure), (0, p.failure)] {
                let (bar, text) = capacity_colors(100, free, false, &p);
                assert_eq!(bar, color);
                assert!(olo_theme::contrast(text.unwrap(), p.panel_background) >= 4.5);
                assert_eq!(capacity_colors(100, free, true, &p), normal);
            }
        }
    }

    fn pane() -> UsagePane {
        let mut view = UsagePane::empty();
        view.host = Some(Host::default());
        view
    }

    #[test]
    fn the_host_reuses_slices_while_the_selection_changes() {
        let mut view = pane();
        let mut tree = Tree::new(Path::new("/sample"));
        let look = Arc::new(Palette::light());
        view.refresh_chart(&tree, &look, chart::RINGS);
        let first = view.slices.clone();
        view.selected = Some(ROOT);
        view.refresh_chart(&tree, &look, chart::RINGS);
        assert!(Arc::ptr_eq(&first, &view.slices));
        tree.generation += 1;
        view.refresh_chart(&tree, &look, chart::RINGS);
        assert!(!Arc::ptr_eq(&first, &view.slices));
    }

    fn measured() -> UsagePane {
        let mut view = pane();
        let tree = Tree::sample(Path::new("/sample"), [("Island".into(), 4096, true, ROOT), ("Ferry".into(), 4096, false, 1)]);
        view.scan = Some(Scan { tree: Arc::new(RwLock::new(tree)), progress: Arc::new(Progress::default()) });
        view
    }

    #[test]
    fn a_new_selection_supersedes_only_the_folder_part_of_a_pending_reload() {
        let mut view = measured();
        view.restore = Some(
            serde_json::from_value(serde_json::json!({
                "root":"/sample", "folder":"/sample/Island", "collected":["/sample/Island/Ferry"]
            }))
            .unwrap(),
        );
        view.select_item(Some(1));
        assert_eq!(view.otalk_save()["folder"], "/sample");
        view.scan.as_ref().unwrap().progress.done.store(true, Ordering::Relaxed);
        view.restore();
        assert_eq!((view.folder, view.selected), (ROOT, Some(1)));
        assert_eq!(view.review.len(), 1);
        assert!(view.collected.is_empty());
    }

    #[test]
    fn scripts_can_navigate_but_cannot_call_native_item_commands() {
        let mut view = measured();
        view.selected = Some(1);
        view.collect(1);
        let menus = view.otalk_menus();
        for restricted in ["scan-home", "collect", "collector-trash", "collector-delete", "trash", "delete", "open-item", "copy-path"] {
            assert!(menus.iter().any(|m| m.find_action(restricted).is_some_and(|item| item.enabled)), "{restricted}");
            assert_eq!(view.navigation(restricted), None);
            assert!(view.accepts_menu_command(restricted, false));
            assert!(!view.accepts_menu_command(restricted, true));
        }
        for host_command in ["quit", "close"] {
            assert!(menus[0].find_action(host_command).is_some());
            assert_eq!(view.navigation(host_command), None);
            assert!(!view.accepts_menu_command(host_command, false));
        }
        for unknown in ["scan:/sample", "uncollect:1"] {
            assert!(menus.iter().all(|m| m.find_action(unknown).is_none()));
            assert_eq!(view.navigation(unknown), None);
        }
        assert_eq!(view.navigation("undo"), None);
        assert_eq!(view.navigation("redo"), None);
    }

    #[test]
    fn the_toolbar_tracks_progress_navigation_and_cancellation() {
        let picker = pane();
        assert_eq!(picker.state(), "volumes");
        assert_eq!(picker.navigation("scan-folder"), Some("scan-folder"));
        assert_eq!(picker.navigation("rescan"), None);
        let mut view = measured();
        let progress = view.scan.as_ref().unwrap().progress.clone();
        assert_eq!(view.state(), "scanning");
        assert_eq!(view.navigation("up"), None);
        assert_eq!(view.navigation("stop"), Some("stop"));
        view.folder = 1;
        assert_eq!(view.state(), "scanning-inside");
        assert_eq!(view.navigation("up"), Some("up"));
        progress.done.store(true, Ordering::Relaxed);
        assert_eq!(view.state(), "ready-inside");
        view.folder = ROOT;
        assert_eq!(view.state(), "ready");
        assert_eq!(view.navigation("rescan"), Some("rescan"));
        let stop = Arc::new(AtomicBool::new(false));
        view.busy = Some(("Moving".to_owned(), stop.clone()));
        assert_eq!(view.state(), "busy");
        assert_eq!(view.navigation("volumes"), None);
        assert_eq!(view.navigation("rescan"), None);
        assert_eq!(view.navigation("stop"), Some("stop-removing"));
        drop(view);
        assert!(stop.load(Ordering::Relaxed));
        assert!(progress.cancel.load(Ordering::Relaxed));
    }

    fn read(root: &Path) -> Scan {
        let (tick, next) = std::sync::mpsc::channel();
        let scan = crate::scan::start(root.to_owned(), move || {
            let _ = tick.send(());
        });
        while scan.running() {
            next.recv_timeout(std::time::Duration::from_secs(5)).unwrap();
        }
        scan
    }

    #[test]
    fn choices_made_during_a_rescan_survive_another_reload() {
        let old = serde_json::json!({"root":"/sample","folder":"/sample","collected":["/sample/Island/Ferry","/sample/Missing"]});
        let mut view = measured();
        view.restore = Some(serde_json::from_value(old).unwrap());
        view.collect(2);
        let saved = view.otalk_save();
        assert_eq!(saved["collected"], serde_json::json!(["/sample/Island/Ferry"]));
        assert_eq!(saved["review"].as_array().unwrap().len(), 1);
        assert!(!view.collector_ready());
        for mut current in [view, {
            let mut reloaded = measured();
            reloaded.restore = Some(serde_json::from_value(saved).unwrap());
            reloaded
        }] {
            current.scan.as_ref().unwrap().progress.done.store(true, Ordering::Relaxed);
            current.restore();
            assert_eq!(current.collected, [2]);
            assert_eq!(current.review.len(), 1);
            assert_eq!(current.review[0].name(), "Missing");
        }
    }

    #[test]
    fn only_an_idle_window_can_replace_the_tree_that_a_worker_is_using() {
        for hosted in [false, true] {
            let mut view = measured();
            view.scan.as_ref().unwrap().progress.done.store(true, Ordering::Relaxed);
            if !hosted {
                view.host = None;
            }
            view.collect(2);
            for busy in [false, true, false] {
                view.busy = busy.then(|| ("Moving".to_string(), Arc::new(AtomicBool::new(false))));
                let menus = view.menus();
                for command in ["rescan", "volumes", "scan-home", "scan-folder"] {
                    let item = menus.iter().find_map(|m| m.find_action(command)).unwrap();
                    assert_eq!(item.enabled, !busy, "{command}, hosted={hosted}, busy={busy}");
                }
                assert_eq!(view.collector_ready(), !busy);
            }
        }
    }

    #[test]
    fn a_scan_distinguishes_linux_names_with_the_same_display_text() {
        use std::{ffi::OsStr, os::unix::ffi::OsStrExt};

        let scratch = crate::test_dir::new("disk-usage-paths-");
        let root = scratch.path();
        let text = root.join("folder-\u{fffd}");
        let raw = root.join(OsStr::from_bytes(b"folder-\xff"));
        std::fs::create_dir(&text).unwrap();
        std::fs::create_dir(&raw).unwrap();
        let in_text = text.join("regular");
        let in_raw = raw.join("entry-\u{fffd}");
        let other = raw.join(OsStr::from_bytes(b"entry-\xfe"));
        for path in [&in_text, &in_raw, &other] {
            std::fs::write(path, b"data").unwrap();
        }

        let scan = read(root);
        let tree = scan.tree.read().unwrap();
        assert_ne!(tree.find(&text), tree.find(&raw));
        assert_eq!(crate::path_for_clipboard(&text), text.to_str().unwrap());
        assert_eq!(olo_kit_base::files::uri_list_paths(&crate::path_for_clipboard(&raw)), [raw.clone()]);
        assert_ne!(tree.find(&in_raw), tree.find(&other));
        assert_eq!(tree.nodes[ROOT as usize].files, 3);
        for path in [&text, &raw, &in_text, &in_raw, &other] {
            let id = tree.find(path).unwrap();
            assert_eq!(tree.path(id), *path);
            tree.nodes[id as usize].identity().verify(path).unwrap();
        }
        assert!(tree.find(&raw.join("regular")).is_none());
        assert!(tree.find(&root.join(OsStr::from_bytes(b"folder-\xfe"))).is_none());
    }

    #[test]
    fn a_reload_preserves_linux_paths_without_aliasing_older_collector_entries() {
        use std::{ffi::OsStr, os::unix::ffi::OsStrExt};

        #[derive(serde::Deserialize)]
        struct Older {
            root: Option<std::path::PathBuf>,
            folder: Option<std::path::PathBuf>,
            collected: Vec<std::path::PathBuf>,
            #[serde(default)]
            identities: Vec<crate::scan::Identity>,
        }
        let scratch = crate::test_dir::new("disk-usage-state-");
        let root = scratch.path();
        let raw = root.join(OsStr::from_bytes(b"folder-\xff"));
        let regular = root.join("folder-\u{fffd}");
        std::fs::create_dir(&raw).unwrap();
        std::fs::create_dir(&regular).unwrap();
        let child = raw.join("receipt");
        let separate = regular.join("receipt");
        std::fs::write(&child, b"raw").unwrap();
        std::fs::write(&separate, b"text").unwrap();

        for folder in [root, raw.as_path()] {
            let mut original = pane();
            let scan = read(folder);
            let mut expected = vec![child.clone()];
            if folder == root {
                expected.push(separate.clone());
            }
            let ids: Vec<_> = {
                let tree = scan.tree.read().unwrap();
                original.folder = tree.find(&raw).unwrap();
                expected.iter().map(|path| tree.find(path).unwrap()).collect()
            };
            original.scan = Some(scan);
            for id in ids {
                original.collect(id);
            }
            original.review.push(crate::ReviewItem { path: raw.join("missing"), changed: true, directory: false });
            let saved = original.otalk_save();
            let older: Older = serde_json::from_value(saved.clone()).unwrap();
            assert!(older.folder.is_none());
            if folder == root {
                assert_eq!(older.root.as_deref(), Some(root));
                assert_eq!(older.collected, std::slice::from_ref(&separate));
                assert_eq!(older.identities.len(), 1);
                older.identities[0].verify(&separate).unwrap();
            } else {
                assert!(older.root.is_none() && older.collected.is_empty() && older.identities.is_empty());
            }

            let native = serde_json::to_string(&original.saved()).unwrap();
            assert_eq!(serde_json::from_str::<Value>(&native).unwrap(), saved);
            let mut restored = pane();
            restored.scan = Some(read(folder));
            restored.restore = Some(serde_json::from_str(&native).unwrap());
            restored.restore();
            let tree = restored.scan.as_ref().unwrap().tree.read().unwrap();
            assert_eq!(tree.path(restored.folder), raw);
            assert_eq!(restored.collected.iter().map(|&id| tree.path(id)).collect::<Vec<_>>(), expected);
            assert_eq!(restored.review[0].path, raw.join("missing"));
            drop(tree);
            assert_eq!(restored.otalk_save(), saved);
        }
    }

    #[test]
    fn the_collector_keeps_only_the_original_scanned_entries_as_targets() {
        let scratch = crate::test_dir::new("disk-usage-collector-");
        let root = scratch.path();
        let document = root.join("Document");
        let copy = root.join("Another name");
        let folder = root.join("Folder");
        let link = root.join("Link");
        std::fs::write(&document, "old").unwrap();
        std::fs::hard_link(&document, &copy).unwrap();
        std::fs::create_dir(&folder).unwrap();
        std::os::unix::fs::symlink(&copy, &link).unwrap();

        let mut original = pane();
        let scan = read(root);
        let find = |p: &Path| scan.tree.read().unwrap().find(p).unwrap();
        let ids = [find(&document), find(&copy), find(&folder), find(&link)];
        original.scan = Some(scan);
        for id in ids {
            original.collect(id);
        }
        // Saving after the move must still use the identity from the first scan.
        std::fs::rename(&document, root.join("Moved")).unwrap();
        std::fs::write(&document, "new").unwrap();
        let saved = original.otalk_save();
        std::fs::rename(&folder, root.join("Archive")).unwrap();
        std::fs::create_dir(&folder).unwrap();
        std::fs::rename(&link, root.join("Old link")).unwrap();
        std::os::unix::fs::symlink(&copy, &link).unwrap();

        let mut restored = pane();
        restored.scan = Some(read(root));
        restored.restore = Some(serde_json::from_value(saved).unwrap());
        restored.restore();
        let stable = restored.scan.as_ref().unwrap().tree.read().unwrap().find(&copy).unwrap();
        assert_eq!(restored.collected, [stable]);
        assert_eq!(restored.review.iter().map(|item| &item.path).collect::<Vec<_>>(), [&document, &folder, &link]);
        assert!(restored.review.iter().all(|item| item.changed));
        assert!(!restored.collector_ready());
        assert_eq!(restored.otalk_save()["collected"], serde_json::json!([copy]));

        // The last check runs on the worker. A later swap must fail there too.
        let identity = restored.scan.as_ref().unwrap().tree.read().unwrap().nodes[stable as usize].identity();
        identity.verify(&copy).unwrap();
        std::fs::rename(&copy, root.join("Original")).unwrap();
        std::fs::write(&copy, "new").unwrap();
        assert_eq!(identity.verify(&copy).unwrap_err().raw_os_error(), Some(libc::ESTALE));
    }

    #[test]
    fn an_older_save_needs_an_explicit_choice_even_after_another_reload() {
        #[derive(serde::Deserialize)]
        struct Earlier {
            root: Option<std::path::PathBuf>,
            folder: Option<std::path::PathBuf>,
            collected: Vec<std::path::PathBuf>,
        }
        let old = serde_json::json!({"root":"/sample","folder":"/sample/Island","collected":["/sample/Island/Ferry","/sample/Missing"]});
        let mut first = measured();
        first.restore = Some(serde_json::from_value(old).unwrap());
        first.restore();
        assert!(first.collected.is_empty());
        let saved = first.otalk_save();
        let earlier: Earlier = serde_json::from_value(saved.clone()).unwrap();
        assert_eq!(earlier.root.as_deref(), Some(Path::new("/sample")));
        assert_eq!(earlier.folder.as_deref(), Some(Path::new("/sample/Island")));
        assert!(earlier.collected.is_empty());

        let mut second = measured();
        second.restore = Some(serde_json::from_value(saved).unwrap());
        second.scan.as_ref().unwrap().progress.done.store(true, Ordering::Relaxed);
        second.restore();
        assert_eq!(second.folder, 1);
        assert!(second.collected.is_empty());
        assert_eq!(second.review.len(), 2);
        assert!(second.review.iter().all(|item| !item.changed));
        second.collect(2);
        assert_eq!(second.collected, [2]);
        assert_eq!(second.review.len(), 1);
        assert!(!second.collector_ready());

        let mut third = measured();
        third.restore = Some(second.saved());
        third.scan.as_ref().unwrap().progress.done.store(true, Ordering::Relaxed);
        third.restore();
        assert_eq!(third.collected, [2]);
        assert_eq!(third.review[0].path, Path::new("/sample/Missing"));
        assert!(!third.collector_ready());
        third.clear_collector();
        assert!(!third.has_collection());
        third.collect(2);
        assert!(third.collector_ready());
    }

    #[test]
    fn a_file_cannot_replace_the_folder_being_restored() {
        let scratch = crate::test_dir::new("disk-usage-restore-");
        let root = scratch.path();
        let reports = root.join("Reports");
        let notes = root.join("Notes");
        std::fs::create_dir(&reports).unwrap();
        std::fs::write(&notes, "Draft").unwrap();
        let mut original = pane();
        let scan = read(root);
        original.folder = scan.tree.read().unwrap().find(&reports).unwrap();
        let note = scan.tree.read().unwrap().find(&notes).unwrap();
        original.scan = Some(scan);
        original.collect(note);
        let saved = original.otalk_save();

        std::fs::rename(&reports, root.join("Archive")).unwrap();
        std::fs::write(&reports, "Summary").unwrap();
        let mut restored = pane();
        restored.scan = Some(read(root));
        restored.restore = Some(serde_json::from_value(saved).unwrap());
        restored.restore();
        assert_eq!(restored.folder, ROOT);
        assert_eq!(restored.state(), "ready");
        let tree = restored.scan.as_ref().unwrap().tree.read().unwrap();
        assert!(tree.children(restored.folder, 0).contains(&tree.find(&reports).unwrap()));
        assert_eq!(restored.collected, vec![tree.find(&notes).unwrap()]);
    }

    fn for_review() -> UsagePane {
        let mut view = measured();
        let old = serde_json::json!({"root":"/sample","folder":"/sample","collected":["/sample/Island/Ferry","/sample/Island/Old/Missing"]});
        view.restore = Some(serde_json::from_value(old).unwrap());
        view.scan.as_ref().unwrap().progress.done.store(true, Ordering::Relaxed);
        view.restore();
        view
    }

    #[test]
    fn an_active_collector_entry_is_reachable_by_keyboard_until_removed() {
        let mut view = for_review();
        view.collect(2);
        assert_eq!(view.review.len(), 1);
        let show = format!("collector-view:{}:2", view.epoch);
        let remove = format!("collector-drop:{}:2", view.epoch);
        for command in [&show, &remove] {
            assert!(view.accepts_menu_command(command, false), "{command}");
            assert!(!view.accepts_menu_command(command, true));
            assert_eq!(view.navigation(command), None);
        }
        assert!(!view.collector_ready());
        view.review.clear();
        assert!(view.collector_ready());
        assert!(view.accepts_menu_command(&remove, false));
        view.busy = Some(("Moving".to_owned(), Arc::new(AtomicBool::new(false))));
        assert!(!view.accepts_menu_command(&remove, false));
        view.busy = None;
        view.epoch += 1;
        assert!(!view.accepts_menu_command(&remove, false));
        let fresh = format!("collector-drop:{}:2", view.epoch);
        view.collect(1);
        assert_eq!(view.collected, [1]);
        assert!(!view.accepts_menu_command(&fresh, false));
    }

    #[test]
    fn a_large_collector_groups_all_entries_and_distinguishes_repeated_names() {
        use olo_kit::menu::MenuItem;
        let mut view = pane();
        let folders = [("East".into(), 4096, true, ROOT), ("West".into(), 4096, true, ROOT)];
        let files = (0..23).map(|i| (format!("Song {}", i / 2), 1024, false, 1 + i % 2));
        let tree = Tree::sample(Path::new("/sample"), folders.into_iter().chain(files));
        view.scan = Some(Scan { tree: Arc::new(RwLock::new(tree)), progress: Arc::new(Progress::default()) });
        for id in 3..=25 {
            view.collect(id);
        }
        let menus = view.otalk_menus();
        let collector = menus.last().unwrap();
        let [MenuItem::Submenu(first), MenuItem::Submenu(last), MenuItem::Separator, ..] = &collector.items[..] else {
            panic!("Expected two groups before the bulk actions");
        };
        assert_eq!((first.title.as_ref(), last.title.as_ref()), ("1…20", "21…23"));
        assert_eq!((first.items.len(), last.items.len()), (20, 3));
        for (i, entry) in first.items.iter().chain(&last.items).enumerate() {
            let MenuItem::Submenu(item) = entry else { panic!() };
            if i < 22 {
                assert!(item.title.contains(if i % 2 == 0 { "East" } else { "West" }));
            }
            for action in ["view", "drop"] {
                assert!(item.find_action(&format!("collector-{action}:{}:{}", view.epoch, i + 3)).unwrap().enabled);
            }
        }
    }

    #[test]
    fn removing_a_folder_clears_the_selection_and_chips_for_its_contents() {
        let mut view = measured();
        view.folder = 1;
        view.collect(2);
        view.select_item(Some(2));
        view.list.select_row(0);
        view.drag = Some(2);
        view.removed(&[1], true);
        assert_eq!(view.folder, ROOT);
        assert_eq!(view.selected, None);
        assert!(view.collected.is_empty());
        assert!(view.list.state().single().is_none());
        assert_eq!(view.drag, None);
        assert!(!view.accepts_menu_command("trash", false));
        assert!(!view.accepts_menu_command("collector-trash", false));
    }

    #[test]
    fn completed_folder_changes_keep_only_reachable_history_entries() {
        use crate::{Purpose, Step};

        let mut view = pane();
        let tree = Tree::sample(Path::new("/sample"), [("A".into(), 8, true, ROOT), ("report".into(), 8, false, 1), ("B".into(), 4, false, ROOT), ("C".into(), 4, false, ROOT)]);
        view.scan = Some(Scan { tree: Arc::new(RwLock::new(tree)), progress: Arc::new(Progress::default()) });
        view.record(Purpose::Undo, Step::PutBack(vec![4, 2, 3]));
        view.removed(&[1], false);
        view.restored(Purpose::Undo, vec![(1, "/sample/A".into())]);
        let Step::PutBack(parent) = view.history.take_redo().unwrap().change else { panic!() };
        assert_eq!(parent, [1]);
        let Step::PutBack(batch) = &view.history.next_redo().unwrap().change else { panic!() };
        assert_eq!(batch, &[4, 2, 3]);

        view.removed(&[1], false);
        view.restored(Purpose::Undo, vec![(1, "/sample/A 2".into())]);
        let Step::PutBack(parent) = view.history.take_redo().unwrap().change else { panic!() };
        assert_eq!(parent, [1]);
        let Step::PutBack(batch) = view.history.take_redo().unwrap().change else { panic!() };
        assert_eq!(batch, [4, 3]);

        view.record(Purpose::Undo, Step::PutBack(vec![1, 2]));
        view.removed(&[], true);
        assert!(view.history.can_redo());
        view.removed(&[1], true);
        assert!(!view.history.can_redo());
    }

    #[test]
    fn showing_a_review_item_never_confirms_it() {
        let mut view = for_review();
        let show = view.review_id("show", 0);
        let remove = view.review_id("remove", 0);
        assert_eq!(view.review_choice(&show), Some(crate::ReviewChoice::Show(0)));
        assert_eq!(view.review_choice(&remove), Some(crate::ReviewChoice::Remove(0)));
        assert!(!show.contains("Ferry"));
        assert_eq!(view.review[0].name(), "Ferry");
        view.show_review(0);
        assert_eq!((view.folder, view.selected), (1, Some(2)));
        assert!(view.collected.is_empty());
        assert!(!view.item_ready(2));
        assert!(view.item_ready(1));
        view.select_item(Some(2));
        assert!(view.item_ready(2));
        assert!(!view.collector_ready());
        view.show_review(1);
        assert_eq!((view.folder, view.selected), (1, None));
        view.show_review(0);
        view.collect(2);
        assert!(view.item_ready(2));
        assert_eq!(view.collected, [2]);
        assert!(!view.collector_ready());
        assert_eq!(view.review_choice(&remove), None);
        let fresh = view.review_id("remove", 0);
        view.epoch += 1;
        assert_eq!(view.review_choice(&fresh), None);
    }

    #[test]
    fn the_collector_explains_older_and_changed_items_until_review_finishes() {
        let mut view = for_review();
        assert_eq!(view.review_summary(&crate::count(view.review.len() as u64)), "2 unverified");
        assert_eq!(view.review[0].status(), "unverified");
        assert_eq!(view.review_tip(true), Some("Add again or remove from Collector."));
        assert!(view.review_tip(false).unwrap().contains("older save"));
        view.review[1].changed = true;
        assert_eq!(view.review_summary(&crate::count(view.review.len() as u64)), "2 to review");
        assert!(view.review_tip(false).unwrap().contains("changed"));
        view.collect(2);
        assert_eq!(view.review_summary(&crate::count(view.review.len() as u64)), "1 changed");
        assert_eq!(view.review[0].status(), "changed");
        view.review.remove(0);
        assert!(view.collector_ready());
        assert_eq!(view.review_tip(true), None);
        assert_eq!(view.review_tip(false), None);
    }

    #[test]
    fn the_keyboard_menu_can_review_an_entry_without_inheriting_any_file_action() {
        let mut view = for_review();
        for command in [view.review_id("show", 0), view.review_id("remove", 1)] {
            assert!(view.accepts_menu_command(&command, false));
            assert!(!view.accepts_menu_command(&command, true));
            assert_eq!(view.navigation(&command), None);
        }
        view.show_review(0);
        for command in ["trash", "delete", "collector-trash", "collector-delete"] {
            assert!(!view.accepts_menu_command(command, false));
        }
        assert!(view.accepts_menu_command("collect", false));
        view.select_item(Some(2));
        assert!(view.accepts_menu_command("trash", false));
        assert!(view.accepts_menu_command("delete", false));
        assert!(!view.accepts_menu_command("collector-trash", false));
        view.collect(2);
        view.review.remove(0);
        assert!(view.accepts_menu_command("collector-trash", false));
        assert!(view.accepts_menu_command("collector-delete", false));
    }

    #[test]
    fn a_host_reload_restores_one_collected_ancestor_after_the_scan() {
        let mut view = measured();
        view.folder = 1;
        view.collect(2);
        view.collect(1);
        assert_eq!(view.collected_size(), 4096);
        let saved = view.otalk_save();
        assert_eq!(saved["folder"], "/sample/Island");
        assert_eq!(saved["collected"], serde_json::json!(["/sample/Island"]));
        let mut restored = measured();
        restored.restore = Some(serde_json::from_value(saved.clone()).unwrap());
        restored.restore();
        assert!(restored.collected.is_empty());
        assert_eq!(restored.otalk_save(), saved);
        restored.scan.as_ref().unwrap().progress.done.store(true, Ordering::Relaxed);
        restored.restore();
        assert_eq!(restored.folder, 1);
        assert_eq!(restored.collected, vec![1]);
        let confirmation = restored.epoch;
        restored.reset_scan();
        assert_ne!(restored.epoch, confirmation);
        assert!(restored.collected.is_empty());
        assert_eq!(restored.folder, ROOT);
    }

    #[test]
    fn reordered_displays_keep_the_current_folder_and_use_the_new_ring_positions() {
        use olo_kit::{
            MouseButton, WindowOptions,
            lint::{self, DRAWN_GUARD, drawn},
            open_window,
            parts::Part,
        };
        let _lint = lint::Lint::new();
        let window = open_window(WindowOptions::new("DiskUsage", 960., 580.), |_| {
            let view = measured();
            view.scan.as_ref().unwrap().progress.done.store(true, Ordering::Relaxed);
            view
        });
        lint::until_drawn(&window, "the size list and rings", |v, cx| v.room(cx).0 > 900.);
        let nodes = || drawn(&window, |cx| agent::tree(cx).nodes);
        let node = |role: &str, name: &str| nodes().into_iter().find(|n| n.role == role && n.name.as_deref() == Some(name)).unwrap();
        let use_parts = |parts: Option<Part>| {
            drawn(&window, move |cx| {
                cx.update_main_view(|v: &mut UsagePane, cx| {
                    v.set_composition(parts.map(Arc::new), cx);
                })
            })
        };
        let group = |kind: &str, children: Vec<Part>| Part { kind: kind.into(), children, ..Default::default() };
        assert!(node("Button", "Island").x < node("ColumnHeader", "Name").x);
        let mut list = group("UsageList", vec![]);
        list.props.insert("files".into(), false.into());
        let mut rings = group("UsageRings", vec![]);
        rings.props.insert("depth".into(), 1.into());
        use_parts(Some(group("UsageModel", vec![group("UsageSplit", vec![list.clone(), rings])])));
        let island = node("Button", "Island");
        assert!(node("ColumnHeader", "Name").x < island.x);
        assert!(!nodes().iter().any(|n| n.role == "ColumnHeader" && n.name.as_deref() == Some("Files")));
        let pos = point(px(island.x + island.width * 0.5), px(island.y + island.height * 0.5));
        for pressed in [true, false] {
            drawn(&window, move |cx| cx.headless_button(pos, MouseButton::Left, pressed)).recv_timeout(DRAWN_GUARD).unwrap();
        }
        lint::until_drawn(&window, "the chosen folder", |v, _| v.otalk_save()["folder"] == "/sample/Island");
        use_parts(Some(group("UsageModel", vec![group("UsageStatus", vec![])])));
        assert!(!nodes().iter().any(|n| n.role == "Row" || n.name.as_deref() == Some("Ferry")));
        use_parts(Some(group("UsageModel", vec![list])));
        assert!(nodes().iter().any(|n| n.role == "Row" && n.name.as_deref().is_some_and(|s| s.starts_with("Ferry"))));
        assert!(!nodes().iter().any(|n| n.role == "Button" && n.name.as_deref() == Some("Ferry")));
        use_parts(None);
        assert!(node("Button", "Ferry").width > 0.);
        window.close();
    }

    #[test]
    fn omitting_the_status_part_keeps_a_running_scan_cancellable() {
        use olo_kit::{
            MouseButton, WindowOptions,
            lint::{self, DRAWN_GUARD, drawn},
            open_window,
            parts::Part,
        };
        let _lint = lint::Lint::new();
        let window = open_window(WindowOptions::new("DiskUsage", 400., 230.), |cx| {
            let mut view = measured();
            let path = Part { kind: "UsagePath".into(), ..Default::default() };
            let model = Part { kind: "UsageModel".into(), children: vec![path], ..Default::default() };
            view.set_composition(Some(Arc::new(model)), cx);
            view
        });
        let nodes = drawn(&window, |cx| agent::tree(cx).nodes);
        let stop = nodes.iter().find(|n| n.role == "Button" && n.name.as_deref() == Some("Stop")).unwrap();
        let pos = point(px(stop.x + stop.width * 0.5), px(stop.y + stop.height * 0.5));
        for pressed in [true, false] {
            drawn(&window, move |cx| cx.headless_button(pos, MouseButton::Left, pressed)).recv_timeout(DRAWN_GUARD).unwrap();
        }
        lint::until_drawn(&window, "Stop to reach the scan", |v, _| v.scan.as_ref().unwrap().progress.cancel.load(Ordering::Relaxed));
        window.close();
    }
}
