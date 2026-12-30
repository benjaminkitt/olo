use super::*;

use std::{fs, os::unix::fs::symlink, path::Path};

fn scratch() -> tempfile::TempDir {
    let base = std::env::var_os("TMPDIR").map(PathBuf::from).unwrap_or_else(|| "/var/tmp".into());
    tempfile::tempdir_in(base).unwrap()
}

fn fixture() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../data/fonts/NotoSans[wght].ttf")
}

fn face(file: &Path, source: Source) -> Font {
    let (stamp, bytes) = library::read(file, None).unwrap();
    library::inspect(file, stamp, &bytes, source).unwrap().remove(0)
}

#[test]
fn upgrade_reopens_the_exact_preview_read_only_and_rejects_a_replaced_file() {
    use std::os::unix::ffi::OsStrExt;
    let dir = scratch();
    let path = dir.path().join(std::ffi::OsStr::from_bytes(b"Preview-\xff.ttf"));
    fs::copy(fixture(), &path).unwrap();
    let preview = face(&path, Source::Opened);
    let same_name = face(&fixture(), Source::Bundled);
    let saved = library::Opened::snapshot(&preview).unwrap();
    let handoff = library::Opened::restore(&saved).unwrap();
    let mut catalog = vec![same_name];
    catalog.extend(handoff.read().unwrap());
    let matches: Vec<_> = catalog.iter().filter(|f| handoff.matches(f)).collect();
    assert_eq!(matches.len(), 1);
    assert_eq!(matches[0].path, path);
    assert!(Change::for_font(matches[0]).is_none());
    fs::rename(&path, dir.path().join("original")).unwrap();
    fs::copy(fixture(), &path).unwrap();
    assert!(handoff.read().is_err());
}

#[test]
fn replacing_an_open_preview_keeps_the_specimen_and_requires_an_explicit_reopen() {
    use olo_kit::{
        agent,
        lint::{self, drawn},
    };
    let _lint = lint::Lint::new();
    let dir = scratch();
    let path = dir.path().join("Outside.ttf");
    fs::copy(fixture(), &path).unwrap();
    let window = olo_kit::open_window(olo_kit::WindowOptions::new("Font Book", 860., 540.), Workspace::empty);
    let preview = path.clone();
    window.update(move |v, cx| {
        v.configure("info", cx);
        v.open_files(vec![preview], cx);
    });
    lint::until_drawn(&window, "the original preview", |v, _| v.sheet.is_some());
    window.update(|v, cx| {
        v.agent_document(&json!({"action":"edit","op":"sample","text":"Ferry schedule"}), cx).unwrap();
        v.agent_document(&json!({"action":"edit","op":"axis","tag":"wght","value":637}), cx).unwrap();
    });
    let replacement = dir.path().join("other.ttf");
    fs::copy(fixture().with_file_name("NotoSansMono[wght].ttf"), &replacement).unwrap();
    fs::rename(replacement, &path).unwrap();
    lint::until_drawn(&window, "the notice for a replacement outside the catalog", |v, _| v.outdated_preview() && v.sheet.is_some());
    let stale = drawn(&window, |cx| {
        let nodes = agent::tree(cx).nodes;
        assert!(nodes.iter().any(|n| n.name.as_deref() == Some("The font file changed. Reopen it to update this preview.")));
        assert!(!nodes.iter().any(|n| n.name.as_deref() == Some("Table checksums match")));
        cx.update_main_view(|v: &mut Workspace, cx| {
            assert!(!v.command("font-activate", cx));
            v.agent_document(&json!({"action":"inspect"}), cx).unwrap()
        })
        .unwrap()
    });
    assert_eq!(stale["face"]["family"], "Noto Sans");
    assert_eq!(stale["face"]["fileChanged"], true);
    assert_eq!(stale["draft"]["weight"], 637);
    window.update(move |v, cx| v.open_files(vec![path], cx));
    lint::until_drawn(&window, "the explicitly reopened preview", |v, _| v.sheet.as_ref().is_some_and(|s| s.data.font.family == "Noto Sans Mono") && !v.outdated_preview());
    let state = drawn(&window, |cx| cx.update_main_view(|v: &mut Workspace, cx| v.snapshot(cx)).unwrap());
    window.close();
    assert_eq!(state["sample"], "Ferry schedule");
    assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);
}

#[test]
fn explicit_reopen_after_a_replaced_collection_recovers_the_same_face_and_specimen() {
    use olo_kit::lint::{self, drawn};
    let _lint = lint::Lint::new();
    let dir = scratch();
    let path = dir.path().join("Proof.ttc");
    // A TrueType collection stores each table offset from the start
    // of the collection. Put the chosen face second, after Noto Sans.
    let mut bytes = b"ttcf".to_vec();
    bytes.extend_from_slice(&0x0001_0000u32.to_be_bytes());
    bytes.extend_from_slice(&2u32.to_be_bytes());
    bytes.resize(20, 0);
    for (i, file) in [fixture(), fixture().with_file_name("NotoSansMono[wght].ttf")].into_iter().enumerate() {
        let mut font = fs::read(file).unwrap();
        let offset = bytes.len() as u32;
        bytes[12 + i * 4..16 + i * 4].copy_from_slice(&offset.to_be_bytes());
        let count = u16::from_be_bytes(font[4..6].try_into().unwrap()) as usize;
        for table in font[12..12 + count * 16].chunks_exact_mut(16) {
            let at = u32::from_be_bytes(table[8..12].try_into().unwrap());
            table[8..12].copy_from_slice(&(offset + at).to_be_bytes());
        }
        bytes.extend_from_slice(&font);
        bytes.resize(bytes.len().next_multiple_of(4), 0);
    }
    fs::write(&path, &bytes).unwrap();
    let open = || olo_kit::open_window(olo_kit::WindowOptions::new("Font Book", 860., 540.), Workspace::empty);
    let first = open();
    let source = path.clone();
    first.update(move |v, cx| {
        v.configure("glyphs", cx);
        v.open_files(vec![source], cx);
    });
    lint::until_drawn(&first, "opening the collection", |v, _| v.sheet.is_some());
    first.update(|v, cx| {
        v.select(v.opened[1].clone(), cx);
        v.agent_document(&json!({"action":"edit","op":"sample","text":"Ferry schedule"}), cx).unwrap();
        v.agent_document(&json!({"action":"edit","op":"axis","tag":"wght","value":637}), cx).unwrap();
    });
    lint::until_drawn(&first, "the second face", |v, _| v.sheet.as_ref().is_some_and(|s| s.data.font.index == 1));
    first.update(|v, cx| {
        v.jump.update(cx, |f, cx| f.set_text("U+0041", cx));
        v.find_character(cx);
    });
    lint::until_drawn(&first, "the marked glyph", |v, _| v.marked == Some('A'));
    let saved = drawn(&first, |cx| cx.update_main_view(|v: &mut Workspace, cx| v.snapshot(cx)).unwrap());
    first.close();
    let replacement = dir.path().join("replacement.ttc");
    fs::write(&replacement, bytes).unwrap();
    fs::rename(replacement, &path).unwrap();
    let next = open();
    next.update(move |v, cx| {
        v.configure("glyphs", cx);
        v.restore(&saved, cx);
    });
    lint::until_drawn(&next, "checking the replaced collection", |v, _| v.inspecting.is_none() && v.filtering.is_none());
    assert!(drawn(&next, |cx| cx.update_main_view(|v: &mut Workspace, _| v.opened.is_empty() && v.selected.is_none()).unwrap()));
    next.update(move |v, cx| v.open_files(vec![path], cx));
    lint::until_drawn(&next, "explicitly reopening the collection", |v, _| v.sheet.is_some());
    let state = drawn(&next, |cx| cx.update_main_view(|v: &mut Workspace, cx| v.snapshot(cx)).unwrap());
    next.close();
    assert_eq!(state["preview"]["index"], 1);
    assert_eq!(state["family"], "Noto Sans Mono");
    assert_eq!(state["sample"], "Ferry schedule");
    assert_eq!(state["draft"]["weight"], 637);
    assert_eq!(state["glyphQuery"], "U+0041");
    assert_eq!(state["marked"], "A");
    assert!(library::Opened::restore(&state["preview"]).unwrap().read().is_ok());
}

