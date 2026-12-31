//! A local folder inside another app. The native child owns the path and
//! selection. The parent chooses a view and supplies the window menu bar.

use super::*;
use olo_kit::parts::Part;

pub(super) struct Hosted {
    id: u64,
    navigator: bool,
    restored: bool,
    requested: Option<(ViewMode, bool)>,
    layout: Option<Arc<Part>>,
}

impl Drop for Hosted {
    fn drop(&mut self) {
        ask(FolderAsk::Closed(self.id));
    }
}

/// Native window state for another window on the current folder. It must
/// stay in the trusted host, separate from application source and callbacks.
pub struct NewFolderWindow(pub String);

#[derive(serde::Serialize, serde::Deserialize)]
struct Kept {
    #[serde(flatten)]
    folder: SavedFolder,
    navigator: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    selected_identities: Vec<Option<SavedIdentity>>,
}

fn mode(name: &str) -> Option<ViewMode> {
    Some(match name {
        "list" => ViewMode::List,
        "icons" => ViewMode::Icons,
        "mini" => ViewMode::MiniIcons,
        "columns" => ViewMode::Columns,
        _ => return None,
    })
}

pub(super) fn mode_name(view: ViewMode) -> &'static str {
    match view {
        ViewMode::List => "list",
        ViewMode::Icons => "icons",
        ViewMode::MiniIcons => "mini",
        ViewMode::Columns => "columns",
    }
}

// Standalone Tracker, panes in other native apps and older OTalk packages
// share the same controls in their original order.
fn original() -> &'static Part {
    fn group(kind: &str, children: Vec<Part>) -> Part {
        Part { kind: kind.into(), children, ..Part::default() }
    }
    fn leaf(kind: &str) -> Part {
        group(kind, Vec::new())
    }
    static TREE: std::sync::OnceLock<Part> = std::sync::OnceLock::new();
    TREE.get_or_init(|| {
        let mut location = leaf("FolderLocation");
        location.props.insert("editable".into(), true.into());
        let mut count = leaf("FolderCount");
        count.props.insert("selection".into(), true.into());
        group(
            "FolderModel",
            vec![
                group("FolderNavigator", vec![leaf("FolderBack"), leaf("FolderForward"), leaf("FolderUp"), location, leaf("FolderRefresh")]),
                leaf("FolderItems"),
                group("FolderStatus", vec![count, leaf("FolderFreeSpace")]),
            ],
        )
    })
}

impl FolderWin {
    /// The host supplies only checked display choices. Changing the
    /// arrangement never opens a location or invokes a file action.
    pub fn set_composition(&mut self, tree: Option<Arc<Part>>, cx: &mut Cx<Self>) {
        let Some(hosted) = &mut self.hosted else { return };
        if hosted.layout == tree {
            return;
        }
        hosted.layout = tree;
        self.nav_press = None;
        self.nav_hover = None;
        if self.path_edit.is_some() && !self.can_edit_location() {
            self.end_path_edit(cx);
        }
        cx.invalidate();
    }

    pub(super) fn folder_layout(&self) -> &Part {
        self.hosted.as_ref().and_then(|h| h.layout.as_deref()).unwrap_or_else(|| original())
    }

    pub(super) fn fixed_view(&self) -> bool {
        self.hosted.is_some() && self.folder_layout().find("FolderItems").is_some_and(|p| p.flag("fixed"))
    }

    pub(super) fn has_navigator(&self) -> bool {
        self.folder_layout().find("FolderNavigator").is_some_and(|p| !p.children.is_empty())
    }

    pub(super) fn can_edit_location(&self) -> bool {
        self.navigator_visible() && self.folder_layout().find("FolderLocation").is_some_and(|p| p.flag("editable"))
    }

    pub fn embedded(cx: &mut Cx<Self>) -> Self {
        Self::open_hosted(None, cx)
    }

    /// Only accepts the host's own saved window state.
    pub fn restored(saved: &str, cx: &mut Cx<Self>) -> Self {
        let saved = serde_json::from_str::<Kept>(saved).ok().filter(|s| s.folder.root_path().is_absolute());
        Self::open_hosted(saved, cx)
    }

