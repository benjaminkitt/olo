use std::{
    fs,
    os::unix::fs::{FileExt as _, symlink},
    path::PathBuf,
    sync::atomic::AtomicBool,
};

use super::{Mode, Report, Status, engine, images::Request};

fn pair() -> (tempfile::TempDir, [PathBuf; 2]) {
    let dir = tempfile::Builder::new().prefix("olo-compare-").tempdir_in("/var/tmp").unwrap();
    let paths = ["left", "right"].map(|name| dir.path().join(name));
    (dir, paths)
}

fn report(paths: &[PathBuf; 2]) -> Report {
    let mode = engine::mode_for(paths).unwrap();
    engine::compare(mode, paths, &AtomicBool::new(false), |_, _| {}).unwrap()
}

#[test]
fn inserted_lines_stay_on_their_side_and_a_missing_final_newline_is_visible() {
    let (_dir, paths) = pair();
    fs::write(&paths[0], "north\neast\nsouth\nwest\n").unwrap();
    fs::write(&paths[1], "north\nnew\neast\nsouth\nwest").unwrap();
    let Report::Files(lines) = report(&paths) else { panic!("Expected text") };
    assert_eq!(lines.hunks, [1, 4]);
    assert!(lines.range_at(2).is_none(), "a matching line cannot copy the previous edit");
    assert!(lines.rows[1].cells[0].is_none());
    assert_eq!(lines.rows[2].cells.each_ref().map(|c| c.as_ref().unwrap().number), [2, 3]);
    let end = lines.rows[4].cells.each_ref().map(|c| &c.as_ref().unwrap().text);
    assert_ne!(end[0], end[1]);
}

#[test]
fn large_files_reveal_a_change_past_the_text_limit() {
    let (_dir, paths) = pair();
    let at = (9 << 20) + 31;
    for path in &paths {
        fs::File::create(path).unwrap().set_len(at + 1).unwrap();
    }
    fs::OpenOptions::new().write(true).open(&paths[1]).unwrap().write_all_at(&[0xff], at).unwrap();
    let Report::Files(lines) = report(&paths) else { panic!("Expected byte comparison") };
    assert_eq!(lines.first_byte, Some(at));
    let changed = &lines.rows[lines.hunks[0]];
    assert!(changed.cells[1].as_ref().unwrap().text.contains("FF"));
}

#[test]
fn folders_compare_contents_and_never_follow_links_even_on_reopen() {
    let (_dir, paths) = pair();
    for path in &paths {
        fs::create_dir_all(path.join("docs")).unwrap();
        fs::write(path.join("same"), b"equal").unwrap();
        symlink(path, path.join("loop")).unwrap();
    }
    fs::write(paths[0].join("docs/note"), b"old").unwrap();
    fs::write(paths[1].join("docs/note"), b"new").unwrap();
    fs::create_dir(paths[0].join("empty")).unwrap();
    fs::write(paths[1].join("docs/new"), b"added").unwrap();
    let Report::Folders(entries) = report(&paths) else { panic!("Expected a folder comparison") };
    let entry = |name: &str| entries.iter().find(|row| row.path == std::path::Path::new(name)).unwrap();
    assert_eq!(entry("same").status, Status::Same);
    assert_eq!(entry("docs/note").status, Status::Changed);
    assert!(entry("docs/note").can_open());
    assert_eq!(entry("docs/new").status, Status::Right);
    assert_eq!(entry("empty").status, Status::Left);
    assert_eq!(entry("loop").status, Status::SkippedLink);
    assert_eq!(entries.len(), 5);

    fs::rename(paths[1].join("docs"), paths[1].join("old")).unwrap();
    symlink(paths[0].join("docs"), paths[1].join("docs")).unwrap();
    let files = paths.map(|path| path.join("docs/note"));
    assert!(engine::compare(Mode::Files, &files, &AtomicBool::new(false), |_, _| {}).is_err());
}

#[test]
fn the_difference_picture_keeps_an_alpha_change_when_shrunk_and_counts_missing_pixels() {
    let (_dir, paths) = pair();
    let paths = paths.map(|p| p.with_extension("png"));
    let mut pixels = image::RgbaImage::from_pixel(16, 16, image::Rgba([90, 100, 120, 255]));
    pixels.save(&paths[0]).unwrap();
    pixels.get_pixel_mut(15, 15)[3] = 150;
    pixels.save(&paths[1]).unwrap();
    let Report::Images(images) = report(&paths) else { panic!("Expected image inspection") };
    assert_eq!(images.changed, 1);
    assert_eq!(images.regions, [[15, 15, 15, 15]]);
    let tiny = images.preview(Request { difference: true, ..Default::default() }, &AtomicBool::new(false)).unwrap();
    assert_eq!(tiny.frames[0].as_bytes(0).unwrap(), &[255; 4]);

    image::RgbaImage::new(3, 1).save(&paths[0]).unwrap();
    image::RgbaImage::new(1, 3).save(&paths[1]).unwrap();
    let Report::Images(images) = report(&paths) else { panic!("Expected image inspection") };
    assert_eq!(images.changed, 4);
}

#[test]
fn legacy_three_choice_toolbar_keeps_the_selected_images_in_difference_view() {
    use super::Workspace;
    use olo_kit::{Child, Cx, Element, View, WindowOptions, lint};
    struct Host {
        pane: Child<Workspace>,
        last: String,
    }
    impl View for Host {
        type Message = ();
        fn body(&mut self, _: &mut Cx<Self>) -> Element {
            self.pane.element()
        }
    }
    let _lint = lint::Lint::new();
    let (_dir, paths) = pair();
    let paths = paths.map(|p| p.with_extension("png"));
    for (i, p) in paths.iter().enumerate() {
        image::RgbaImage::new(2 + i as u32, 2).save(p).unwrap();
    }
    let window = olo_kit::open_window(WindowOptions::new("Compare", 720., 520.), |cx: &mut Cx<Host>| {
        let pane = cx.new_view(Workspace::new);
        cx.subscribe(&pane, |host, mode: &String, cx| {
            host.last = mode.clone();
            let selected = match mode.as_str() {
                "folders" => "folders",
                "images" => "images",
                _ => "files",
            };
            host.pane.update(cx, |view, cx| view.configure(selected, cx));
        });
        Host { pane, last: String::new() }
    });
    window.update(move |host, cx| host.pane.update(cx, |v, cx| v.open_files(paths.into(), cx)));
    lint::until_drawn(&window, "the image pair", |host, cx| host.pane.read(cx).progress.is_none());
    window.update(|host, cx| {
        host.last.clear();
        host.pane.update(cx, |v, cx| {
            v.command("difference", cx);
        });
    });
    lint::until_drawn(&window, "the toolbar choice", |host, _| !host.last.is_empty());
    lint::drawn(&window, |cx| {
        cx.update_main_view(|host: &mut Host, cx| {
            let view = host.pane.read(cx);
            assert_eq!(host.last, "images");
            assert_eq!(view.display_mode(), "difference");
            assert_eq!(view.document_paths().len(), 2);
        })
        .unwrap()
    });
    window.close();
}