#[test]
fn refreshing_the_catalog_drops_missing_files_and_rereads_replacements() {
    let dir = scratch();
    let path = dir.path().join("Regular.ttf");
    let scan = |previous| {
        let mut fonts = Vec::new();
        library::scan(vec![(dir.path().to_owned(), Source::Personal)], previous, &AtomicBool::new(false), None, |batch| fonts.extend(batch.entries));
        fonts
    };
    fs::copy(fixture(), &path).unwrap();
    let fonts = scan(Vec::new());
    assert_eq!(fonts[0].family, "Noto Sans");
    let replacement = dir.path().join("next");
    fs::copy(fixture().with_file_name("NotoSansMono[wght].ttf"), &replacement).unwrap();
    fs::rename(replacement, &path).unwrap();
    let fonts = scan(fonts);
    assert_eq!(fonts[0].family, "Noto Sans Mono");
    fs::remove_file(&path).unwrap();
    assert!(scan(fonts).is_empty());
}

#[test]
fn creating_the_temporary_folder_before_the_first_catalog_arrives_requests_a_rescan() {
    let dir = scratch();
    let staging = dir.path().join("Staging");
    fs::create_dir(&staging).unwrap();
    fs::copy(fixture(), staging.join("Trial.ttf")).unwrap();
    let session = dir.path().join(library::TEMPORARY);
    let roots = vec![(session.clone(), Source::Session)];
    let (send, changes) = std::sync::mpsc::channel();
    let mut monitor = library::Monitor::new(move || {
        let _ = send.send(());
    })
    .unwrap();
    let stop = AtomicBool::new(false);
    library::scan(roots.clone(), Vec::new(), &stop, Some(&mut monitor), |batch| {
        assert!(batch.entries.is_empty());
        // Another window publishes its font while this empty result is
        // in transit, before the recipient could start watching.
        if batch.complete {
            fs::rename(&staging, &session).unwrap();
        }
    });
    changes.recv_timeout(std::time::Duration::from_secs(3)).expect("temporary font was missed");
    let mut faces = Vec::new();
    library::scan(roots, Vec::new(), &stop, Some(&mut monitor), |batch| faces.extend(batch.entries));
    assert_eq!(faces.len(), 1);
    assert_eq!(faces[0].path, session.join("Trial.ttf"));
    assert_eq!(faces[0].source, Source::Session);
}

// Supply the contents of a disposable catalog to the window. Never ask
// the desktop for the account's actual font or collections directories.
fn managed_copy(dir: &Path, name: &str) -> Font {
    let path = dir.join(library::ACTIVE).join(name);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::copy(fixture(), &path).unwrap();
    face(&path, Source::Managed)
}

fn save_specimen(font: Font, favorites: Option<collections::Groups>) -> Value {
    let window = olo_kit::open_window(olo_kit::WindowOptions::new("Font Book", 860., 540.), Workspace::empty);
    let state = olo_kit::lint::drawn(&window, move |cx| {
        cx.update_main_view(|v: &mut Workspace, cx| {
            if let Some(groups) = favorites {
                v.groups = Arc::new(groups);
                v.filter = 5;
            }
            v.select(font, cx);
            v.agent_document(&json!({"action":"edit","op":"sample","role":"Heading","text":"Harbor lights"}), cx).unwrap();
            v.agent_document(&json!({"action":"edit","op":"axis","tag":"wght","value":637}), cx).unwrap();
            v.snapshot(cx)
        })
        .unwrap()
    });
    window.close();
    state
}

#[test]
fn reloading_a_specimen_keeps_the_selected_managed_copy_of_a_duplicate_face() {
    use olo_kit::lint::{self, drawn};
    let _lint = lint::Lint::new();
    let dir = scratch();
    let first = managed_copy(dir.path(), "A.ttf");
    let last = managed_copy(dir.path(), "Z.ttf");
    let saved = save_specimen(last.clone(), None);
    let wanted = last.path.clone();
    let next = olo_kit::open_window(olo_kit::WindowOptions::new("Font Book", 860., 540.), Workspace::empty);
    next.update(move |v, cx| {
        v.fonts = vec![first, last];
        v.restore(&saved, cx);
    });
    lint::until_drawn(&next, "the restored specimen", |v, _| v.sheet.is_some());
    let selected = drawn(&next, |cx| cx.update_main_view(|v: &mut Workspace, _| v.selected.clone().unwrap()).unwrap());
    next.close();
    assert_eq!(Change::for_font(&selected).unwrap().font().path, wanted);
}