    fn open_hosted(saved: Option<Kept>, cx: &mut Cx<Self>) -> Self {
        // The app's ordinary folder, Info and Find windows count up from 1.
        static NEXT: AtomicU64 = AtomicU64::new(1 << 63);
        let id = NEXT.fetch_add(1, Ordering::Relaxed);
        let path = saved.as_ref().map_or_else(fs::home, |s| s.folder.root_path());
        let view = saved.as_ref().map_or(ViewMode::List, |s| s.folder.view);
        let navigator = saved.as_ref().is_none_or(|s| s.navigator);
        crate::holder().register(id, cx.messenger());
        let mut window = Self::new(id, path, view, crate::hidden(), cx);
        window.hosted = Some(Hosted { id, navigator, restored: saved.is_some(), requested: None, layout: None });
        if let Some(saved) = saved {
            window.restore_kept(saved);
        }
        window
    }

    fn restore_kept(&mut self, saved: Kept) {
        let folder = saved.folder;
        if folder.own_sort {
            self.sort = Some(folder.sort);
        }
        let paths = folder.selected_paths();
        // Older windows kept the folder and paths but no file identities.
        let location = folder.location_path().or_else(|| paths.first().and_then(|p| fs::parent_of(p)));
        self.restore_columns(location.as_deref(), &[]);
        self.restore_selection(paths, saved.selected_identities);
        if !self.panes.is_empty() {
            self.restore_column_history(self.panes.len());
        }
    }

    fn restore_column_history(&mut self, depth: usize) {
        let route = std::iter::once(&self.path).chain(self.panes[..depth].iter().map(|pane| &pane.path));
        self.history = route.skip((depth + 1).saturating_sub(Self::HISTORY_LIMIT)).cloned().collect();
        self.at = self.history.len() - 1;
    }

    // A late listing can close a restored column or reveal a file in
    // its place. Keep the nearest open folder and unrelated visits.
    pub(crate) fn forget_hosted_branch(&mut self, k: usize, lost: &Path) {
        if self.view != ViewMode::Columns || !self.hosted.as_ref().is_some_and(|h| h.restored) {
            return;
        }
        if !self.history.get(self.at).is_some_and(|p| fs::starts_with_dir(p, lost)) {
            return;
        }
        let parent = if k == 0 { &self.path } else { &self.panes[k - 1].path };
        let first = self.history[..self.at].iter().rposition(|p| !fs::starts_with_dir(p, lost)).map_or(0, |i| i + 1);
        let after = self.at + self.history[self.at..].iter().take_while(|p| fs::starts_with_dir(p, lost)).count();
        if first == 0 && after == self.history.len() {
            self.restore_column_history(k);
            return;
        }
        // Coalesce a visit to the parent on either side of the failed route.
        let start = first - usize::from(first > 0 && self.history[first - 1] == *parent);
        let end = after + usize::from(self.history.get(after) == Some(parent));
        self.history.splice(start..end, [parent.clone()]);
        self.at = start;
    }

    /// An unrelated redraw can arrive before the view change reaches
    /// the caller. Only a changed request should override the native choice.
    pub fn configure(&mut self, view: &str, navigator: bool, cx: &mut Cx<Self>) {
        let Some(style) = mode(view) else { return };
        let fixed = self.fixed_view();
        let has_navigator = self.has_navigator();
        let Some(hosted) = &mut self.hosted else { return };
        let previous = hosted.requested.replace((style, navigator));
        // A new window starts with its own copy of the source defaults.
        // Its opening folder and display come from the native window.
        if previous.is_none() && hosted.restored {
            if hosted.navigator != navigator && has_navigator {
                cx.emit(navigator_event(hosted.navigator));
            }
            if self.view != style {
                if fixed {
                    self.set_view(style);
                    cx.invalidate();
                } else {
                    cx.emit(mode_name(self.view).to_owned());
                }
            }
            return;
        }
        let change_mode = self.view != style && (fixed || previous.is_none_or(|p| p.0 != style));
        if hosted.navigator != navigator && previous.is_none_or(|p| p.1 != navigator) {
            hosted.navigator = navigator;
            cx.invalidate();
        }
        if change_mode {
            self.set_view(style);
            cx.invalidate();
        }
    }

    pub(super) fn navigator_visible(&self) -> bool {
        self.hosted.as_ref().map_or_else(crate::show_navigator, |h| h.navigator && self.has_navigator())
    }

    pub(super) fn toggle_navigator(&mut self, cx: &mut Cx<Self>) {
        if !self.has_navigator() {
            return;
        }
        let Some(hosted) = &mut self.hosted else { return };
        hosted.navigator = !hosted.navigator;
        cx.emit(navigator_event(hosted.navigator));
    }