#[test]
fn fitting_a_smaller_window_keeps_both_images_whole_from_the_first_frame() {
    use olo_kit::{WindowOptions, agent, lint, px, size};

    let _lint = lint::Lint::new();
    let (_dir, paths) = pair();
    let paths = paths.map(|path| path.with_extension("png"));
    for path in &paths {
        image::RgbaImage::from_pixel(512, 512, image::Rgba([150, 80, 90, 255])).save(path).unwrap();
    }
    let window = olo_kit::open_window(WindowOptions::new("Compare", 720., 520.), super::Workspace::new);
    window.update(move |v, cx| v.open_files(paths.into(), cx));
    let ready = |_: &mut super::Workspace, cx: &mut olo_kit::Cx<super::Workspace>| agent::tree(cx).nodes.iter().filter(|n| n.role == "Image" && !n.busy).count() == 2;
    lint::until_drawn(&window, "the two fitted images", ready);
    let small = size(px(360.), px(220.));
    let (send, frames) = std::sync::mpsc::channel();
    window.with(move |cx| cx.resize_window(small));
    lint::until_drawn(&window, "the first frame in the smaller window", move |_, cx| {
        if cx.resize_pending() || cx.viewport_size() != small {
            return false;
        }
        let sizes = agent::tree(cx).nodes.into_iter().filter(|n| n.role == "Image").map(|n| (n.width, n.height)).collect::<Vec<_>>();
        let _ = send.send(sizes);
        true
    });
    let first = frames.try_recv().unwrap();
    assert_eq!(first.len(), 2);
    assert!(first.iter().all(|(w, h)| *w > 0. && (w - h).abs() <= 1.), "the square previews were cropped to {first:?}");
    lint::until_drawn(&window, "both resampled images", ready);
    window.close();
}

#[test]
fn inspecting_a_folder_entry_reveals_each_change_and_returns_to_the_selected_pair() {
    use super::Workspace;
    use olo_kit::{View as _, WindowOptions, lint};
    use std::os::unix::ffi::OsStrExt as _;

    let _lint = lint::Lint::new();
    let (_dir, mut paths) = pair();
    paths[1].set_file_name(std::ffi::OsStr::from_bytes(b"right-\xff"));
    let common: String = (0..80).map(|i| format!("unchanged {i}\n")).collect();
    for (side, path) in paths.iter().enumerate() {
        fs::create_dir(path).unwrap();
        fs::write(path.join("notes.txt"), format!("start-{side}\n{common}end-{side}\n")).unwrap();
    }
    let window = olo_kit::open_window(WindowOptions::new("Compare", 638., 280.), Workspace::new);
    let selected = || {
        lint::until_drawn(&window, "the selected comparison", |v, _| v.progress.is_none());
        lint::nodes(&window).into_iter().find(|n| n.role == "Row" && n.selected == Some(true)).and_then(|n| n.name).unwrap()
    };
    let command = |name: &'static str| {
        window.update(move |v, cx| {
            v.command(name, cx);
        });
    };
    let added = paths[0].join("added.txt");
    window.update(move |v, cx| v.open_files(paths.into(), cx));
    assert!(selected().contains("notes.txt"));
    command("inspect");
    assert!(selected().contains("start-0"));
    command("next");
    assert!(selected().contains("end-1"));
    let saved = lint::drawn(&window, |cx| cx.update_main_view(|v: &mut Workspace, cx| v.snapshot(cx)).unwrap());
    command("folders");
    assert!(selected().contains("notes.txt"));
    window.update(move |v, cx| v.restore(&saved, cx));
    assert!(selected().contains("end-1"));
    fs::write(added, "created during inspection").unwrap();
    command("folders");
    assert!(selected().contains("notes.txt"));
    assert!(lint::nodes(&window).iter().any(|n| n.role == "Row" && n.name.as_deref().is_some_and(|s| s.contains("added.txt"))));
    window.close();
}

#[test]
fn copying_an_insert_is_reversible_and_preserves_the_original_encoding() {
    use super::{
        editor::Editing,
        files::{self, Filters},
    };
    use std::sync::Arc;
    let (_dir, paths) = pair();
    let texts = ["title\r\nRésumé  OLD\r\nlast", "title\nRésumé NEW\nadded\nlast"].map(|s| Arc::new(s.to_owned()));
    let stop = AtomicBool::new(false);
    let compare = files::analyze(texts.clone(), &paths, &Filters { endings: true, spaces: true, words: true, ..Default::default() }, &stop).unwrap();
    let (a, b) = (&compare.ranges[0][0], &compare.ranges[0][1]);
    assert_eq!(&texts[0][a.clone()], "Résumé  OLD\r\n");
    assert_eq!(&texts[1][b.clone()], "Résumé NEW\nadded\n");
    let changed = compare.rows[1].cells[0].as_ref().unwrap();
    assert!(changed.marks.iter().any(|r| changed.text[r.clone()].contains("OLD")));
    let mut edit = Editing::default();
    edit.from_report(&compare);
    edit.change(0, a.clone(), &texts[1][b.clone()], super::editor::Change::CopyLeft).unwrap();
    assert_eq!(edit.draft.as_ref().unwrap().text[0].as_str(), "title\r\nRésumé NEW\nadded\nlast");
    assert!(edit.undo_to(0));
    assert!(!edit.dirty());
    assert_eq!(edit.draft.as_ref().unwrap().text[0], texts[0]);
    assert!(edit.undo_to(1));
    assert!(edit.dirty());
    let filtered = files::analyze(texts, &paths, &Filters { spaces: true, case: true, endings: true, pattern: "OLD|new".into(), ..Default::default() }, &stop).unwrap();
    assert_eq!(filtered.hunks, [2]);
    assert_eq!(filtered.unified, [(0, 0), (1, 0), (2, 1), (3, 0)]);
}

#[test]
fn automatic_merge_keeps_endings_and_requires_review_for_competing_edits() {
    use super::merge_text;
    let stop = AtomicBool::new(false);
    let base = "old\r\nsame\r\nend";
    let local = "local\r\nsame\r\nend";
    let incoming = "old\r\nsame\r\nnew end";
    assert_eq!(merge_text(base, local, incoming, &stop).unwrap().as_deref(), Some("local\r\nsame\r\nnew end"));
    assert_eq!(merge_text(base, local, local, &stop).unwrap().as_deref(), Some(local));
    assert_eq!(merge_text(base, local, "changed\r\nsame\r\nend", &stop).unwrap(), None);
    assert_eq!(merge_text("", "new", "other", &stop).unwrap(), None);
    for ending in ["\n", "\r\n"] {
        let base = format!("line{ending}");
        let extra = format!("{base}second{ending}");
        assert_eq!(merge_text(&base, "line", &extra, &stop).unwrap(), None);
        assert_eq!(merge_text(&base, &extra, "line", &stop).unwrap(), None);
        let changed = format!("changed{ending}");
        assert_eq!(merge_text(&base, &changed, &extra, &stop).unwrap(), Some(format!("{changed}second{ending}")));
    }
    assert!(merge_text(base, &"x".repeat(super::files::LINE_BYTES + 1), incoming, &stop).is_err());
    assert!(merge_text("", "", "", &AtomicBool::new(true)).is_err());
}