#[test]
fn reloading_a_specimen_waits_for_the_other_windows_favorites() {
    use collections::{Edit, Groups};
    use olo_kit::lint::{self, drawn};
    let _lint = lint::Lint::new();
    let dir = scratch();
    let font = managed_copy(dir.path(), "Favorite.ttf");
    let path = dir.path().join("groups.json");
    let groups = Groups::change(&path, font.family.clone(), Edit::Favorite(true)).unwrap();
    let saved = save_specimen(font.clone(), Some(groups));
    let next = olo_kit::open_window(olo_kit::WindowOptions::new("Font Book", 860., 540.), Workspace::empty);
    next.update(move |v, cx| {
        v.fonts = vec![font];
        v.groups_busy = true;
        v.restore(&saved, cx);
    });
    lint::until_drawn(&next, "the catalog before the favorites arrive", |v, _| v.groups_busy && v.filtering.is_none());
    let groups = Groups::read(&path).unwrap();
    next.update(move |v, cx| v.message(Message(Event::Groups(Ok(Arc::new(groups)))), cx));
    lint::until_drawn(&next, "the favorite after reading collections", |v, _| v.sheet.is_some());
    let restored = drawn(&next, |cx| cx.update_main_view(|v: &mut Workspace, cx| v.snapshot(cx)).unwrap());
    next.close();
    assert_eq!(restored["sample"], "Harbor lights");
    assert_eq!(restored["draft"]["weight"], 637);
}

#[test]
fn two_windows_keep_separate_specimens_when_a_favorite_disappears_and_returns() {
    use collections::{Edit, Groups};
    use olo_kit::lint::{self, drawn};
    let _lint = lint::Lint::new();
    let dir = scratch();
    let font = managed_copy(dir.path(), "Favorite.ttf");
    let path = dir.path().join("groups.json");
    let favorite = |on| Arc::new(Groups::change(&path, font.family.clone(), Edit::Favorite(on)).unwrap());
    let open = || olo_kit::open_window(olo_kit::WindowOptions::new("Font Book", 860., 540.), Workspace::empty);
    let mut windows = [open(), open()];
    let groups = favorite(true);
    let proofs = [("Wharf", 637, "U+00E9", "é"), ("Ferry", 514, "U+0041", "A")];
    for (window, (text, weight, query, glyph)) in windows.iter().zip(proofs) {
        let (font, groups) = (font.clone(), groups.clone());
        window.update(move |v, cx| {
            v.fonts = vec![font];
            v.filter = 5;
            v.configure("glyphs", cx);
            v.message(Message(Event::Groups(Ok(groups))), cx);
        });
        lint::until_drawn(window, "the shared favorite", |v, _| v.sheet.is_some());
        window.update(move |v, cx| {
            v.agent_document(&json!({"action":"edit","op":"sample","text":text}), cx).unwrap();
            v.agent_document(&json!({"action":"edit","op":"axis","tag":"wght","value":weight}), cx).unwrap();
            v.group_name.update(cx, |f, cx| f.set_text(format!("{text} labels"), cx));
            v.jump.update(cx, |f, cx| f.set_text(query, cx));
            v.find_character(cx);
        });
        lint::until_drawn(window, "the selected character", move |v, _| v.marked == glyph.parse().ok());
    }
    let empty = favorite(false);
    for window in &windows {
        let empty = empty.clone();
        window.update(move |v, cx| v.message(Message(Event::Groups(Ok(empty))), cx));
        lint::until_drawn(window, "the empty favorites list", |v, _| v.selected.is_none() && v.sheet.is_none());
    }
    // One window reloads while neither has a selectable row.
    let saved = drawn(&windows[1], |cx| cx.update_main_view(|v: &mut Workspace, cx| v.snapshot(cx)).unwrap());
    windows[1].close();
    windows[1] = open();
    let entry = font.clone();
    windows[1].update(move |v, cx| {
        v.fonts = vec![entry];
        v.configure("glyphs", cx);
        v.restore(&saved, cx);
    });
    lint::until_drawn(&windows[1], "the empty list after handoff", |v, _| v.filtering.is_none() && v.selected.is_none());
    let restored = favorite(true);
    for (window, (text, weight, query, glyph)) in windows.iter().zip(proofs) {
        let restored = restored.clone();
        window.update(move |v, cx| v.message(Message(Event::Groups(Ok(restored))), cx));
        lint::until_drawn(window, "the returning favorite", |v, _| v.sheet.is_some());
        let state = drawn(window, |cx| cx.update_main_view(|v: &mut Workspace, cx| v.snapshot(cx)).unwrap());
        window.close();
        assert_eq!(state["sample"], text);
        assert_eq!(state["draft"]["weight"], weight);
        assert_eq!(state["glyphQuery"], query);
        assert_eq!(state["marked"], glyph);
        assert_eq!(state["groupName"], format!("{text} labels"));
    }
}

#[test]
fn moving_a_specimen_to_removed_and_back_preserves_its_variations() {
    use olo_kit::lint::{self, drawn};
    let _lint = lint::Lint::new();
    let dir = scratch();
    let mut font = managed_copy(dir.path(), "Variable.ttf");
    let saved = save_specimen(font.clone(), None);
    let window = olo_kit::open_window(olo_kit::WindowOptions::new("Font Book", 860., 540.), Workspace::empty);
    let installed = font.clone();
    window.update(move |v, cx| {
        v.fonts = vec![installed];
        v.restore(&saved, cx);
    });
    lint::until_drawn(&window, "the installed specimen", |v, _| v.sheet.is_some());
    for (source, scope) in [(Source::Removed, 4), (Source::Managed, 1)] {
        let path = Change::for_font(&font).unwrap().apply(dir.path(), &AtomicBool::new(false)).unwrap();
        font = face(&path, source);
        let moved = font.clone();
        window.update(move |v, cx| {
            v.fonts = vec![moved];
            v.filter = scope;
            v.filter(cx);
        });
        lint::until_drawn(&window, "the same face at its new location", move |v, _| v.sheet.as_ref().is_some_and(|s| s.data.font.source == source));
        let state = drawn(&window, |cx| cx.update_main_view(|v: &mut Workspace, cx| v.snapshot(cx)).unwrap());
        assert_eq!(state["sample"], "Harbor lights");
        assert_eq!(state["draft"]["weight"], 637);
    }
    window.close();
}

#[test]
fn installing_keeps_the_reviewed_bytes_and_restoring_never_replaces_a_new_font() {
    let dir = scratch();
    let data = dir.path().join("data");
    let download = dir.path().join("Sample.ttf");
    let original = fs::read(fixture()).unwrap();
    fs::write(&download, &original).unwrap();
    let install = Change::open(&download).unwrap();
    fs::write(&download, b"the file changed after review").unwrap();
    assert!(Change::open(&download).is_err());
    let running = AtomicBool::new(false);
    let active = install.apply(&data, &running).unwrap();
    assert_eq!(fs::read(&download).unwrap(), b"the file changed after review");
    assert_eq!(fs::read(&active).unwrap(), original);
    assert_eq!(install.apply(&data, &running).unwrap_err().kind(), io::ErrorKind::AlreadyExists);

    let remove = Change::for_font(&face(&active, Source::Managed)).unwrap();
    let removed = remove.apply(&data, &running).unwrap();
    assert!(!active.exists());
    let restore = Change::for_font(&face(&removed, Source::Removed)).unwrap();
    fs::write(&active, b"another file").unwrap();
    assert_eq!(restore.apply(&data, &running).unwrap_err().kind(), io::ErrorKind::AlreadyExists);
    assert_eq!(fs::read(&active).unwrap(), b"another file");
    assert_eq!(fs::read(&removed).unwrap(), original);
    fs::remove_file(&active).unwrap();
    assert_eq!(restore.apply(&data, &running).unwrap(), active);
    assert!(!removed.exists());
    assert_eq!(fs::read(&active).unwrap(), original);
}