    pub fn otalk_menus(&self, cx: &WindowCx) -> Vec<Menu> {
        self.menus(cx, crate::can_paste(), &crate::places(), &crate::undo_names())
    }

    pub fn otalk_command(&mut self, command: &str, cx: &mut Cx<Self>) -> bool {
        if self.hosted.is_none() || olo_kit::agent::invoking() || matches!(command, "close" | "quit") {
            return false;
        }
        // The native menus decide which commands and places are currently
        // available. Do not pass arbitrary paths or command names to run().
        if !self.otalk_menus(cx).iter().any(|menu| menu.entries("").entries.iter().any(|item| item.enabled && item.command == command)) {
            return false;
        }
        self.run(command, cx);
        true
    }

    pub(super) fn new_window(&self, dir: PathBuf, cx: &mut Cx<Self>) {
        let (path, path_bytes) = encode_saved_path(&dir);
        let state = SavedFolder {
            path,
            path_bytes,
            location: None,
            location_bytes: None,
            view: self.view,
            sort: self.sort.unwrap_or((SortKey::Name, true)),
            own_sort: self.sort.is_some(),
            size: self.size,
            selected: Vec::new(),
            selected_bytes: Vec::new(),
        };
        if let Ok(saved) = serde_json::to_string(&Kept { folder: state, navigator: self.navigator_visible(), selected_identities: Vec::new() }) {
            cx.emit(NewFolderWindow(saved));
        }
    }

    fn kept(&self) -> Kept {
        let navigator = self.navigator_visible();
        // Another reload may arrive before the listing. Keep its original
        // identities until the worker supplies the current entries.
        let dir = self.current_dir();
        if let Some((_, PendingSelection::Restored(paths, ids))) = self.pending_select.iter().find(|(d, _)| *d == dir) {
            return Kept { folder: self.saved_folder(paths.clone()), navigator, selected_identities: ids.clone() };
        }
        let folder = self.state_for_restore();
        let (entries, list) = self.current();
        let selected: std::collections::HashMap<_, _> = list.selected.iter().filter_map(|&i| entries.get(i)).map(|e| (&e.path, e)).collect();
        // SavedFolder groups UTF-8 names before the raw Unix names.
        let selected_identities = folder.selected_paths().iter().map(|p| SavedIdentity::of(selected.get(p)?)).collect();
        Kept { folder, navigator, selected_identities }
    }

    pub fn opaque_state(&self) -> Option<String> {
        self.hosted.as_ref()?;
        serde_json::to_string(&self.kept()).ok()
    }
}

fn navigator_event(shown: bool) -> String {
    if shown { "navigator-on" } else { "navigator-off" }.to_owned()
}

// Give the whole path priority over the folder drawing. Keep both ends
// of a long path so the root and current folder stay recognisable.
fn fit_location(path: SharedString, font: &olo_kit::Font, room: Pixels, beside: Pixels) -> Option<(SharedString, bool)> {
    let width = style::text_width(path.clone(), style::SMALL_SIZE, font.clone());
    if width <= room {
        return Some((path, width <= beside));
    }
    if room < style::text_width("…", style::SMALL_SIZE, font.clone()) {
        return None;
    }
    Some((style::fit_middle_with(&olo_kit::thread_text_system(), path, style::SMALL_SIZE, font, room), false))
}