#[test]
fn independent_edits_merge_and_each_conflict_requires_a_choice_even_after_undo() {
    use super::{
        editor::{Draft, Editing},
        merge::{Choice, three_way},
    };
    use std::sync::Arc;
    let stop = AtomicBool::new(false);
    let base = "a\nb\nc\nd\ne\nf\ng\nh\n";
    let pair = ["top\nb\nfirst\nc\nd\nleft\nf\ng\nh\n", "a\nb\nother\nc\nd\nright\nf\ng\nbottom\n"].map(|s| Arc::new(s.to_owned()));
    let (text, merge) = three_way(base, pair.each_ref().map(|s| s.as_str()), &stop).unwrap();
    assert_eq!(merge.remaining(), 2);
    let mut editor = Editing::default();
    editor.install(Draft { text: [pair[0].clone(), pair[1].clone(), Arc::new(text)], merge: Some(Arc::new(merge)), modified: [false, false, true], ..Default::default() });
    assert!(!editor.draft.as_ref().unwrap().editable(2));
    editor.resolve(Choice::Both).unwrap();
    editor.resolve(Choice::Base).unwrap();
    let d = editor.draft.as_ref().unwrap();
    assert!(d.editable(2));
    assert_eq!(d.text[2].as_str(), "top\nb\nfirst\nother\nc\nd\ne\nf\ng\nbottom\n");
    assert!(editor.undo_to(1));
    assert!(!editor.draft.as_ref().unwrap().editable(2));
    editor.resolve(Choice::Right).unwrap();
    let recovered: Draft = serde_json::from_slice(&serde_json::to_vec(editor.draft.as_ref().unwrap()).unwrap()).unwrap();
    assert!(recovered.valid());
    assert!(recovered.text[2].contains("d\nright\nf"));

    let sides = ["title\r\neast", "title\r\nwest"];
    let (result, merge) = three_way("title\r\nold", sides, &stop).unwrap();
    editor.install(Draft { text: [Arc::new(sides[0].into()), Arc::new(sides[1].into()), Arc::new(result)], merge: Some(Arc::new(merge)), ..Default::default() });
    editor.resolve(Choice::Both).unwrap();
    assert_eq!(editor.draft.as_ref().unwrap().text[2].as_str(), "title\r\neast\r\nwest");
}

#[test]
fn unified_patches_round_trip_empty_files_crlf_and_missing_newlines() {
    use super::patch;
    let stop = AtomicBool::new(false);
    for (left, right) in [
        ("", "first\n"),
        ("all\n", ""),
        ("α\r\nx\r\nlast", "α\r\ny\r\nnew"),
        ("abc", "abc\n"),
        ("a\nb\nc\nd\ne\nf\ng\nh\ni\n", "X\nb\nc\nd\ne\nf\ng\nh\nY\n"),
        ("before\rold\rafter\r", "before\rnew\rafter\r"),
        ("\u{feff}A\rB\r\nlast", "\u{feff}A\rB\r\nrevised\r"),
    ] {
        let data = patch::export(left, right, std::path::Path::new("file"), &stop).unwrap();
        assert_eq!(patch::apply(left, &data, &stop).unwrap(), right);
    }
    let hostile = "--- ../../x\n+++ /x\n@@ -1 +1 @@\n-unrelated\n+changed\n";
    assert!(patch::apply("first\n", hostile, &stop).is_err());
}

#[test]
fn sync_rechecks_an_empty_source_folder_before_creating_anything() {
    use super::write::Plan;
    let (_dir, paths) = pair();
    for root in &paths {
        fs::create_dir(root).unwrap();
    }
    let empty = paths[0].join("empty");
    fs::create_dir(&empty).unwrap();
    fs::write(paths[0].join("readme"), "notes").unwrap();
    let Report::Folders(rows) = report(&paths) else { panic!() };
    let stop = AtomicBool::new(false);
    let plan = Plan::sync(paths.clone(), &rows, 0, &stop).unwrap();
    fs::remove_dir(&empty).unwrap();
    assert!(plan.commit(&stop, |_, _| {}).is_err());
    assert_eq!(fs::read_dir(&paths[1]).unwrap().count(), 0);
}

#[test]
fn a_replaced_source_folder_during_sync_keeps_the_previous_destination() {
    use super::write::Plan;
    let (dir, paths) = pair();
    for root in &paths {
        fs::create_dir(root).unwrap();
    }
    let from = paths[0].join("notes");
    let to = paths[1].join("notes");
    fs::write(&from, vec![b'x'; 192 << 10]).unwrap();
    fs::write(&to, "original").unwrap();
    let Report::Folders(rows) = report(&paths) else { panic!() };
    let stop = AtomicBool::new(false);
    let plan = Plan::sync(paths.clone(), &rows, 0, &stop).unwrap();
    let moved = dir.path().join("old-source");
    let result = plan.commit(&stop, |_, _| {
        if !moved.exists() {
            fs::rename(&paths[0], &moved).unwrap();
            fs::create_dir(&paths[0]).unwrap();
            fs::write(&from, "updated").unwrap();
        }
    });
    assert!(result.is_err());
    assert_eq!(fs::read_to_string(&to).unwrap(), "original");
    assert_eq!(fs::read_to_string(&from).unwrap(), "updated");
    assert_eq!(fs::metadata(moved.join("notes")).unwrap().len(), 192 << 10);
    assert_eq!(fs::read_dir(&paths[1]).unwrap().count(), 1);
}

#[test]
fn previewed_sync_excludes_files_checks_for_races_and_keeps_replaced_content() {
    use super::{files::Filters, write::Plan};
    let (_dir, paths) = pair();
    for root in &paths {
        fs::create_dir_all(root.join("target")).unwrap();
    }
    fs::create_dir(paths[0].join("nested")).unwrap();
    fs::write(paths[0].join("nested/keep.txt"), "nested").unwrap();
    fs::write(paths[0].join("target/skip.txt"), "generated").unwrap();
    fs::write(paths[0].join("ignore.png"), "auxiliary").unwrap();
    fs::write(paths[0].join("file.txt"), "new").unwrap();
    fs::write(paths[1].join("file.txt"), "old").unwrap();
    let stop = AtomicBool::new(false);
    let plan = || {
        let filters = Filters { include: "*.txt".into(), exclude: "target".into(), ..Default::default() };
        let Report::Folders(rows) = engine::run(Mode::Folders, &paths, &filters, None, &stop, |_, _| {}).unwrap() else { panic!() };
        Plan::sync(paths.clone(), &rows, 0, &stop).unwrap()
    };
    let stale = plan();
    assert_eq!(stale.ops.len(), 3);
    assert!(!paths[1].join("nested").exists());
    fs::write(paths[1].join("file.txt"), "another edit").unwrap();
    assert!(stale.commit(&stop, |_, _| {}).is_err());
    assert!(!paths[1].join("nested").exists());
    assert_eq!(fs::read_to_string(paths[1].join("file.txt")).unwrap(), "another edit");
    let ready = plan();
    assert!(ready.commit(&AtomicBool::new(true), |_, _| {}).is_err());
    let backup = ready.ops.iter().find_map(|o| o.backup.as_ref()).unwrap();
    assert_eq!(ready.commit(&stop, |_, _| {}).unwrap().count, 3);
    assert_eq!(fs::read_to_string(backup).unwrap(), "another edit");
    assert_eq!(fs::read_to_string(paths[1].join("file.txt")).unwrap(), "new");
    assert_eq!(fs::read_to_string(paths[1].join("nested/keep.txt")).unwrap(), "nested");
    assert!(!paths[1].join("target/skip.txt").exists());
    assert!(!paths[1].join("ignore.png").exists());
}

#[test]
fn reverse_sync_leaves_backups_in_place_and_copies_user_files_with_similar_names() {
    use super::write::Plan;
    let (_dir, paths) = pair();
    for root in &paths {
        fs::create_dir(root).unwrap();
    }
    fs::write(paths[0].join("notes"), "new").unwrap();
    fs::write(paths[1].join("notes"), "old").unwrap();
    let personal = ".compare-1782345000000000000-notes.bak";
    fs::write(paths[1].join(personal), "mine").unwrap();
    let stop = AtomicBool::new(false);
    let sync = |source| {
        let Report::Folders(rows) = report(&paths) else { panic!() };
        Plan::sync(paths.clone(), &rows, source, &stop).unwrap().commit(&stop, |_, _| {}).unwrap()
    };
    let backup = sync(0).backup.unwrap();
    let name = backup.file_name().unwrap();
    assert_eq!(sync(1).count, 1);
    assert_eq!(fs::read_to_string(paths[0].join(personal)).unwrap(), "mine");
    assert!(!paths[0].join(name).exists());
    assert_eq!(fs::read_to_string(&backup).unwrap(), "old");

    // Reusing the exact name for a new file must not suppress that file.
    fs::rename(&backup, paths[1].join("restored")).unwrap();
    fs::write(&backup, "new file").unwrap();
    assert_eq!(sync(1).count, 2);
    assert_eq!(fs::read_to_string(paths[0].join("restored")).unwrap(), "old");
    assert_eq!(fs::read_to_string(paths[0].join(name)).unwrap(), "new file");
}