#[test]
fn management_rejects_links_and_a_different_file_under_the_same_name() {
    let dir = scratch();
    let data = dir.path().join("data");
    let outside = dir.path().join("outside");
    fs::create_dir(&data).unwrap();
    fs::create_dir(&outside).unwrap();
    let source = dir.path().join("Regular.ttf");
    fs::copy(fixture(), &source).unwrap();
    let link = dir.path().join("link.ttf");
    symlink(&source, &link).unwrap();
    assert!(Change::open(&link).is_err());
    let install = Change::open(&source).unwrap();
    let running = AtomicBool::new(false);
    symlink(&outside, data.join("fonts")).unwrap();
    assert!(install.apply(&data, &running).is_err());
    assert_eq!(fs::read_dir(&outside).unwrap().count(), 0);
    fs::remove_file(data.join("fonts")).unwrap();
    let target = install.apply(&data, &running).unwrap();
    let remove = Change::for_font(&face(&target, Source::Managed)).unwrap();
    fs::rename(&target, dir.path().join("old.ttf")).unwrap();
    fs::write(&target, b"new occupant").unwrap();
    assert!(remove.apply(&data, &running).is_err());
    assert_eq!(fs::read(&target).unwrap(), b"new occupant");
    assert!(Change::for_font(&face(&source, Source::Opened)).is_none());
}

#[test]
fn the_specimen_uses_the_selected_weight_and_the_glyph_grid_maps_real_characters() {
    let running = AtomicBool::new(false);
    let font = face(&fixture(), Source::Bundled);
    let mut draft = studio::Draft { size: 36, weight: 200, ..Default::default() };
    draft.samples[0] = "A".into();
    let mut request = Request { font, mode: Mode::Specimen, draft, others: vec![], inks: [[0; 4]; 4], scale: 1.5, page: 0, ink: [0, 0, 0, 255], generation: 0 };
    let light = request.render(None, &running).unwrap();
    let ink = |sheet: &Sheet| sheet.lines[0].items[0].image.as_ref().unwrap().image.as_bytes(0).unwrap().chunks_exact(4).map(|pixel| u64::from(pixel[3])).sum::<u64>();
    request.draft.weight = 800;
    let bold = request.render(Some(light.data.clone()), &running).unwrap();
    assert!(ink(&bold) > ink(&light));
    request.mode = Mode::Glyphs;
    let grid = request.render(Some(bold.data), &running).unwrap();
    assert!(grid.glyphs.iter().any(|(ch, image)| *ch == 'A' && image.is_some()));
    assert!(grid.data.chars.iter().any(|(ch, _)| *ch == 'ß'));
    assert!(!grid.data.chars.iter().any(|(ch, _)| *ch == '\u{10FFFF}'));
}

#[test]
fn a_symbol_font_keeps_its_family_name_readable_after_the_sample_arrives() {
    use olo_kit::{agent, lint, review};
    // The Fedora dingbats face maps ASCII letters and digits to ornaments.
    let path = Path::new("/usr/share/fonts/urw-base35/D050000L.otf");
    if !path.is_file() {
        return;
    }
    let _lint = lint::Lint::new();
    let font = face(path, Source::System);
    let name = font.family.clone();
    let fonts = vec![font.clone(), face(&fixture(), Source::Bundled)];
    let window = olo_kit::open_window(olo_kit::WindowOptions::new("Font Book", 860., 540.), Workspace::empty);
    window.update(move |v, cx| {
        v.fonts = fonts;
        v.filter(cx);
    });
    lint::until_drawn(&window, "the dingbats sample", move |v, cx| {
        let p = theme::palette();
        [p.list_item_text, p.list_selected_item_text].into_iter().any(|ink| v.samples.get(&samples::Key::new(&font, cx.scale_factor(), ink)).is_some())
    });
    let rows = lint::drawn(&window, |cx| agent::tree(cx).nodes);
    let text = lint::drawn(&window, review::drawn_text);
    window.close();
    let row = rows.iter().find(|r| r.role == "Row" && r.name.as_deref().is_some_and(|s| s.starts_with(name.as_str()))).unwrap();
    assert!(text.iter().any(|t| t.label == name && (row.x..row.x + row.width).contains(&t.left) && (row.y..row.y + row.height).contains(&t.baseline)));
}

#[test]
fn layered_color_glyphs_reach_the_proof_and_the_character_grid() {
    // The Fedora emoji fixture is optional on other desktops.
    let source = Path::new("/usr/share/fonts/google-noto-color-emoji-fonts/Noto-COLRv1.ttf");
    if !source.is_file() {
        return;
    }
    let root = scratch();
    let copy = root.path().join("Trial.ttf");
    fs::copy(source, &copy).unwrap();
    let running = AtomicBool::new(false);
    let mut request = proof_request();
    request.font = face(&copy, Source::Opened);
    request.mode = Mode::Specimen;
    request.draft.samples[0] = "🙂".into();
    let proof = request.render(None, &running).unwrap();
    let colored = |picture: &preview::Picture| picture.image.as_bytes(0).unwrap().chunks_exact(4).any(|rgba| rgba[3] > 0 && rgba[0] != rgba[2]);
    assert!(proof.lines[0].items.iter().filter_map(|item| item.image.as_ref()).any(colored));
    let (_, index) = proof.data.find("U+1F642", None, &running).unwrap();
    request.page = index / preview::PAGE;
    request.mode = Mode::Glyphs;
    let grid = request.render(Some(proof.data), &running).unwrap();
    assert!(grid.glyphs.iter().any(|(ch, image)| *ch == '🙂' && image.as_ref().is_some_and(colored)));
}