pub(super) fn paint_location(g: &mut Painter, cavity: Bounds<Pixels>, baseline: Pixels, path: &str, font: olo_kit::Font, ink: Hsla) {
    let bounds = style::snap(g, cavity);
    let left = style::snap_coord(g, cavity.left() + px(NAV_TEXT_PAD_L));
    let right = style::snap_coord(g, cavity.right() - px(m::TEXT_INSET));
    let icon = style::snap_centred(g, point(left + px(items::MINI / 2.), bounds.center().y), items::MINI, items::MINI);
    let after = style::snap_coord(g, icon.right() + px(m::MARK_GAP));
    let full = SharedString::from(path.to_owned());
    let Some((shown, fits)) = fit_location(full.clone(), &font, right - left, right - after) else { return };
    g.with_content_mask(Some(olo_kit::ContentMask { bounds }), |g| {
        let folder = fits && icon.top() >= bounds.top() && icon.bottom() <= bounds.bottom() && olo_kit::icons::paint(g, icon, "folder");
        let x = if folder { after } else { left };
        let cut = shown != full;
        let at = style::label_on_baseline(g, x, baseline, Align::Left, shown, style::SMALL_SIZE, font, ink);
        if cut {
            g.note_cut(full, at);
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hosted_restore_reopens_the_folder_and_selects_only_the_same_entries() {
        crate::test_language::in_language("en", || {
            let scratch = crate::test_dir::new("folder-restore-");
            let root = scratch.path();
            let old = root.join("Invoice");
            let same = root.join("Receipt");
            for path in [&old, &same] {
                std::fs::write(path, b"sample").unwrap();
            }
            let legacy = serde_json::json!({
                "path": root, "size": [720, 480], "view": "List", "sort": ["Size", false],
                "own_sort": true, "navigator": false, "selected": [&old, &same]
            });
            let reopen = |snapshot: String, replace: bool| {
                let (send, recv) = std::sync::mpsc::channel();
                let root = root.to_owned();
                let paths = [old.clone(), same.clone()];
                let mut entries = paths.iter().map(|p| fs::entry(p).unwrap()).collect::<Vec<_>>();
                if replace {
                    entries[0].ident = entries[1].ident;
                }
                let window_root = root.clone();
                let mut lint = olo_kit::lint::Lint::new();
                lint.tree_after(
                    &olo_kit::WindowOptions::new("Files", 720., 480.),
                    move |cx| FolderWin::new(1, window_root.clone(), ViewMode::List, false, cx),
                    move |_, cx| {
                        if replace {
                            // A watcher can report both rows before the
                            // first directory listing finishes.
                            let early = cx.new_view(|cx| FolderWin::restored(&snapshot, cx));
                            early.update(cx, |view, _| {
                                view.sort = Some((SortKey::Name, true));
                                view.entries = entries.clone();
                                view.select_pending(0, false);
                                assert!(view.selected_paths().is_empty());
                                assert_eq!(view.step_selection(1).unwrap().path, paths[0]);
                                let saved: Kept = serde_json::from_str(&view.opaque_state().unwrap()).unwrap();
                                assert_eq!(saved.folder.selected_paths(), paths[..1]);
                                view.listed(&root, view.root_generation, Ok(entries.clone()), None, None, None);
                                assert_eq!(view.selected_paths(), paths[..1]);
                            });
                        }
                        let child = cx.new_view(|cx| FolderWin::restored(&snapshot, cx));
                        child.update(cx, |view, _| {
                            let early = view.opaque_state().unwrap();
                            view.dirty = replace;
                            view.listed(&root, view.root_generation, Ok(entries.clone()), None, None, None);
                            assert_eq!(view.current_dir(), root);
                            assert_eq!(view.sort, Some((SortKey::Size, false)));
                            assert!(!view.navigator_visible());
                            let restored = view.selected_paths();
                            if replace {
                                assert!(view.loading);
                                view.sort = Some((SortKey::Name, true));
                                view.resort();
                                assert_eq!(view.step_selection(-1).unwrap().path, paths[0]);
                                view.listed(&root, view.root_generation, Ok(entries), None, None, None);
                                assert_eq!(view.selected_paths(), paths[..1]);
                                view.sort = Some((SortKey::Size, false));
                                view.resort();
                            }
                            view.select_paths(&paths);
                            let explicit = view.selected_paths();
                            send.send((early, restored, explicit, view.opaque_state().unwrap())).unwrap();
                        });
                    },
                );
                recv.try_recv().unwrap()
            };
            let (_, unverified, selected, saved) = reopen(legacy.to_string(), false);
            assert!(unverified.is_empty());
            assert_eq!(selected.len(), 2);
            let (waiting, unchanged, _, _) = reopen(saved, false);
            assert_eq!(unchanged, selected);
            let (_, restored, explicit, _) = reopen(waiting, true);
            assert_eq!(restored, [same]);
            assert_eq!(explicit, selected);
        });
    }

    #[test]
    fn restored_columns_keep_back_at_the_open_folder_when_listings_arrive() {
        crate::test_language::in_language("en", || {
            let scratch = crate::test_dir::new("folder-history-");
            let root = scratch.path().to_owned();
            let a = root.join("A");
            let b = a.join("B");
            let c = b.join("C");
            let note = b.join("Read me.txt");
            std::fs::create_dir_all(&c).unwrap();
            std::fs::write(&note, "sample").unwrap();
            let saved = serde_json::json!({
                "path": root, "location": b, "size": [720, 480], "view": "Columns",
                "sort": ["Name", true], "own_sort": true, "navigator": false, "selected": []
            })
            .to_string();
            let [first, second, third, file] = [&a, &b, &c, &note].map(|path| fs::entry(path).unwrap());
            let built = root.clone();
            let mut lint = olo_kit::lint::Lint::new();
            lint.tree_after(
                &olo_kit::WindowOptions::new("Files", 720., 480.),
                move |cx| FolderWin::new(1, built.clone(), ViewMode::List, false, cx),
                move |_, cx| {
                    let mut replacement = second.clone();
                    replacement.is_dir = false;
                    replacement.ident = file.ident;
                    replacement.kind = file.kind;
                    let child = cx.new_view(|cx| FolderWin::restored(&saved, cx));
                    child.update(cx, |view, cx| {
                        assert!(view.can_go(-1));
                        view.listed(&root, view.root_generation, Ok(vec![first.clone()]), None, None, None);
                        view.listed(&a, view.panes[0].generation, Ok(vec![second.clone()]), None, None, None);
                        view.listed(&b, view.panes[1].generation, Ok(vec![third.clone(), file.clone()]), None, None, None);
                        view.choose(2, 1);
                        view.record_location();
                        assert_eq!(view.history, [root.clone(), a.clone(), b.clone()]);
                        view.choose(2, 0);
                        view.record_location();
                        assert_eq!(view.location(), c);
                        view.go(-1, cx);
                        assert_eq!(view.location(), b);
                        view.go(1, cx);
                        assert_eq!(view.location(), c);
                        view.go(-1, cx);
                        view.go(-1, cx);
                        view.listed(&a, view.panes[0].generation, Ok(vec![replacement.clone()]), None, None, None);
                        view.go(1, cx);
                        assert_eq!(view.location(), a);
                        assert!(!view.can_go(1));
                        view.go(-1, cx);
                        assert_eq!(view.location(), root);
                    });
                    // Go back and forward before the first listing. The
                    // parent can answer while the root is still loading.
                    for entries in [vec![], vec![replacement.clone()]] {
                        let child = cx.new_view(|cx| FolderWin::restored(&saved, cx));
                        child.update(cx, |view, cx| {
                            view.go(-1, cx);
                            view.go(1, cx);
                            assert_eq!(view.current_dir(), a);
                            view.listed(&a, view.panes[0].generation, Ok(entries), None, None, None);
                            assert_eq!(view.location(), a);
                            assert_eq!(view.current_dir(), a);
                            assert!(!view.can_go(1));
                            view.listed(&root, view.root_generation, Ok(vec![first.clone()]), None, None, None);
                            assert_eq!(view.current_dir(), a);
                        });
                    }
                    for replaced in [false, true] {
                        let child = cx.new_view(|cx| FolderWin::restored(&saved, cx));
                        child.update(cx, |view, cx| {
                            let generation = view.panes[1].generation;
                            let entry = if replaced {
                                replacement.clone()
                            } else {
                                view.listed(&b, generation, Err("Unavailable".into()), None, None, None);
                                second.clone()
                            };
                            view.listed(&a, view.panes[0].generation, Ok(vec![entry]), None, None, None);
                            view.listed(&root, view.root_generation, Ok(vec![first.clone()]), None, None, None);
                            view.listed(&b, generation, Ok(vec![third.clone()]), None, None, None);
                            assert_eq!(view.location(), a);
                            assert!(!view.can_go(1));
                            view.go(-1, cx);
                            assert_eq!(view.location(), root);
                            assert!(!view.can_go(-1));
                        });
                    }
                },
            );
        });
    }

    #[test]
    fn the_folder_icon_gives_way_before_the_location_is_shortened() {
        let font = style::ui_font(FontWeight::NORMAL);
        let path = SharedString::from("~/Music/Field recordings/December/Island");
        let width = style::text_width(path.clone(), style::SMALL_SIZE, font.clone());
        let mark = px(items::MINI + m::MARK_GAP);
        let fit = |room| fit_location(path.clone(), &font, room, room - mark);
        assert_eq!(fit(width + mark), Some((path.clone(), true)));
        assert_eq!(fit(width), Some((path.clone(), false)));
        let (shown, folder) = fit(width * 0.75).unwrap();
        assert!(!folder && shown.starts_with("~/") && shown.contains('…') && shown.ends_with("Island"));
        assert_eq!(fit(px(0.)), None);
        assert!(style::text_width(shown, style::SMALL_SIZE, font) <= width * 0.75);
    }
}