#[test]
fn stopping_a_copy_after_renaming_the_destination_keeps_both_folders_intact() {
    use super::write::Plan;
    use std::sync::atomic::Ordering;
    let (dir, paths) = pair();
    for root in &paths {
        fs::create_dir(root).unwrap();
    }
    let from = paths[0].join("notes");
    let to = paths[1].join("notes");
    fs::write(&from, vec![b'x'; 192 << 10]).unwrap();
    fs::write(&to, "original").unwrap();
    let Report::Folders(rows) = report(&paths) else { panic!() };
    let stop = AtomicBool::new(false);
    let plan = Plan::sync(paths.clone(), &rows, 0, &stop).unwrap();
    let backup = plan.ops[0].backup.as_ref().unwrap();
    let moved = dir.path().join("moved");
    let result = plan.commit(&stop, |_, _| {
        fs::rename(&paths[1], &moved).unwrap();
        fs::create_dir(&paths[1]).unwrap();
        fs::write(backup, "unrelated").unwrap();
        stop.store(true, Ordering::Relaxed);
    });
    assert!(result.is_err());
    assert_eq!(fs::read_to_string(backup).unwrap(), "unrelated");
    assert_eq!(fs::read_to_string(moved.join("notes")).unwrap(), "original");
    assert_eq!(fs::read_dir(&moved).unwrap().count(), 1);
    assert_eq!(fs::metadata(from).unwrap().len(), 192 << 10);
    assert!(!to.exists());
}

#[test]
fn git_compares_local_commits_with_the_working_copy_without_checking_out_a_branch() {
    use super::{Workspace, git};
    use olo_kit::{View as _, WindowOptions, lint};
    use serde_json::json;
    let (root, paths) = pair();
    let repo = git2::Repository::init(root.path()).unwrap();
    let name = std::path::Path::new("left");
    let at = git2::Signature::now("Compare Tests", "test@localhost").unwrap();
    let commit = |body: &str, parents: &[&git2::Commit]| {
        let mut tree = repo.treebuilder(None).unwrap();
        tree.insert(name, repo.blob(body.as_bytes()).unwrap(), 0o100644).unwrap();
        let id = repo.commit(Some("HEAD"), &at, &at, "change", &repo.find_tree(tree.write().unwrap()).unwrap(), parents).unwrap();
        repo.find_commit(id).unwrap()
    };
    let first = commit("first\n", &[]);
    repo.branch("release", &first, false).unwrap();
    let last = commit("second\n", &[&first]);
    fs::write(&paths[0], "local\n").unwrap();
    let stop = AtomicBool::new(false);
    assert!(git::refs(&paths[0], &stop).unwrap().iter().any(|name| name == "release"));
    let inputs = [paths[0].clone(), paths[0].clone()];
    let d = git::compare(&inputs, ["release".into(), String::new()], &stop).unwrap();
    assert_eq!(d.text[0].as_str(), "first\n");
    assert_eq!(d.text[1].as_str(), "local\n");
    assert!(!d.editable(0) && d.editable(1));
    let d = git::compare(&inputs, ["HEAD~1".into(), last.id().to_string()], &stop).unwrap();
    assert_eq!(d.text[1].as_str(), "second\n");
    assert_eq!(git::base(&paths[0], &d.revisions, &stop).unwrap().as_str(), "first\n");

    // A working copy saved elsewhere still compares to the chosen
    // revision. Failure to reread it must not swap the edit permissions.
    let _lint = lint::Lint::new();
    let (_outside, other) = pair();
    fs::write(&other[1], "saved copy\n").unwrap();
    let state = json!({"format":1,"mode":"edit","compare":true,"paths":[paths[0],other[1]],"revisions":["release",""]});
    let window = olo_kit::open_window(WindowOptions::new("Compare", 720., 480.), Workspace::new);
    window.update(move |v, cx| v.restore(&state, cx));
    let check = |left: &str, right: &str, writable: [bool; 3]| {
        lint::until_drawn(&window, "a Git comparison", |v, _| v.progress.is_none());
        let pair = lint::drawn(&window, |cx| cx.update_main_view(|v: &mut Workspace, cx| [0, 1].map(|side| v.agent_document(&json!({"action":"inspect","side":side}), cx).unwrap())).unwrap());
        assert_eq!(pair[0]["mode"], "edit");
        assert_eq!(pair[0]["text"], left);
        assert_eq!(pair[1]["text"], right);
        assert_eq!(pair[0]["writable"], json!(writable));
        assert!(pair[0]["undo"].is_null() && pair[0]["redo"].is_null());
        let nodes = lint::nodes(&window);
        for (side, text) in [left, right].into_iter().enumerate() {
            let name = ["Left text", "Right text"][side];
            let input = nodes.iter().find(|n| n.role == "TextInput" && n.name.as_deref() == Some(name)).unwrap();
            assert_eq!(input.value.as_deref().unwrap_or("").trim_end(), text.trim_end());
            assert_eq!(input.enabled, writable[side]);
        }
    };
    check("first\n", "saved copy\n", [false, true, false]);
    window.update(|v, cx| {
        v.agent_document(&json!({"action":"edit","op":"replace","side":1,"start":0,"end":0,"text":"working "}), cx).unwrap();
        v.command("undo", cx);
    });
    lint::until_drawn(&window, "an undone working copy edit", |v, _| v.aligned() && v.editing.history.redo_name().is_some());
    window.update(|v, cx| {
        v.command("swap", cx);
    });
    check("saved copy\n", "first\n", [true, false, false]);
    repo.find_branch("release", git2::BranchType::Local).unwrap().delete().unwrap();
    window.update(|v, cx| {
        v.command("swap", cx);
    });
    check("saved copy\n", "first\n", [true, false, false]);
    window.close();
    assert_eq!(fs::read_to_string(&paths[0]).unwrap(), "local\n");
}

#[test]
fn recovery_detaches_destinations_and_agent_edits_can_be_undone_without_disk_writes() {
    use super::Workspace;
    use olo_kit::{WindowOptions, lint};
    use serde_json::json;
    let _lint = lint::Lint::new();
    let (_dir, paths) = pair();
    for file in &paths {
        fs::write(file, "original\n").unwrap();
    }
    let window = olo_kit::open_window(WindowOptions::new("Compare", 740., 480.), Workspace::new);
    let pair = paths.clone();
    window.update(move |v, cx| v.open_files(pair.into(), cx));
    lint::until_drawn(&window, "opened comparison", |v, cx| v.progress.is_none() && !v.session_blocked(cx));
    let saved = lint::drawn(&window, |cx| {
        cx.update_main_view(|v: &mut Workspace, cx| {
            let request = json!({"action":"edit","op":"replace","side":0,"start":0,"end":8,"text":"working"});
            assert_eq!(v.agent_document(&request, cx).unwrap()["text"], "working\n");
            assert!(v.agent_document(&json!({"action":"edit","op":"save","side":0}), cx).is_err());
            let saved = v.recovery(cx);
            assert!(v.session_blocked(cx));
            v.agent_document(&json!({"action":"edit","op":"undo"}), cx).unwrap();
            assert!(v.recovery_revision(cx).is_none());
            saved()
        })
        .unwrap()
    });
    window.update(move |v, cx| {
        assert!(v.recover(&saved, cx));
        assert!(v.document_paths().is_empty());
        assert!(v.session_blocked(cx));
        let read = v.agent_document(&json!({"action":"inspect","side":0}), cx).unwrap();
        assert_eq!(read["text"], "working\n");
    });
    window.close();
    assert_eq!(fs::read_to_string(&paths[0]).unwrap(), "original\n");
}