#[test]
fn text_layers_preserve_ink_alpha_and_place_each_line_below_the_last() {
    let font = face(&fixture(), Source::Bundled);
    let options = text::Options::default();
    let paint = text::Paint { size: 32., scale: 1., ink: [12, 56, 204, 128], weight: 400, options: &options };
    let stop = AtomicBool::new(false);
    let single = text::bitmap(&font, "Ag", paint, &stop).unwrap();
    let pair = text::bitmap(&font, "Ag\nBrilliant", paint, &stop).unwrap();
    assert!(pair.width > single.width && pair.height >= single.height * 2);
    let stride = 4 * pair.width as usize;
    for (i, row) in single.rgba.chunks_exact(4 * single.width as usize).enumerate() {
        assert_eq!(row, &pair.rgba[i * stride..i * stride + row.len()]);
    }
    assert!(pair.rgba[stride * single.height as usize..].chunks_exact(4).any(|p| p == [12, 56, 204, 128]));
}

#[test]
fn batch_review_rejects_duplicate_or_damaged_fonts_and_keeps_temporary_copies_separate() {
    let dir = scratch();
    let a = dir.path().join("Sans.ttf");
    let b = dir.path().join("Mono.ttf");
    let home = dir.path().join("local");
    let runtime = dir.path().join("session");
    fs::copy(fixture(), &a).unwrap();
    fs::copy(&a, &b).unwrap();
    let original = fs::read(&a).unwrap();
    let stop = AtomicBool::new(false);
    let prepare = || manage::prepare(vec![a.clone(), b.clone()], None, &stop, |_, _| {});
    assert!(prepare().is_err());
    let mut damaged = original.clone();
    // Corrupt a directory checksum without changing the face the preview reads.
    damaged[16] ^= 1;
    fs::write(&b, damaged).unwrap();
    assert!(!face(&b, Source::Opened).issues.is_empty());
    assert!(prepare().is_err());
    assert!(!home.exists());

    fs::copy(fixture().with_file_name("NotoSansMono[wght].ttf"), &b).unwrap();
    let changes = prepare().unwrap();
    manage::apply(changes, &home, &stop, |_, _| {}).unwrap();
    let installed = [a.clone(), b.clone()].map(|path| face(&home.join(library::ACTIVE).join(path.file_name().unwrap()), Source::Managed));
    let remove = installed.iter().map(|f| Change::for_font(f).unwrap()).collect();
    manage::apply(remove, &home, &stop, |_, _| {}).unwrap();
    assert!(installed.iter().all(|f| !f.path.exists()));
    assert_eq!(fs::read_dir(home.join(library::REMOVED)).unwrap().count(), 2);
    let opened = face(&a, Source::Opened);
    let activate = manage::prepare(vec![a.clone()], Some(opened.stamp), &stop, |_, _| {}).unwrap();
    let path = manage::apply(activate, &runtime, &stop, |_, _| {}).unwrap();
    assert_eq!(fs::read(&path).unwrap(), original);
    assert!(path.starts_with(runtime.join(library::TEMPORARY)));
    let deactivate = Change::Deactivate(face(&path, Source::Session));
    assert!(deactivate.apply(&home, &stop).is_err());
    deactivate.apply(&runtime, &stop).unwrap();
    assert!(!path.exists());
    assert_eq!(fs::read(&a).unwrap(), original);
}

