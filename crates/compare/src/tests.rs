use std::{
    fs,
    os::unix::fs::{FileExt as _, symlink},
    path::PathBuf,
    sync::atomic::AtomicBool,
};

use super::{Mode, Report, Request, Status, engine};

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
    let tiny = images.preview(Request { room: (1, 1), difference: true }, &AtomicBool::new(false)).unwrap();
    assert_eq!(tiny.frames[0].as_bytes(0).unwrap(), &[255; 4]);

    image::RgbaImage::new(3, 1).save(&paths[0]).unwrap();
    image::RgbaImage::new(1, 3).save(&paths[1]).unwrap();
    let Report::Images(images) = report(&paths) else { panic!("Expected image inspection") };
    assert_eq!(images.changed, 4);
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
    window.close();
}