#[test]
fn a_failed_refresh_cannot_save_a_comparison_but_an_old_pair_can_be_reviewed_again() {
    use super::Workspace;
    use olo_kit::{View as _, WindowOptions, lint};
    let _lint = lint::Lint::new();
    let (dir, paths) = pair();
    for file in &paths {
        fs::write(file, "notes\n").unwrap();
    }
    let window = olo_kit::open_window(WindowOptions::new("Compare", 720., 480.), Workspace::new);
    let pair = paths.clone();
    window.update(move |v, cx| {
        v.command("automatic", cx);
        v.open_files(pair.into(), cx);
    });
    let save_enabled = || {
        lint::until_drawn(&window, "a completed comparison or error", |v, _| v.progress.is_none());
        lint::drawn(&window, |cx| cx.update_main_view(|v: &mut Workspace, cx| v.menus(cx).iter().any(|m| m.find_action("session-save").is_some_and(|a| a.enabled))).unwrap())
    };
    assert!(save_enabled());
    let moved = dir.path().join("moved");
    fs::rename(&paths[0], &moved).unwrap();
    window.update(|v, cx| {
        v.command("refresh", cx);
    });
    assert!(!save_enabled());
    let failed = lint::drawn(&window, |cx| {
        cx.update_main_view(|v: &mut Workspace, cx| {
            assert!(!v.command("session-save", cx));
            v.session_data()
        })
        .unwrap()
    });
    window.close();

    // Older versions let the user save the pair even in this state.
    assert_eq!(failed["compare"], false);
    let saved = dir.path().join("old.olocompare");
    fs::write(&saved, serde_json::to_vec_pretty(&failed).unwrap()).unwrap();
    fs::rename(moved, &paths[0]).unwrap();
    let next = olo_kit::open_window(WindowOptions::new("Compare", 720., 480.), Workspace::new);
    next.update(move |v, cx| v.open_files(vec![saved], cx));
    lint::until_drawn(&next, "the input review", |v, _| v.progress.is_none());
    let reviewing = lint::drawn(&next, |cx| cx.update_main_view(|v: &mut Workspace, _| v.confirming && v.document_paths().is_empty()).unwrap());
    next.close();
    assert!(reviewing, "opening old comparison references must ask before reading either input");
}

fn shows_redo_warning(window: &olo_kit::WindowHandle<super::Workspace>) -> bool {
    let hint = olo_kit::tr!("The files changed on disk. Use Redo, then Save As before Compare Again.");
    olo_kit::lint::nodes(window).iter().any(|node| node.role == "Label" && node.name.as_deref() == Some(hint))
}

#[test]
fn restoring_a_comparison_reports_external_changes_and_preserves_edits_and_redo() {
    use super::Workspace;
    use olo_kit::{View as _, WindowOptions, lint};
    use serde_json::json;
    let _lint = lint::Lint::new();
    let (_dir, paths) = pair();
    for path in &paths {
        fs::write(path, "before\n").unwrap();
    }
    let open = || olo_kit::open_window(WindowOptions::new("Compare", 720., 480.), Workspace::new);
    let window = open();
    let pair = paths.clone();
    window.update(move |v, cx| v.open_files(pair.into(), cx));
    lint::until_drawn(&window, "the original comparison", |v, _| v.aligned());
    let states = lint::drawn(&window, |cx| {
        cx.update_main_view(|v: &mut Workspace, cx| {
            v.command("edit", cx);
            v.agent_document(&json!({"action":"edit","op":"replace","side":0,"start":0,"end":6,"text":"draft"}), cx).unwrap();
            let draft = v.snapshot(cx);
            v.command("undo", cx);
            [draft, v.snapshot(cx)]
        })
        .unwrap()
    });
    window.close();
    fs::write(&paths[0], "edited during reload\n").unwrap();
    for (i, state) in states.into_iter().enumerate() {
        let next = open();
        next.update(move |v, cx| v.restore(&state, cx));
        lint::until_drawn(&next, "the restored comparison", |v, _| v.aligned() && v.watcher.is_some());
        if i == 0 {
            // Undo after learning about the disk change. Wait for the
            // automatic refresh decision before trying Redo.
            next.update(|v, cx| {
                v.command("undo", cx);
            });
            lint::until_drawn(&next, "the refresh decision after Undo", |v, _| !v.refresh_pending && v.aligned());
        }
        assert!(shows_redo_warning(&next));
        lint::drawn(&next, |cx| {
            cx.update_main_view(|v: &mut Workspace, cx| {
                assert!(v.stale && v.notice.is_some(), "the stale text must be identified before editing resumes");
                let inspect = json!({"action":"inspect","side":0});
                assert_eq!(v.agent_document(&inspect, cx).unwrap()["text"], "before\n");
                v.command("redo", cx);
                assert!(v.session_blocked(cx));
                assert_eq!(v.agent_document(&inspect, cx).unwrap()["text"], "draft\n");
            })
            .unwrap();
        });
        next.update(|v, cx| {
            v.command("undo", cx);
            v.command("refresh", cx);
        });
        lint::until_drawn(&next, "an explicit refresh from disk", |v, _| v.aligned());
        lint::drawn(&next, |cx| {
            cx.update_main_view(|v: &mut Workspace, cx| {
                assert_eq!(v.agent_document(&json!({"action":"inspect","side":0}), cx).unwrap()["text"], "edited during reload\n");
                assert!(!v.session_blocked(cx));
            })
            .unwrap();
        });
        next.close();
    }
    assert_eq!(fs::read_to_string(&paths[0]).unwrap(), "edited during reload\n");
}

#[test]
fn a_restored_merge_warns_when_only_the_common_ancestor_changed() {
    use super::Workspace;
    use olo_kit::{WindowOptions, lint};
    let _lint = lint::Lint::new();
    let (dir, paths) = pair();
    let base = dir.path().join("base");
    fs::write(&base, "price=10\n").unwrap();
    fs::write(&paths[0], "price=11\n").unwrap();
    fs::write(&paths[1], "price=10\n").unwrap();
    let open = || olo_kit::open_window(WindowOptions::new("Compare", 740., 480.), Workspace::new);
    let window = open();
    let inputs = vec![paths[0].clone(), paths[1].clone(), base.clone()];
    window.update(move |v, cx| v.open_files(inputs, cx));
    lint::until_drawn(&window, "the original merge", |v, _| v.editing.merging());
    let saved = lint::drawn(&window, |cx| cx.update_main_view(|v: &mut Workspace, cx| v.snapshot(cx)).unwrap());
    window.close();
    let restore = |state: serde_json::Value, changed: bool| {
        let next = open();
        next.update(move |v, cx| v.restore(&state, cx));
        lint::until_drawn(&next, "the restored merge and input check", |v, _| v.aligned() && (v.watcher.is_some() || v.stale));
        lint::drawn(&next, move |cx| {
            cx.update_main_view(move |v: &mut Workspace, cx| {
                assert_eq!(v.stale, changed);
                assert_eq!(v.notice.is_some(), changed);
                assert!(v.session_blocked(cx));
                assert_eq!(v.editing.draft.as_ref().unwrap().text[2].as_str(), "price=11\n");
            })
            .unwrap()
        });
        next.close();
    };
    let mut old = saved.clone();
    old["editing"].as_object_mut().unwrap().remove("ancestor_version");
    restore(old.clone(), false);
    // A fresh merge would now choose the other price. Keep the user's
    // result and warn about the changed input instead of recomputing it.
    let replacement = dir.path().join("new-base");
    fs::write(&replacement, "price=11\n").unwrap();
    fs::rename(replacement, &base).unwrap();
    restore(saved.clone(), true);
    fs::remove_file(base).unwrap();
    restore(saved, true);
    restore(old, true);
}