#[test]
fn collection_edits_keep_other_metadata_and_leave_an_unknown_format_untouched() {
    use collections::{Edit, Groups};
    let dir = scratch();
    let path = dir.path().join("collections.json");
    let mut data = json!({"favorites":[],"collections":{},"tags":{},"notes":{"Marine":"See pages 3 and 9"}});
    let document = data.to_string().replacen('{', r#"{"externalID":123456789012345678901234567890,"#, 1);
    fs::write(&path, document).unwrap();
    Groups::change(&path, "Marine".into(), Edit::Favorite(true)).unwrap();
    let contents = fs::read_to_string(&path).unwrap();
    let saved: Value = serde_json::from_str(&contents).unwrap();
    assert_eq!(saved["notes"], data["notes"]);
    assert!(contents.contains("123456789012345678901234567890"));
    assert_eq!(saved["favorites"], json!(["Marine"]));

    data["version"] = json!(99);
    let future = data.to_string();
    fs::write(&path, &future).unwrap();
    assert!(Groups::change(&path, "Marine".into(), Edit::Favorite(false)).is_err());
    assert_eq!(fs::read_to_string(&path).unwrap(), future);
}

#[test]
fn shared_collections_survive_other_windows_and_filter_the_actual_characters_and_weights() {
    use collections::{Edit, Groups, Query};
    let dir = scratch();
    let path = dir.path().join("Font Book/groups.json");
    let a = face(&fixture(), Source::Bundled);
    let b = face(&fixture().with_file_name("NotoSansMono[wght].ttf"), Source::Bundled);
    Groups::change(&path, a.family.clone(), Edit::Favorite(true)).unwrap();
    for font in [&a, &b] {
        Groups::change(&path, font.family.clone(), Edit::Group { tag: false, name: "Publication".into(), add: true }).unwrap();
    }
    Groups::change(&path, b.family.clone(), Edit::Group { tag: true, name: "Terminal".into(), add: true }).unwrap();
    let saved = Groups::read(&path).unwrap();
    let fonts = vec![a.clone(), b.clone()];
    let query = Query { class: 3, weight: 7, language: collections::LANGUAGES.iter().position(|l| l.0 == "German").unwrap(), collection: "Publication".into(), ..Query::default() };
    let result = query.filtered(fonts.clone(), &saved, 0, "terminal");
    assert_eq!(result.len(), 1);
    assert_eq!(result[0].name, b.family);
    assert_eq!(Query::default().filtered(fonts.clone(), &saved, 5, "")[0].name, a.family);
    let duplicate = dir.path().join("duplicate.ttf");
    fs::copy(fixture(), &duplicate).unwrap();
    let mut fonts = fonts;
    fonts.push(face(&duplicate, Source::Opened));
    let duplicates = Query::default().filtered(fonts, &saved, 6, "");
    assert_eq!(duplicates.len(), 1);
    assert_eq!(duplicates[0].styles.len(), 2);
    fs::write(&path, b"incomplete file").unwrap();
    assert!(Groups::change(&path, "New".into(), Edit::Favorite(true)).is_err());
    assert_eq!(fs::read(&path).unwrap(), b"incomplete file");
}

fn proof_request() -> Request {
    let font = face(&fixture(), Source::Bundled);
    let mono = face(&fixture().with_file_name("NotoSansMono[wght].ttf"), Source::Bundled);
    let mut draft = studio::Draft::default();
    draft.samples[0] = "Office & file".into();
    draft.samples[1] = "Several lines of text for testing how the body type reads.".into();
    let pin = draft.pin(&mono);
    Request { font, mode: Mode::Compare, draft, others: vec![(mono, pin)], inks: [[0, 0, 0, 255]; 4], scale: 1., page: 0, ink: [0, 0, 0, 255], generation: 1 }
}

#[test]
fn proof_views_compare_the_same_text_then_pair_distinct_text_and_find_named_glyphs() {
    let stop = AtomicBool::new(false);
    let mut request = proof_request();
    let comparison = request.render(None, &stop).unwrap();
    assert_eq!(comparison.labels.len(), 2);
    assert!(comparison.lines.len() >= 6);
    assert!(comparison.lines.chunks_exact(2).all(|row| row[0].text == row[1].text));
    assert!(comparison.lines.iter().any(|l| l.text == request.draft.samples[1]));
    assert_ne!(comparison.lines[0].layout(800.).width, comparison.lines[1].layout(800.).width);
    let data = comparison.data;
    let mut languages = request.clone();
    let latin = face(&fixture().with_file_name("Sora[wght].ttf"), Source::Bundled);
    languages.others = vec![(latin.clone(), languages.draft.pin(&latin))];
    languages.draft.samples[0] = studio::LANGUAGE_SAMPLE.into();
    let proof = languages.render(Some(data.clone()), &stop).unwrap();
    assert!(!proof.unsupported[0].contains('Α'));
    assert!(proof.unsupported[1].contains('Α'));
    assert_eq!(proof.lines[0].text, proof.lines[1].text);
    for name in ["ß", "U+00DF", "LATIN SMALL LETTER SHARP S", "small sharp"] {
        assert_eq!(data.find(name, None, &stop).unwrap().0, 'ß');
    }
    request.mode = Mode::Pair;
    let pair = request.render(Some(data.clone()), &stop).unwrap();
    assert_eq!(pair.lines[1].text, request.draft.samples[1]);
    let joined = pair.lines[0].items.len();
    request.draft.options.ligatures = false;
    let separate = request.render(Some(data.clone()), &stop).unwrap();
    assert!(separate.lines[0].items.len() > joined);
    request.mode = Mode::Interface;
    request.draft.samples[2] = "Save a copy".into();
    request.draft.samples[3] = "ls -l".into();
    let mockup = request.render(Some(data), &stop).unwrap();
    assert_eq!(mockup.lines[2].text, "Save a copy");
    assert!(mockup.lines[3].text.ends_with("ls -l"));
    let symbols = face(&fixture().with_file_name("NotoSansSymbols2-Regular.ttf"), Source::Bundled);
    let other = (0x2100..=0x1ffff).filter_map(char::from_u32).find(|&ch| symbols.covers(ch) && !request.font.covers(ch)).unwrap();
    request.mode = Mode::Specimen;
    request.draft.samples[0] = format!("A{other}{other}");
    let mut sheet = request.render(None, &stop).unwrap();
    sheet.check_coverage(&[symbols.clone()], &request.draft, &stop);
    assert_eq!(sheet.missing.len(), 1);
    assert!(sheet.missing[0].1.as_ref().unwrap().contains(&symbols.family));
}

#[test]
fn exact_face_export_offers_formatted_text_and_an_image_and_never_overwrites_an_unreviewed_pdf() {
    let dir = scratch();
    let stop = AtomicBool::new(false);
    let mut request = proof_request();
    request.draft.samples[3] = "unrelated text".into();
    let clip = proof::copy(request.clone(), &stop).unwrap();
    assert_eq!(clip.text().unwrap(), "Office & file");
    assert!(clip.entries().iter().any(|entry| matches!(entry,olo_kit::ClipboardEntry::Data(data) if data.mime=="image/png" && data.bytes.starts_with(b"\x89PNG"))));
    assert!(clip.entries().iter().any(|entry| matches!(entry,olo_kit::ClipboardEntry::Data(data) if data.mime=="text/html" && String::from_utf8_lossy(&data.bytes).contains("Office &amp; file"))));
    let specimen = |clip: &olo_kit::ClipboardItem| -> Value {
        clip.entries()
            .iter()
            .find_map(|entry| match entry {
                olo_kit::ClipboardEntry::Data(data) if data.mime == proof::MIME => {
                    assert!(data.bytes.len() <= 64 << 10);
                    let text = std::str::from_utf8(&data.bytes).unwrap();
                    assert!(!text.contains("unrelated text") && !text.contains(".ttf"));
                    serde_json::from_str(text).ok()
                }
                _ => None,
            })
            .unwrap()
    };
    let heading = specimen(&clip);
    assert_eq!(heading["version"], 1);
    assert_eq!(heading["text"], "Office & file");
    assert_eq!(heading["family"], request.font.family);
    assert_eq!(heading["style"], request.font.style);
    assert!(!heading.to_string().contains("Several lines"));
    assert_eq!(studio::Draft::decode(&heading).unwrap().samples[0], "Office & file");
    let mut pair = request.clone();
    pair.mode = Mode::Pair;
    pair.draft.role = 1;
    pair.others[0].1.weight = 700;
    let body = specimen(&proof::copy(pair, &stop).unwrap());
    assert_eq!(body["text"], request.draft.samples[1]);
    assert_eq!(body["family"], request.others[0].0.family);
    assert_eq!(body["weight"], 700);
    assert_eq!(body["pointSize"], request.draft.body_size);
    assert_eq!(body["mono"], true);
    assert_eq!(body["color"], json!([0, 0, 0, 255]));
    assert!(!body.to_string().contains("Office & file"));
    let pages = proof::pages(request, olo_print::PAPERS[0], &stop, |_, _| {}).unwrap();
    let rows = pages.iter().flat_map(|p| p.items.iter()).filter(|item| matches!(item, olo_print::Item::Image { .. })).count();
    assert!(rows >= 6, "A comparison prints both faces at display and reading sizes");
    let pdf = olo_print::pdf(&pages, "Face comparison").unwrap();
    assert!(pdf.starts_with(b"%PDF"));
    let path = dir.path().join("Comparison.pdf");
    proof::save(&path, None, &pdf, &stop).unwrap();
    assert_eq!(fs::read(&path).unwrap(), pdf);
    let expected = olo_kit::files::Identity::at(&path).unwrap();
    fs::rename(&path, dir.path().join("first.pdf")).unwrap();
    fs::write(&path, b"Newer copy").unwrap();
    assert!(proof::save(&path, expected, &pdf, &stop).is_err());
    assert_eq!(fs::read(&path).unwrap(), b"Newer copy");
}

#[test]
fn private_preview_edits_are_undoable_and_crash_recovery_never_reopens_the_source() {
    use olo_kit::{
        WindowOptions,
        lint::{self, drawn},
    };
    let _lint = lint::Lint::new();
    let dir = scratch();
    let path = dir.path().join("Trial.ttf");
    fs::copy(fixture(), &path).unwrap();
    let open = || olo_kit::open_window(WindowOptions::new("Font Book", 860., 540.), Workspace::empty);
    let first = open();
    let source = path.clone();
    first.update(move |v, cx| v.open_files(vec![source], cx));
    lint::until_drawn(&first, "a private preview", |v, _| v.sheet.is_some() && !v.document_paths().is_empty());
    let edit = |request: Value| drawn(&first, move |cx| cx.update_main_view(|v: &mut Workspace, cx| v.agent_document(&request, cx)).unwrap());
    let original = edit(json!({"action":"inspect"})).unwrap();
    assert!(original.get("familyCount").is_none() && original.get("families").is_none());
    let page = edit(json!({"action":"inspect","limit":1})).unwrap();
    assert_eq!(page["families"].as_array().unwrap().len(), 1);
    assert_eq!(page["revision"], original["revision"]);
    first.update(|v, cx| v.configure("interface", cx));
    let ui = edit(json!({"action":"inspect"})).unwrap();
    assert_ne!(original["revision"], ui["revision"]);
    assert!(edit(json!({"action":"edit","op":"size","size":56,"revision":original["revision"]})).is_err());
    assert_eq!(edit(json!({"action":"inspect"})).unwrap()["activeSize"], 14);
    first.update(|v, cx| v.configure("specimen", cx));
    assert!(edit(json!({"action":"edit","op":"install","path":path})).is_err());
    assert!(edit(json!({"action":"edit","op":"axis","tag":"wght","value":9999})).is_err());
    let edited = edit(json!({"action":"edit","op":"sample","role":"Heading","text":"Private specimen"})).unwrap();
    assert_eq!(edited["draft"]["samples"][0], "Private specimen");
    let sized = edit(json!({"action":"edit","op":"size","size":56,"revision":edited["revision"]})).unwrap();
    assert_eq!(sized["draft"]["size"], 56);
    assert!(edit(json!({"action":"edit","op":"undo","revision":edited["revision"]})).is_err());
    let undone = edit(json!({"action":"edit","op":"undo"})).unwrap();
    assert_eq!(undone["draft"]["size"], 28);
    assert_eq!(undone["draft"]["samples"][0], "Private specimen");
    assert_eq!(edit(json!({"action":"edit","op":"redo"})).unwrap()["draft"]["size"], 56);
    let capture = drawn(&first, |cx| cx.update_main_view(|v: &mut Workspace, cx| v.recovery(cx)).unwrap());
    first.close();
    let mut state = capture();
    assert!(!state.to_string().contains("Trial.ttf"));
    state["preview"] = json!({"path":path});
    fs::remove_file(&path).unwrap();
    let next = open();
    let recovered = drawn(&next, move |cx| cx.update_main_view(|v: &mut Workspace, cx| (v.recover(&state, cx), v.recovery_revision(cx), v.document_paths(), v.snapshot(cx))).unwrap());
    next.close();
    assert!(recovered.0 && recovered.1.is_some());
    assert!(recovered.2.is_empty());
    assert_eq!(recovered.3["sample"], "Private specimen");
    assert_eq!(recovered.3["size"], 56);
    assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 0);
}

