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
fn refreshing_the_catalog_drops_missing_files_and_rereads_replacements() {
    let dir = scratch();
    let path = dir.path().join("Regular.ttf");
    let scan = |previous| {
        let mut fonts = Vec::new();
        library::scan(vec![(dir.path().to_owned(), Source::Personal)], previous, &AtomicBool::new(false), |batch| fonts.extend(batch.entries));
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
    let mut request = Request { font, mode: Mode::Specimen, sample: "A".into(), size: 36, weight: 200, scale: 1.5, page: 0, ink: [0, 0, 0, 255] };
    let light = request.render(None, &running).unwrap();
    let ink = |sheet: &Sheet| sheet.lines[0].items[0].image.as_ref().unwrap().image.as_bytes(0).unwrap().chunks_exact(4).map(|pixel| u64::from(pixel[3])).sum::<u64>();
    request.weight = 800;
    let bold = request.render(Some(light.data.clone()), &running).unwrap();
    assert!(ink(&bold) > ink(&light));
    request.mode = Mode::Glyphs;
    let grid = request.render(Some(bold.data), &running).unwrap();
    assert!(grid.glyphs.iter().any(|(ch, image)| *ch == 'A' && image.is_some()));
    assert!(grid.data.chars.iter().any(|(ch, _)| *ch == 'ß'));
    assert!(!grid.data.chars.iter().any(|(ch, _)| *ch == '\u{10FFFF}'));
}