#[test]
fn private_upgrade_retains_both_directions_of_a_partly_resolved_merge() {
    use super::Workspace;
    use olo_kit::{View as _, WindowOptions, lint};
    let _lint = lint::Lint::new();
    let (dir, paths) = pair();
    let base = dir.path().join("base");
    fs::write(&base, "start\none\ntwo\nend\n").unwrap();
    fs::write(&paths[0], "north\none\ntwo\nwest\n").unwrap();
    fs::write(&paths[1], "south\none\ntwo\neast\n").unwrap();
    let open = || olo_kit::open_window(WindowOptions::new("Compare", 740., 480.), Workspace::new);
    let window = open();
    window.update(move |v, cx| v.open_files(vec![paths[0].clone(), paths[1].clone(), base], cx));
    lint::until_drawn(&window, "a merge preview", |v, _| v.editing.merging() || v.problem.is_some());
    let saved = lint::drawn(&window, |cx| {
        cx.update_main_view(|v: &mut Workspace, cx| {
            assert!(v.editing.merging());
            v.command("resolve-right", cx);
            v.command("resolve-both", cx);
            v.command("undo", cx);
            v.editing.select(2, 2..4);
            let state = v.snapshot(cx);
            assert!(v.session_data().get("editing").is_none());
            assert!(v.recovery(cx)().get("editing").is_none());
            state
        })
        .unwrap()
    });
    window.close();
    let next = open();
    lint::drawn(&next, move |cx| {
        cx.update_main_view(move |v: &mut Workspace, cx| {
            v.restore(&saved, cx);
            assert_eq!(v.editing.editors[2].selection(), 2..4);
            assert_eq!(v.editing.history.undo_name(), Some("Resolve Conflict"));
            v.command("redo", cx);
            assert_eq!(v.editing.draft.as_ref().unwrap().text[2].as_str(), "south\none\ntwo\nwest\neast\n");
            v.command("undo", cx);
            v.command("undo", cx);
            assert_eq!(v.editing.draft.as_ref().unwrap().merge.as_ref().unwrap().remaining(), 2);
            v.command("resolve-left", cx);
            v.command("resolve-right", cx);
            assert_eq!(v.editing.draft.as_ref().unwrap().text[2].as_str(), "north\none\ntwo\neast\n");
        })
        .unwrap()
    });
    next.close();
}

#[test]
fn enter_follows_the_current_line_in_a_mixed_file_and_paste_follows_the_first() {
    use super::Workspace;
    use olo_kit::{ClipboardItem, View as _, WindowOptions, editor, lint};
    const BEFORE: &str = "oak\r\ngrove\n";
    const AT: usize = "oak\r\ngr".len();
    let _lint = lint::Lint::new();
    let (_dir, paths) = pair();
    for p in &paths {
        fs::write(p, BEFORE).unwrap();
    }
    let window = olo_kit::open_window(WindowOptions::new("Compare", 740., 480.), Workspace::new);
    window.update(move |v, cx| v.open_files(paths.into(), cx));
    lint::until_drawn(&window, "opened comparison", |v, _| v.aligned());
    window.update(|v, cx| {
        v.command("edit", cx);
        v.editing.select(1, AT..AT);
    });
    lint::drawn(&window, |cx| cx.headless_key("enter")).recv_timeout(lint::DRAWN_GUARD).unwrap();
    lint::drawn(&window, |cx| {
        cx.update_main_view(|v: &mut Workspace, cx| {
            assert_eq!(v.editing.draft.as_ref().unwrap().text[1].as_str(), "oak\r\ngr\nove\n");
            assert_eq!(v.editing.editors[1].caret(), AT + 1);
            v.command("undo", cx);
            assert_eq!(v.editing.draft.as_ref().unwrap().text[1].as_str(), BEFORE);
            editor::paste_read(v, 1, ClipboardItem::new_string("\n".into()), cx);
            assert_eq!(v.editing.draft.as_ref().unwrap().text[1].as_str(), "oak\r\ngr\r\nove\n");
            assert_eq!(v.editing.editors[1].caret(), AT + 2);
        })
        .unwrap();
    });
    window.close();
}

#[test]
fn crlf_insertions_check_the_final_bytes_before_replacing_a_selection_or_recording_undo() {
    use super::{
        Workspace,
        files::{LINE_BYTES, TEXT_LINES},
    };
    use olo_kit::{ClipboardItem, TextInputEvent, View as _, WindowOptions, editor, lint};
    const BEFORE: &str = "oak\r\ngrove\r\n";
    let _lint = lint::Lint::new();
    let (_dir, paths) = pair();
    for p in &paths {
        fs::write(p, BEFORE).unwrap();
    }
    let window = olo_kit::open_window(WindowOptions::new("Compare", 740., 480.), Workspace::new);
    window.update(move |v, cx| v.open_files(paths.into(), cx));
    lint::until_drawn(&window, "opened comparison", |v, _| v.aligned());
    window.update(|v, cx| {
        v.command("edit", cx);
        v.editing.select(1, 0..3);
    });
    lint::drawn(&window, |cx| {
        // Replacing a selection starts one word. Typing after Redo
        // starts a new edit even at the end of that same word.
        for letter in ["e", "l", "m"] {
            cx.headless_text_input(TextInputEvent::Insert(letter.into()));
        }
        cx.update_main_view(|v: &mut Workspace, cx| {
            assert_eq!(v.editing.draft.as_ref().unwrap().text[1].as_str(), "elm\r\ngrove\r\n");
            v.command("undo", cx);
            assert_eq!(v.editing.draft.as_ref().unwrap().text[1].as_str(), BEFORE);
            assert_eq!(v.editing.editors[1].selection(), 0..3);
            v.command("redo", cx);
            v.editing.select(1, 3..3);
        })
        .unwrap();
        cx.headless_text_input(TextInputEvent::Insert("s".into()));
        cx.update_main_view(|v: &mut Workspace, cx| {
            assert_eq!(v.editing.draft.as_ref().unwrap().text[1].as_str(), "elms\r\ngrove\r\n");
            v.command("undo", cx);
            assert_eq!(v.editing.draft.as_ref().unwrap().text[1].as_str(), "elm\r\ngrove\r\n");
            v.command("undo", cx);
            v.editing.select(1, 0..5);
        })
        .unwrap();
        cx.headless_text_input(TextInputEvent::Mark("\n".repeat(TEXT_LINES + 1).into()));
        cx.headless_text_input(TextInputEvent::Insert("elm\n".into()));
        cx.update_main_view(|v: &mut Workspace, cx| {
            assert_eq!(v.editing.draft.as_ref().unwrap().text[1].as_str(), "elm\r\ngrove\r\n");
            assert_eq!(v.editing.editors[1].caret(), 5);
            v.command("undo", cx);
            assert_eq!(v.editing.draft.as_ref().unwrap().text[1].as_str(), BEFORE);
            assert_eq!(v.editing.editors[1].selection(), 0..5);
            assert!(v.recovery_revision(cx).is_none());
            let before = v.agent_revision(cx);
            let line = |n| ClipboardItem::new_string("x".repeat(n) + "\n");
            editor::paste_read(v, 1, line(LINE_BYTES - 1), cx);
            assert_eq!(v.agent_revision(cx), before);
            assert_eq!(v.editing.editors[1].selection(), 0..5);
            editor::paste_read(v, 1, line(LINE_BYTES - 2), cx);
            let expected = "x".repeat(LINE_BYTES - 2) + "\r\ngrove\r\n";
            assert_eq!(v.editing.draft.as_ref().unwrap().text[1].as_str(), expected);
            assert_eq!(v.editing.editors[1].caret(), LINE_BYTES);
            let saved = v.recovery(cx)();
            v.command("undo", cx);
            assert_eq!(v.editing.draft.as_ref().unwrap().text[1].as_str(), BEFORE);
            assert!(!v.session_blocked(cx));
            assert!(v.recover(&saved, cx));
            assert_eq!(v.editing.draft.as_ref().unwrap().text[1].as_str(), expected);
        })
        .unwrap();
    });
    window.close();
}