#[test]
fn a_clean_launch_restores_the_inspector_without_carrying_over_the_previous_draft() {
    use olo_kit::{
        WindowOptions,
        lint::{self, drawn},
    };
    let _lint = lint::Lint::new();
    let open = || olo_kit::open_window(WindowOptions::new("Font Book", 940., 540.), Workspace::empty);
    let first = open();
    let layout = drawn(&first, |cx| {
        cx.update_main_view(|v: &mut Workspace, cx| {
            v.command("font-typeset", cx);
            v.studio.pane = v.studio.pane.clone().restored(Some(287.), false);
            v.agent_document(&json!({"action":"edit","op":"sample","text":"Private draft"}), cx).unwrap();
            v.layout_preferences()
        })
        .unwrap()
    });
    first.close();
    assert!(!layout.to_string().contains("Private draft"));
    let next = open();
    let restored = drawn(&next, move |cx| {
        cx.update_main_view(|v: &mut Workspace, cx| {
            v.restore_layout_preferences(&layout, cx);
            v.snapshot(cx)
        })
        .unwrap()
    });
    next.close();
    assert_eq!(restored["paneWidth"], 287.);
    assert_eq!(restored["panel"], 1);
    assert_eq!(restored["sample"], "");
}

#[test]
fn a_proof_requires_a_click_and_one_undo_restores_the_previous_specimen() {
    use olo_kit::{
        MouseButton, WindowOptions, agent,
        lint::{self, DRAWN_GUARD, drawn},
        point, px,
    };
    let _lint = lint::Lint::new();
    let dir = scratch();
    let path = dir.path().join("Preview.ttf");
    fs::copy(fixture(), &path).unwrap();
    let companion = face(&fixture().with_file_name("Sora[wght].ttf"), Source::Bundled);
    let window = olo_kit::open_window(WindowOptions::new("Font Book", 760., 560.), Workspace::empty);
    window.update(move |v, cx| {
        v.fonts = vec![companion];
        v.open_files(vec![path], cx);
    });
    lint::until_drawn(&window, "the font preview", |v, _| v.sheet.is_some());
    let choose = |mode: &'static str, copy: &'static str| {
        window.update(move |v, cx| {
            v.configure(mode, cx);
            v.configure(mode, cx);
        });
        lint::until_drawn(&window, "the proof sample", move |v, _| v.rendering.is_none() && v.sheet.as_ref().and_then(|s| s.lines.first()).is_some_and(|line| line.text.contains(copy)));
    };
    let click = |name: &'static str| {
        let at = drawn(&window, move |cx| {
            let node = agent::tree(cx).nodes.into_iter().find(|n| n.role == "Button" && n.name.as_deref() == Some(name) && n.enabled).unwrap();
            point(px(node.x + node.width / 2.), px(node.y + node.height / 2.))
        });
        for down in [true, false] {
            drawn(&window, move |cx| cx.headless_button(at, MouseButton::Left, down)).recv_timeout(DRAWN_GUARD).unwrap();
        }
    };
    let snapshot = || drawn(&window, |cx| cx.update_main_view(|v: &mut Workspace, cx| v.snapshot(cx)).unwrap());
    let original = snapshot();
    choose("compare:languages", "Αθήνα");
    let top =
        drawn(&window, |cx| agent::tree(cx).nodes.into_iter().filter(|node| node.role == "Image" && node.value.as_deref() == Some(studio::LANGUAGE_SAMPLE)).map(|node| node.y).collect::<Vec<_>>());
    assert_eq!(top.len(), 2);
    assert_eq!(top[0], top[1], "Unequal warnings must not stagger the samples");
    assert_eq!(snapshot()["dirty"], false);
    assert_eq!(snapshot()["draft"], original["draft"]);
    click("Cancel");
    window.update(|v, cx| {
        v.agent_document(&json!({"action":"edit","op":"sample","text":"Private title"}), cx).unwrap();
    });
    let prior = snapshot();
    choose("compare:figures", "11.11");
    assert_eq!(snapshot()["sample"], "Private title");
    click("Use Sample");
    let figures = snapshot();
    assert_eq!(figures["draft"]["options"]["numerals"], "tnum");
    assert_eq!(figures["size"], 24);
    window.update(|v, cx| {
        v.command("undo", cx);
    });
    assert_eq!(snapshot()["draft"], prior["draft"]);
    choose("pair:editorial", "The night ferry");
    click("Use Sample");
    assert_eq!(snapshot()["size"], 36);
    window.update(|v, cx| {
        v.command("undo", cx);
    });
    assert_eq!(snapshot()["draft"], prior["draft"]);
    window.close();
}