#[test]
fn linked_editors_realign_after_an_edit_reveals_a_distant_caret() {
    use olo_kit::{View as _, WindowOptions, lint};
    use serde_json::json;
    let _lint = lint::Lint::new();
    let (_dir, paths) = pair();
    for (i, path) in paths.iter().enumerate() {
        let middle = (0..160).map(|line| format!("Observation {line}\n")).collect::<String>();
        fs::write(path, format!("Header {i}\n{middle}Footer {i}\n")).unwrap();
    }
    let window = olo_kit::open_window(WindowOptions::new("Compare", 810., 510.), super::Workspace::new);
    window.update(move |v, cx| v.open_files(paths.into(), cx));
    lint::until_drawn(&window, "the two changes", |v, _| v.aligned());
    window.update(|v, cx| {
        v.command("edit", cx);
        let first = v.agent_document(&json!({"action":"inspect"}), cx).unwrap();
        v.command("next", cx);
        let stale = json!({"action":"edit","revision":first["revision"],"op":"replace","side":1,"start":0,"end":6,"text":"stale"});
        assert!(v.agent_document(&stale, cx).is_err());
        assert!(!v.session_blocked(cx));
        assert_ne!(first["revision"], v.agent_revision(cx));
    });
    let scrolls = || lint::nodes(&window).into_iter().filter(|n| n.role == "ScrollBar" && n.height > n.width).map(|n| n.value.unwrap().parse::<f32>().unwrap()).collect::<Vec<_>>();
    lint::drawn(&window, |_| ());
    let positions = scrolls();
    assert_eq!(positions.len(), 2);
    assert!(positions.iter().all(|&v| v > 0.5), "{positions:?}");
    window.update(|v, cx| {
        v.agent_document(&json!({"action":"edit","op":"replace","side":1,"start":0,"end":6,"text":"Title"}), cx).unwrap();
    });
    lint::until_drawn(&window, "the updated file comparison", |v, _| v.aligned() && v.editing.dirty());
    lint::drawn(&window, |_| ());
    assert_eq!(scrolls(), [0., 0.]);
    window.close();
}

#[test]
fn clean_inputs_refresh_but_disk_edits_never_replace_a_draft_or_get_silently_overwritten() {
    use olo_kit::{View as _, WindowOptions, lint};
    use serde_json::json;
    let _lint = lint::Lint::new();
    let (_dir, paths) = pair();
    for path in &paths {
        fs::write(path, "old\n").unwrap();
    }
    let window = olo_kit::open_window(WindowOptions::new("Compare", 810., 510.), super::Workspace::new);
    let pair = paths.clone();
    window.update(move |v, cx| v.open_files(pair.into(), cx));
    lint::until_drawn(&window, "file monitoring", |v, _| v.watcher.is_some());
    fs::write(&paths[0], "new\n").unwrap();
    lint::until_drawn(&window, "an external edit", |v, _| v.watcher.is_some() && v.editing.draft.as_ref().is_some_and(|d| d.text[0].as_str() == "new\n"));
    window.update(|v, cx| {
        v.command("edit", cx);
        v.agent_document(&json!({"action":"edit","op":"replace","side":0,"start":0,"end":3,"text":"draft"}), cx).unwrap();
    });
    lint::until_drawn(&window, "the draft's comparison", |v, _| v.aligned() && v.editing.dirty());
    fs::write(&paths[0], "edited elsewhere\n").unwrap();
    lint::until_drawn(&window, "the external change warning", |v, _| v.stale && v.notice.is_some());
    window.update(|v, cx| {
        assert!(v.command("save-left", cx));
        assert!(v.progress.is_some());
    });
    lint::until_drawn(&window, "the destination check", |v, _| v.progress.is_none());
    lint::drawn(&window, |cx| {
        cx.update_main_view(|v: &mut super::Workspace, _| {
            assert!(v.review.is_none() && v.notice.is_some());
            assert_eq!(v.editing.draft.as_ref().unwrap().text[0].as_str(), "draft\n");
        })
        .unwrap()
    });
    assert_eq!(fs::read_to_string(&paths[0]).unwrap(), "edited elsewhere\n");
    let undo = || {
        window.update(|v, cx| {
            assert!(v.command("undo", cx));
        });
        lint::until_drawn(&window, "the comparison after Undo", |v, _| !v.refresh_pending && v.aligned());
        assert!(shows_redo_warning(&window));
    };

    // The left file changed. Only Redo still holds the left draft.
    undo();
    window.update(|v, cx| {
        assert!(v.stale && !v.session_blocked(cx));
        assert_eq!(v.editing.draft.as_ref().unwrap().text[0].as_str(), "new\n");
        assert!(v.command("redo", cx));
        assert!(v.session_blocked(cx));
        assert_eq!(v.editing.draft.as_ref().unwrap().text[0].as_str(), "draft\n");
    });
    lint::until_drawn(&window, "the restored draft", |v, _| v.aligned());
    assert!(!shows_redo_warning(&window));
    undo();
    window.update(|v, cx| {
        assert!(v.command("refresh", cx));
    });
    lint::until_drawn(&window, "an explicit refresh of the edited side", |v, _| v.watcher.is_some() && !v.stale && v.aligned());
    window.update(|v, cx| {
        assert_eq!(v.editing.draft.as_ref().unwrap().text[0].as_str(), "edited elsewhere\n");
        assert!(v.editing.history.redo_name().is_none());
        v.agent_document(&json!({"action":"edit","op":"replace","side":1,"start":0,"end":3,"text":"other draft"}), cx).unwrap();
    });
    // Only the left file changes again. The right draft can still
    // be redone after an explicit refresh of this pair.
    lint::until_drawn(&window, "the right draft", |v, _| v.aligned() && v.editing.dirty());
    fs::write(&paths[0], "another edit\n").unwrap();
    lint::until_drawn(&window, "a second external change", |v, _| v.stale && v.notice.is_some());
    undo();
    window.update(|v, cx| {
        assert!(v.stale && !v.session_blocked(cx));
        assert!(v.command("refresh", cx));
    });
    lint::until_drawn(&window, "an explicit refresh of the other side", |v, _| v.watcher.is_some() && !v.stale && v.aligned());
    lint::drawn(&window, |cx| {
        cx.update_main_view(|v: &mut super::Workspace, cx| {
            v.command("redo", cx);
            let draft = v.editing.draft.as_ref().unwrap();
            assert_eq!(draft.text[0].as_str(), "another edit\n");
            assert_eq!(draft.text[1].as_str(), "other draft\n");
        })
        .unwrap()
    });
    window.close();
}