#[test]
fn a_found_glyph_stays_in_view_while_moving_between_displays() {
    use olo_kit::{
        WindowOptions, agent,
        lint::{self, drawn},
    };
    let _lint = lint::Lint::new();
    let dir = scratch();
    let path = dir.path().join("Preview.ttf");
    fs::copy(fixture(), &path).unwrap();
    let open = || olo_kit::open_window(WindowOptions::new("Font Book", 760., 500.), Workspace::empty);
    let mut window = open();
    window.update(move |v, cx| {
        v.configure("glyphs", cx);
        v.open_files(vec![path], cx);
    });
    lint::until_drawn(&window, "the character grid", |v, _| v.sheet.as_ref().is_some_and(|s| !s.glyphs.is_empty()));
    assert!(drawn(&window, olo_kit::review::drawn_text).iter().any(|t| t.label == "Name, character or U+0041"));
    window.update(|v, cx| {
        v.jump.focus(cx);
        cx.resize_window(olo_kit::size(olo_kit::px(320.), olo_kit::px(500.)));
    });
    lint::until_drawn(&window, "the narrow glyph search", |v, cx| !cx.resize_pending() && v.room.width == olo_kit::px(320.));
    assert!(drawn(&window, olo_kit::review::drawn_text).iter().any(|t| t.label == "A or U+0041"));
    window.update(|v, cx| {
        v.jump.update(cx, |field, cx| field.set_text("U+00E9", cx));
        cx.resize_window(olo_kit::size(olo_kit::px(760.), olo_kit::px(500.)));
    });
    lint::until_drawn(&window, "the wider glyph search", |v, cx| !cx.resize_pending() && v.room.width == olo_kit::px(760.));
    window.update(|v, cx| {
        assert!(v.jump.is_focused(cx));
        v.find_character(cx);
    });
    for (scale, restore) in [(1., false), (1.75, false), (1., true)] {
        if restore {
            let saved = drawn(&window, |cx| cx.update_main_view(|v: &mut Workspace, cx| v.snapshot(cx)).unwrap());
            window.close();
            window = open();
            window.update(move |v, cx| {
                v.configure("glyphs", cx);
                v.restore(&saved, cx);
            });
        }
        drawn(&window, move |cx| cx.set_headless_scale(scale));
        lint::until_drawn(&window, "é at the new scale", move |v, cx| {
            cx.scale_factor() == scale && v.marked == Some('é') && v.rendering.is_none() && v.sheet.as_ref().is_some_and(|s| !s.glyphs.is_empty())
        });
        drawn(&window, |cx| {
            let nodes = agent::tree(cx).nodes;
            let named = |name: &str| nodes.iter().find(|n| n.name.as_deref() == Some(name)).unwrap();
            let glyph = named("U+00E9");
            let search = named("Find character");
            assert_eq!(search.value.as_deref(), Some("U+00E9"));
            assert_eq!(glyph.checked, Some(true));
            assert_eq!(nodes.iter().filter(|n| n.name.as_deref().is_some_and(|s| s.starts_with("U+")) && n.checked == Some(true)).count(), 1);
            assert!(glyph.y >= search.y + search.height);
            assert!(glyph.y + glyph.height <= named("Install Font…").y);
        });
    }
    window.close();
}

#[test]
fn rearranging_the_controls_keeps_the_same_font_and_editable_specimen() {
    use olo_kit::{
        WindowOptions, agent,
        lint::{self, drawn},
        parts::Part,
    };
    let _lint = lint::Lint::new();
    let dir = scratch();
    let path = dir.path().join("Local.ttf");
    fs::copy(fixture(), &path).unwrap();
    let window = olo_kit::open_window(WindowOptions::new("Font Book", 920., 570.), Workspace::empty);
    window.update(move |v, cx| v.open_files(vec![path], cx));
    lint::until_drawn(&window, "the local font", |v, _| v.sheet.is_some());
    window.update(|v, cx| {
        v.agent_document(&json!({"action":"edit","op":"sample","text":"Harbor lights"}), cx).unwrap();
    });
    lint::until_drawn(&window, "the new title", |v, _| v.sheet.as_ref().and_then(|s| s.lines.first()).is_some_and(|l| l.text == "Harbor lights"));
    let controls = |below: bool| {
        let leaf = |kind: &str| Part { kind: kind.to_owned(), ..Part::default() };
        let editor = if below { Part { children: vec![leaf("SpecimenEditor"), leaf("SpecimenSize")], ..leaf("Row") } } else { leaf("SpecimenEditor") };
        let proof = leaf("FontProof");
        let children = if below { vec![proof, editor] } else { vec![editor, proof] };
        Arc::new(Part { children, ..leaf("DocumentModel") })
    };
    let inspect = || drawn(&window, |cx| agent::tree(cx).nodes);
    for below in [true, false] {
        let tree = controls(below);
        window.update(move |v, cx| v.set_composition(Some(tree), cx));
        let nodes = inspect();
        let title = |role: &str| nodes.iter().find(|n| n.role == role && n.value.as_deref() == Some("Harbor lights")).unwrap().y;
        assert_eq!(title("TextInput") > title("Image"), below);
        if !below {
            // An editor on its own line leaves the rest of the window
            // to the proof, even outside Font Book's usual control row.
            assert!(title("Image") - title("TextInput") < 3. * olo_kit::metrics::CONTROL_HEIGHT);
        }
        assert!(!nodes.iter().any(|n| n.role == "Toolbar" || matches!(n.name.as_deref(), Some("Specimen text" | "Find a font" | "Install Font…"))));
    }
    window.update(|v, cx| v.set_composition(None, cx));
    let legacy = inspect();
    assert!(legacy.iter().any(|n| n.role == "Toolbar"));
    assert!(legacy.iter().any(|n| n.role == "Image" && n.value.as_deref() == Some("Harbor lights")));
    window.close();
}