#[test]
fn invalid_patterns_leave_the_prior_comparison_usable_until_correction() {
    use super::Workspace;
    use olo_kit::{View as _, WindowOptions, lint};
    use serde_json::json;
    let _lint = lint::Lint::new();
    let (_dir, mut paths) = pair();
    paths[0].set_file_name("log\nleft");
    fs::write(&paths[0], "Notes 0\n").unwrap();
    fs::write(&paths[1], "Notes 1\n").unwrap();
    let window = olo_kit::open_window(WindowOptions::new("Compare", 850., 510.), Workspace::new);
    window.update(move |v, cx| v.open_files(paths.into(), cx));
    lint::until_drawn(&window, "the file pair", |v, _| v.aligned());
    assert!(lint::nodes(&window).iter().any(|n| n.name.as_deref() == Some("log%0Aleft")));
    let apply = |pattern: &'static str| {
        window.update(move |v, cx| {
            v.command("options", cx);
            let mut draft = v.filters.clone();
            draft.pattern = pattern.to_owned();
            v.inspector.set_filters(&draft, cx);
            v.command("apply-options", cx);
        });
        lint::until_drawn(&window, "pattern review", |v, _| v.progress.is_none());
        lint::drawn(&window, |cx| {
            cx.update_main_view(|v: &mut Workspace, cx| {
                let state = v.agent_document(&json!({"action":"inspect"}), cx).unwrap();
                (state["totalChanges"].as_u64(), v.notice.is_some(), v.session_data()["filters"]["pattern"].clone())
            })
            .unwrap()
        })
    };
    assert_eq!(apply("["), (Some(1), true, json!("")));
    assert_eq!(apply("[01]"), (Some(0), false, json!("[01]")));
    window.close();
}

#[test]
fn threshold_preserves_original_alpha_and_navigates_separate_image_changes() {
    use olo_kit::{View as _, WindowOptions, lint};
    use serde_json::json;
    let _lint = lint::Lint::new();
    let (_dir, paths) = pair();
    let paths = paths.map(|p| p.with_extension("png"));
    let mut image = image::RgbaImage::from_pixel(80, 80, image::Rgba([75, 118, 185, 150]));
    image.save(&paths[0]).unwrap();
    image.get_pixel_mut(1, 1)[3] = 170;
    image.get_pixel_mut(76, 76)[1] = 125;
    image.save(&paths[1]).unwrap();
    let window = olo_kit::open_window(WindowOptions::new("Compare", 812., 518.), super::Workspace::new);
    window.update(move |v, cx| v.open_files(paths.into(), cx));
    lint::until_drawn(&window, "two separate regions", |v, _| matches!(&v.report,Some(Report::Images(i)) if i.regions.len()==2));
    lint::until_drawn(&window, "both images", |_, cx| olo_kit::agent::tree(cx).nodes.iter().filter(|n| n.role == "Image" && !n.busy).count() == 2);
    let right = lint::nodes(&window).into_iter().filter(|n| n.role == "Image").max_by(|a, b| a.x.total_cmp(&b.x)).unwrap();
    let pixel = olo_kit::point(olo_kit::px(right.x + right.width * 1.5 / 80.), olo_kit::px(right.y + right.height * 1.5 / 80.));
    lint::drawn(&window, move |cx| cx.headless_move(pixel, None, Default::default())).recv_timeout(lint::DRAWN_GUARD).unwrap();
    lint::drawn(&window, |_| ());
    let labels = lint::nodes(&window).into_iter().filter_map(|n| n.name).collect::<Vec<_>>();
    assert!(labels.iter().any(|s| s.contains("#4B76B9AA")) && labels.iter().any(|s| s.contains("#4B76B996")), "{labels:?}");
    window.update(|v, cx| {
        v.command("reveal", cx);
        v.command("next", cx);
        assert_eq!(v.image.center, Some((1, 1)));
        v.command("next", cx);
        assert_eq!(v.image.center, Some((76, 76)));
        v.command("zoom-fit", cx);
        v.command("overlay", cx);
        v.command("difference", cx);
        v.threshold(7, cx);
    });
    lint::until_drawn(&window, "redrawing with the new threshold", |v, _| v.preview.as_ref().is_some_and(|p| p.request.difference && p.request.threshold == 7));
    let info = lint::drawn(&window, |cx| cx.update_main_view(|v: &mut super::Workspace, cx| v.agent_document(&json!({"action":"inspect","x":1,"y":1}), cx).unwrap()).unwrap());
    assert_eq!(info["changed"], 1);
    assert_eq!(info["rgba"], json!([[75, 118, 185, 150], [75, 118, 185, 170]]));
    assert_eq!(info["regions"], json!([[1, 1, 1, 1]]));
    window.close();
}

#[test]
fn changing_the_document_layout_keeps_the_draft_and_only_renders_selected_parts() {
    use olo_kit::{View as _, WindowOptions, lint, parts::Part};
    use serde_json::json;
    use std::sync::Arc;
    let _lint = lint::Lint::new();
    let (_dir, paths) = pair();
    for p in &paths {
        fs::write(p, "coast\n").unwrap();
    }
    let layout = |arrangement: &str, show_sources: bool| {
        let part = |kind: &str| Part { kind: kind.into(), ..Default::default() };
        let side = |kind: &str, name: &str| Part { props: [("side".into(), json!(name)), ("grow".into(), json!(1))].into(), ..part(kind) };
        let editors = Part { children: vec![side("DiffEditor", "left"), side("DiffEditor", "right")], props: [("grow".into(), json!(1))].into(), ..part(arrangement) };
        let mut children = vec![Part { children: vec![editors], props: [("grow".into(), json!(1))].into(), ..part("ComparisonArea") }];
        if show_sources {
            children.push(Part { children: vec![side("ComparisonSource", "left"), side("ComparisonSource", "right")], ..part("Row") });
        }
        Arc::new(Part { children, ..part("DocumentModel") })
    };
    let window = olo_kit::open_window(WindowOptions::new("Compare", 812., 518.), super::Workspace::new);
    let stacked = layout("Column", false);
    window.update(move |v, cx| {
        v.set_composition(Some(stacked), cx);
        v.open_files(paths.into(), cx);
    });
    lint::until_drawn(&window, "the two files", |v, _| v.aligned());
    window.update(|v, cx| {
        v.command("edit", cx);
        v.agent_document(&json!({"action":"edit","op":"replace","side":1,"start":0,"end":5,"text":"harbor"}), cx).unwrap();
    });
    lint::until_drawn(&window, "the edited pair", |v, _| v.aligned() && v.editing.dirty());
    let check = |stacked: bool| {
        let nodes = lint::nodes(&window);
        let find = |name: &str| nodes.iter().find(|n| n.name.as_deref() == Some(name));
        let (left, right) = (find("Left text").unwrap(), find("Right text").unwrap());
        assert_eq!(find("Left…").is_some(), !stacked);
        assert!(right.value.as_deref().unwrap().contains("harbor"));
        if stacked {
            assert!(right.y >= left.y + left.height);
        } else {
            assert!(right.x >= left.x + left.width);
        }
    };
    check(true);
    let paired = layout("Row", true);
    window.update(move |v, cx| v.set_composition(Some(paired), cx));
    lint::drawn(&window, |_| ());
    check(false);
    window.update(|v, cx| {
        v.command("undo", cx);
    });
    lint::until_drawn(&window, "undo in the new layout", |v, _| v.aligned() && !v.editing.dirty());
    assert!(lint::nodes(&window).iter().any(|n| n.name.as_deref() == Some("Right text") && n.value.as_deref().is_some_and(|s| s.contains("coast"))));
    window.close();
}
