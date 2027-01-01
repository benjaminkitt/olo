//! Round trips through every format written, the formats only read
//! (cpio, ISO 9660, a single compressed file), passwords, and archives
//! made to write outside where they're extracted.

use std::{
    fs,
    io::Write,
    os::unix::fs::{MetadataExt, PermissionsExt},
    path::{Path, PathBuf},
    sync::atomic::AtomicBool,
};

use super::*;

thread_local! {
    pub(super) static NO_HARD_LINKS: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    static CAPACITY: std::cell::Cell<Option<u64>> = const { std::cell::Cell::new(None) };
    static REPLACEMENT: std::cell::RefCell<Option<PathBuf>> = const { std::cell::RefCell::new(None) };
    static UNREADABLE_ENTRIES: std::cell::RefCell<Option<PathBuf>> = const { std::cell::RefCell::new(None) };
    static REDIRECT_WALK: std::cell::RefCell<Option<PathBuf>> = const { std::cell::RefCell::new(None) };
    /// A folder to move away, where to, and how many things have been placed.
    static SWAPPED_WHILE_PLACING: std::cell::RefCell<Option<(PathBuf, PathBuf, usize)>> = const { std::cell::RefCell::new(None) };
}

/// The tiny test volume holds the regular files directly in the output
/// folder and any RAR sources kept beside them for Extract Selected.
pub(super) fn space_left(root: &Path) -> Option<u64> {
    let mut room = CAPACITY.get()?;
    for dir in [root.to_owned(), root.with_file_name("aside")] {
        let Ok(entries) = fs::read_dir(dir) else { continue };
        for entry in entries.flatten() {
            let meta = entry.metadata().ok()?;
            if meta.is_file() {
                room = room.saturating_sub(meta.len());
            }
        }
    }
    Some(room)
}

/// Before the check that comes before each thing an extraction puts in
/// place: after the first, `a`, another program saves a file in it,
/// and the folder is moved away and another made in its name.
pub(super) fn before_placing() {
    SWAPPED_WHILE_PLACING.with_borrow_mut(|swap| {
        if let Some((into, moved, placed)) = swap {
            if *placed == 1 {
                fs::write(into.join("a/saved.txt"), "saved").unwrap();
                fs::rename(&*into, &*moved).unwrap();
                fs::create_dir(&*into).unwrap();
            }
            *placed += 1;
        }
    });
}

pub(super) fn walk_entries(path: &Path, entries: fs::ReadDir) -> impl Iterator<Item = io::Result<fs::DirEntry>> {
    if let Some(other) = REDIRECT_WALK.take() {
        fs::rename(path, path.with_file_name("moved")).unwrap();
        std::os::unix::fs::symlink(other, path).unwrap();
    }
    let fails = UNREADABLE_ENTRIES.with_borrow(|dir| dir.as_deref() == Some(path));
    entries.enumerate().map(move |(i, entry)| if fails && i == 1 { Err(io::Error::from_raw_os_error(libc::EIO)) } else { entry })
}

pub(super) fn after_probe(path: &Path) {
    if let Some(replacement) = REPLACEMENT.take() {
        fs::rename(replacement, path).unwrap();
    }
}

fn fifo(path: &Path) {
    let name = std::ffi::CString::new(path.as_os_str().as_encoded_bytes()).unwrap();
    // SAFETY: The name is NUL-terminated and belongs to the fixture.
    assert_eq!(unsafe { libc::mkfifo(name.as_ptr(), 0o600) }, 0);
}

#[test]
fn pathname_archive_operations_return_without_a_fifo_peer() {
    use std::{
        process::Command,
        time::{Duration, Instant},
    };

    const CASE: &str = "OLO_ARCHIVE_FIFO_CASE";
    if let Ok(case) = std::env::var(CASE) {
        let dir = crate::test_dir::new("archive-fifo-");
        let root = dir.path();
        let path = root.join("input.zip");
        let into = root.join("output");
        fs::create_dir(&into).unwrap();
        let (stop, mut progress) = quiet();
        let ctl = Control::new(&stop, &mut progress);
        if case == "partial" {
            let file = root.join("file.txt");
            fs::write(&file, b"source").unwrap();
            let partial = root.join(".output.7z.olo-partial");
            fifo(&partial);
            std::env::set_current_dir(root).unwrap();
            let output = Path::new("output.7z");
            compress(std::slice::from_ref(&file), Format::SevenZip, output, None, &ctl).unwrap();
            assert_eq!(list(output, None, &stop).unwrap()[0].name, "file.txt");
            assert_eq!(fs::metadata(output).unwrap().mode() & 0o777, fs::metadata(file).unwrap().mode() & 0o777);
            use std::os::unix::fs::FileTypeExt;
            assert!(partial.symlink_metadata().unwrap().file_type().is_fifo());
        } else if case == "rar-list" || case == "rar-extract" {
            let first = root.join("archive.part1.rar");
            write_first_rar_volume(&first);
            fifo(&root.join("archive.part2.rar"));
            let error = if case == "rar-list" { list(&first, None, &stop).unwrap_err() } else { extract(&first, &into, None, &ctl).unwrap_err() };
            assert!(matches!(error, Error::Unsupported(ref why) if why == "This RAR archive has more than one volume."), "{error:?}");
        } else {
            fifo(&path);
            match case.as_str() {
                "kind" => assert_eq!(kind(&path), None),
                "list" => assert!(list(&path, None, &stop).is_err()),
                "extract" => assert!(extract(&path, &into, None, &ctl).is_err()),
                "extract-some" => assert!(extract_some(&path, &["entry".into()], "", &into, None, &ctl).is_err()),
                _ => panic!("unknown fixture {case}"),
            }
        }
        assert_eq!(fs::read_dir(&into).unwrap().count(), 0);
        return;
    }

    let mut children = ["kind", "list", "extract", "extract-some", "partial", "rar-list", "rar-extract"].map(|case| {
        let child = Command::new(std::env::current_exe().unwrap()).args(["--exact", std::thread::current().name().unwrap(), "--nocapture"]).env(CASE, case).spawn().unwrap();
        (case, child)
    });
    let deadline = Instant::now() + Duration::from_secs(10);
    let mut failures = Vec::new();
    for (case, child) in &mut children {
        loop {
            if let Some(status) = child.try_wait().unwrap() {
                if !status.success() {
                    failures.push(format!("{case}: {status}"));
                }
                break;
            }
            if Instant::now() >= deadline {
                let _ = child.kill();
                child.wait().unwrap();
                failures.push(format!("{case}: blocked opening the input"));
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    }
    assert!(failures.is_empty(), "{}", failures.join(", "));
}

fn write_first_rar_volume(path: &Path) {
    let mut data = b"Rar!\x1a\x07\x00".to_vec();
    let mut header = |bytes: &[u8]| {
        let mut crc = flate2::Crc::new();
        crc.update(bytes);
        data.extend((crc.sum() as u16).to_le_bytes());
        data.extend(bytes);
    };
    // The main header names the first volume. The file continues in part 2.
    header(&[0x73, 0x11, 0x01, 13, 0, 0, 0, 0, 0, 0, 0]);
    header(&[0x74, 0x02, 0x80, 33, 0, 1, 0, 0, 0, 2, 0, 0, 0, 3, 0, 0, 0, 0, 0, 0, 0, 20, 0x30, 1, 0, 0xa4, 0x81, 0, 0, b'a']);
    data.push(b'a');
    fs::write(path, data).unwrap();
}

#[test]
fn listing_and_extracting_keep_the_archive_that_was_probed() {
    let dir = crate::test_dir::new("archive-probed-");
    let root = dir.path();
    let disk = root.join("disk.zip");
    let path = root.join("archive.zip");
    let replacement = root.join("replacement.zip");
    let into = root.join("output");
    fs::create_dir(&into).unwrap();
    let zip = |path: &Path, entry: &str| {
        let mut writer = zip::ZipWriter::new(File::create(path).unwrap());
        writer.start_file(entry, zip::write::SimpleFileOptions::default()).unwrap();
        writer.write_all(entry.as_bytes()).unwrap();
        writer.finish().unwrap();
    };
    zip(&disk, "original.txt");
    let (stop, mut said) = quiet();
    let mut listed = None;
    let mut extracted = None;
    for listing in [true, false] {
        std::os::unix::fs::symlink(&disk, &path).unwrap();
        zip(&replacement, "replacement.txt");
        REPLACEMENT.replace(Some(replacement.clone()));
        if listing {
            listed = Some(list(&path, None, &stop).unwrap().remove(0).name);
        } else {
            let made = extract(&path, &into, None, &Control::new(&stop, &mut said)).unwrap();
            extracted = Some(fs::read_to_string(&made[0]).unwrap());
        }
        fs::remove_file(&path).unwrap();
    }
    assert_eq!((listed.as_deref(), extracted.as_deref()), (Some("original.txt"), Some("original.txt")));

    let mut file = File::open(&disk).unwrap();
    file.seek(io::SeekFrom::Start(10)).unwrap();
    let kind = kind_of_file(&file, &disk).unwrap();
    assert_eq!(list_file(&file, &disk, kind, None, &stop).unwrap()[0].name, "original.txt");
    assert_eq!(file.stream_position().unwrap(), 10);

    File::create(&path).unwrap();
    assert_eq!(super::kind(&path), None);
    assert!(matches!(list(&path, None, &stop), Err(Error::Unsupported(_))));
}

#[test]
fn compression_never_reads_a_folder_that_took_the_sources_name() {
    let scratch = crate::test_dir::new("archive-redirect-");
    let (source, other, out) = (scratch.path().join("source"), scratch.path().join("other"), scratch.path().join("out.zip"));
    for dir in [&source, &other] {
        fs::create_dir(dir).unwrap();
        fs::write(dir.join("same"), dir.as_os_str().as_bytes()).unwrap();
    }
    let (stop, mut said) = quiet();
    REDIRECT_WALK.set(Some(other));
    let result = compress(&[source], Format::Zip, &out, None, &Control::new(&stop, &mut said));
    assert!(result.is_err() && !out.exists(), "{result:?}");
}

#[test]
fn compression_keeps_both_sources_and_refuses_lossy_names() {
    let scratch = crate::test_dir::new("archive-names-");
    let root = scratch.path();
    let sources = ["first", "second"].map(|name| {
        let dir = root.join(name);
        fs::create_dir(&dir).unwrap();
        let path = dir.join("notes.txt");
        fs::write(&path, name).unwrap();
        path
    });
    let (stop, mut said) = quiet();
    for format in [Format::Zip, Format::Tar, Format::SevenZip] {
        let out = root.join(format!("..{}", format.extension()));
        compress(&sources, format, &out, None, &Control::new(&stop, &mut said)).unwrap();
        let made = extract(&out, root, None, &Control::new(&stop, &mut said)).unwrap();
        assert_eq!(made.len(), 1);
        assert_eq!(made[0].parent(), Some(root));
        assert_eq!(fs::read(made[0].join("notes.txt")).unwrap(), b"first");
        assert_eq!(fs::read(made[0].join("notes 2.txt")).unwrap(), b"second");
    }
    let out = root.join("bad.zip");
    let input = root.join("bad");
    fs::create_dir(&input).unwrap();
    let bad = OsStr::from_bytes(b"notes-\xff.txt");
    fs::write(input.join(bad), "original").unwrap();
    for link in [false, true] {
        if link {
            fs::remove_file(input.join(bad)).unwrap();
            std::os::unix::fs::symlink(bad, input.join("link")).unwrap();
        }
        assert!(compress(std::slice::from_ref(&input), Format::Zip, &out, None, &Control::new(&stop, &mut said)).is_err());
        assert!(!out.exists());
    }
}

#[test]
fn compression_refuses_a_file_replaced_after_the_walk() {
    let dir = crate::test_dir::new("archive-source-");
    let file = dir.path().join("input.txt");
    let replacement = dir.path().join("replacement.txt");
    let output = dir.path().join("output.zip");
    fs::write(&file, b"original").unwrap();
    fs::write(&replacement, b"replaced").unwrap();
    let stop = AtomicBool::new(false);
    let mut progress = |p: &Progress| {
        if p.item == "input.txt" && replacement.exists() {
            fs::rename(&replacement, &file).unwrap();
        }
    };
    let ctl = Control::new(&stop, &mut progress);
    assert!(compress(std::slice::from_ref(&file), Format::Zip, &output, None, &ctl).is_err());
    assert!(!output.exists());
    assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);
}

#[test]
fn compression_rejects_invalid_leaves_and_keeps_raw_names_in_symlinked_folders() {
    let dir = crate::test_dir::new("archive-publish-");
    let file = dir.path().join("notes.txt");
    let target = dir.path().join("target");
    let alias = dir.path().join("alias");
    fs::create_dir(&target).unwrap();
    std::os::unix::fs::symlink(&target, &alias).unwrap();
    let name = OsStr::from_bytes(b"notes-\xff.zip");
    let output = alias.join(name);
    fs::write(&file, b"notes").unwrap();
    let (stop, mut progress) = quiet();
    let ctl = Control::new(&stop, &mut progress);
    for invalid in [output.join(""), alias.join("."), alias.join("..")] {
        let result = compress(std::slice::from_ref(&file), Format::Zip, &invalid, None, &ctl);
        assert!(matches!(result, Err(Error::Io(e)) if e.kind() == io::ErrorKind::InvalidInput), "{invalid:?}");
    }
    assert_eq!(fs::read_dir(&target).unwrap().count(), 0);
    compress(&[file], Format::Zip, &output, None, &ctl).unwrap();
    assert_eq!(list(&target.join(name), None, &stop).unwrap()[0].name, "notes.txt");
}

#[test]
fn moving_the_output_folder_leaves_no_stage_on_cancel_or_publish_failure() {
    let leftovers = [true, false].map(|cancel| {
        let dir = crate::test_dir::new("archive-moved-parent-");
        let source = dir.path().join("notes.txt");
        let out = dir.path().join("out");
        let moved = dir.path().join("moved");
        fs::write(&source, b"notes").unwrap();
        fs::create_dir(&out).unwrap();
        let stop = AtomicBool::new(false);
        let mut progress = |p: &Progress| {
            if p.item == "notes.txt" && !moved.exists() {
                fs::rename(&out, &moved).unwrap();
                stop.store(cancel, Ordering::Relaxed);
            }
        };
        let ctl = Control::new(&stop, &mut progress);
        let result = compress(&[source], Format::Zip, &out.join("notes.zip"), None, &ctl);
        if cancel {
            assert!(matches!(result, Err(Error::Cancelled)), "{result:?}");
        } else {
            assert!(matches!(&result, Err(Error::Io(e)) if e.kind() == io::ErrorKind::NotFound), "{result:?}");
        }
        assert!(!out.exists());
        fs::read_dir(&moved).unwrap().count()
    });
    assert_eq!(leftovers, [0, 0], "stage entries after Stop and after a failed publish");
}

#[test]
fn replacing_the_output_folder_does_not_redirect_publication() {
    let dir = crate::test_dir::new("archive-replaced-parent-");
    let source = dir.path().join("notes.txt");
    let out = dir.path().join("out");
    let moved = dir.path().join("moved");
    fs::write(&source, b"notes").unwrap();
    fs::create_dir(&out).unwrap();
    let stop = AtomicBool::new(false);
    let mut progress = |p: &Progress| {
        if p.item == "notes.txt" && !moved.exists() {
            fs::rename(&out, &moved).unwrap();
            fs::create_dir(&out).unwrap();
        }
    };
    let ctl = Control::new(&stop, &mut progress);
    let result = compress(&[source], Format::Zip, &out.join("notes.zip"), None, &ctl);
    let moved_entries = fs::read_dir(&moved).unwrap().count();
    let replacement_entries = fs::read_dir(&out).unwrap().count();
    assert_eq!((matches!(&result, Err(Error::Io(_))), moved_entries, replacement_entries), (true, 0, 0), "{result:?}");
}

#[test]
fn a_destination_created_during_compression_keeps_its_contents() {
    let dir = crate::test_dir::new("archive-destination-");
    let file = dir.path().join("notes.txt");
    let output = dir.path().join("notes.zip");
    fs::write(&file, b"notes").unwrap();
    let stop = AtomicBool::new(false);
    let mut progress = |p: &Progress| {
        if p.done > 0 && p.done == p.total && !output.exists() {
            fs::write(&output, b"somebody else's file").unwrap();
        }
    };
    let mut published = false;
    let mut record = |_: &Path, _: Metadata| published = true;
    let result = compress(&[file], Format::Zip, &output, None, &Control::new(&stop, &mut progress).on_published(&mut record));
    assert!(!published, "Undo cannot take someone else's file");
    assert!(matches!(result, Err(Error::Io(e)) if e.kind() == io::ErrorKind::AlreadyExists));
    assert_eq!(fs::read(&output).unwrap(), b"somebody else's file");
    assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 2);
}

#[test]
fn an_archive_source_truncated_after_the_first_read_prevents_publication() {
    let dir = crate::test_dir::new("archive-truncated-");
    let file = dir.path().join("notes.txt");
    let mut results = Vec::new();
    for format in [Format::Zip, Format::Tar, Format::SevenZip] {
        let output = dir.path().join(format!("notes{}", format.extension()));
        fs::write(&file, vec![b'a'; 256 << 10]).unwrap();
        let stop = AtomicBool::new(false);
        let mut changed = false;
        let mut progress = |p: &Progress| {
            if !changed && p.done > 0 && p.done < p.total {
                File::options().write(true).open(&file).unwrap().set_len(p.done).unwrap();
                changed = true;
            }
        };
        let mut ctl = Control::new(&stop, &mut progress);
        ctl.report_each_read = true;
        let result = compress(std::slice::from_ref(&file), format, &output, None, &ctl);
        assert!(changed, "{format:?} must report a partial read");
        results.push((format, result, output.exists()));
    }
    assert!(results.iter().all(|(_, r, published)| r.is_err() && !published), "{results:?}");
    assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);
}

#[test]
fn a_failed_directory_entry_prevents_publication() {
    let dir = crate::test_dir::new("archive-unreadable-");
    let input = dir.path().join("input");
    fs::create_dir(&input).unwrap();
    fs::write(input.join("one"), b"one").unwrap();
    fs::write(input.join("two"), b"two").unwrap();
    let output = dir.path().join("output.zip");
    let (stop, mut progress) = quiet();
    UNREADABLE_ENTRIES.replace(Some(input.clone()));
    let result = compress(&[input], Format::Zip, &output, None, &Control::new(&stop, &mut progress));
    UNREADABLE_ENTRIES.replace(None);
    assert!(matches!(result, Err(Error::Io(e)) if e.raw_os_error() == Some(libc::EIO)));
    assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);
}

/// photos/ (a.jpg, sub/b.txt, an executable, a link), and notes.txt.
fn tree(root: &Path) -> Vec<PathBuf> {
    let p = root.join("photos");
    fs::create_dir_all(p.join("sub")).unwrap();
    fs::write(p.join("a.jpg"), vec![7u8; 300_000]).unwrap();
    fs::write(p.join("sub/b.txt"), "hello").unwrap();
    fs::write(p.join("run.sh"), "#!/bin/sh\necho hi\n").unwrap();
    fs::set_permissions(p.join("run.sh"), fs::Permissions::from_mode(0o755)).unwrap();
    std::os::unix::fs::symlink("sub/b.txt", p.join("link")).unwrap();
    fs::write(root.join("notes.txt"), "notes").unwrap();
    sink::set_mtime(&root.join("notes.txt"), 1_700_000_000);
    vec![p, root.join("notes.txt")]
}

fn quiet() -> (AtomicBool, impl FnMut(&Progress)) {
    (AtomicBool::new(false), |_: &Progress| {})
}

#[test]
fn every_format_round_trips() {
    let scratch = crate::test_dir::new("round-");
    let d = scratch.path();
    let src = d.join("src");
    fs::create_dir_all(&src).unwrap();
    let sources = tree(&src);
    for format in Format::ALL {
        let out = d.join(format!("out{}", format.extension()));
        let (stop, mut said) = quiet();
        let mut seen = Vec::new();
        let mut progress = |p: &Progress| {
            seen.push(p.done);
            said(p)
        };
        compress(&sources, format, &out, None, &Control::new(&stop, &mut progress)).unwrap_or_else(|e| panic!("{format:?}: {e}"));
        assert!(seen.last().is_some_and(|&d| d >= 300_000), "{format:?} said how far it got");
        let k = kind(&out).unwrap_or_else(|| panic!("{format:?} not known"));
        let names: Vec<String> = list(&out, None, &stop).unwrap().into_iter().map(|e| e.name.trim_end_matches('/').to_owned()).collect();
        assert!(names.iter().any(|n| n == "photos/sub/b.txt") && names.iter().any(|n| n == "notes.txt"), "{format:?} ({k:?}) lists {names:?}");
        let into = d.join(format!("x{}", format.extension().replace('.', "-")));
        fs::create_dir_all(&into).unwrap();
        let (stop, mut said) = quiet();
        let made = extract(&out, &into, None, &Control::new(&stop, &mut said)).unwrap_or_else(|e| panic!("{format:?}: {e}"));
        // Two things at the top: in a folder named for the archive.
        assert_eq!(made, vec![into.join("out")], "{format:?}");
        let got = into.join("out");
        assert_eq!(fs::read(got.join("photos/a.jpg")).unwrap(), vec![7u8; 300_000], "{format:?}");
        assert_eq!(fs::read_to_string(got.join("photos/sub/b.txt")).unwrap(), "hello");
        assert_eq!(fs::metadata(got.join("photos/run.sh")).unwrap().permissions().mode() & 0o777, 0o755, "{format:?} kept the executable bit");
        if format != Format::SevenZip {
            assert_eq!(fs::read_link(got.join("photos/link")).unwrap(), PathBuf::from("sub/b.txt"), "{format:?} kept the link");
        }
        assert_eq!(fs::metadata(got.join("notes.txt")).unwrap().mtime(), 1_700_000_000, "{format:?} kept the time");
        // Nothing half made left behind.
        assert!(fs::read_dir(&into).unwrap().flatten().all(|e| !e.file_name().to_string_lossy().starts_with('.')));
    }
}

#[test]
fn one_thing_comes_out_beside_and_names_are_kept_free() {
    let scratch = crate::test_dir::new("one-");
    let d = scratch.path();
    fs::write(d.join("report.pdf"), "pdf").unwrap();
    let out = d.join(archive_name(&[d.join("report.pdf")], Format::Zip));
    assert!(out.ends_with("report.pdf.zip"));
    let (stop, mut said) = quiet();
    let mut published = Vec::new();
    let mut record = |p: &Path, m: Metadata| published.push((p.to_owned(), m.ino()));
    compress(&[d.join("report.pdf")], Format::Zip, &out, None, &Control::new(&stop, &mut said).on_published(&mut record)).unwrap();
    // report.pdf is there already: the one coming out is "report 2.pdf".
    let made = extract(&out, d, None, &Control::new(&stop, &mut said).on_published(&mut record)).unwrap();
    assert_eq!(made, vec![d.join("report 2.pdf")]);
    assert_eq!(published, [(out.clone(), out.symlink_metadata().unwrap().ino()), (made[0].clone(), made[0].symlink_metadata().unwrap().ino())]);
    assert_eq!(unique(&d.join("report.pdf.zip")), d.join("report.pdf 2.zip"));
    assert_eq!(base_name(Path::new("photos.tar.gz"), Kind::Tar(Codec::Gzip)), "photos");
    assert_eq!(base_name(Path::new("x.TGZ"), Kind::Tar(Codec::Gzip)), "x");
    assert_eq!(base_name(Path::new("..zip"), Kind::Zip), "..zip contents");
}

#[test]
fn passwords_are_asked_for_and_checked() {
    let scratch = crate::test_dir::new("pw-");
    let d = scratch.path();
    let src = d.join("secret.txt");
    fs::write(&src, "the plans").unwrap();
    for format in [Format::Zip, Format::SevenZip] {
        let out = d.join(format!("s{}", format.extension()));
        let (stop, mut said) = quiet();
        compress(std::slice::from_ref(&src), format, &out, Some("hunter2"), &Control::new(&stop, &mut said)).unwrap();
        let into = d.join(format!("into{}", format.extension().replace('.', "-")));
        fs::create_dir_all(&into).unwrap();
        let none = extract(&out, &into, None, &Control::new(&stop, &mut said));
        assert!(matches!(none, Err(Error::Password(_))), "{format:?}: {none:?}");
        let wrong = extract(&out, &into, Some("nope"), &Control::new(&stop, &mut said));
        assert!(matches!(wrong, Err(Error::Password(true)) | Err(Error::Bad(_))), "{format:?}: {wrong:?}");
        assert!(!into.join("secret.txt").exists(), "{format:?}: nothing with a wrong password");
        extract(&out, &into, Some("hunter2"), &Control::new(&stop, &mut said)).unwrap();
        assert_eq!(fs::read_to_string(into.join("secret.txt")).unwrap(), "the plans", "{format:?}");
    }
}

/// A tar of `(name, kind byte, link, data)` written by hand: what tar
/// programs refuse to make.
fn raw_tar(entries: &[(&str, u8, &str, &[u8])]) -> Vec<u8> {
    let mut out = Vec::new();
    for (name, kind, link, data) in entries {
        let mut h = [0u8; 512];
        h[..name.len()].copy_from_slice(name.as_bytes());
        h[100..107].copy_from_slice(b"0000644");
        h[108..115].copy_from_slice(b"0000000");
        h[116..123].copy_from_slice(b"0000000");
        h[124..135].copy_from_slice(format!("{:011o}", data.len()).as_bytes());
        h[136..147].copy_from_slice(b"00000000000");
        h[156] = *kind;
        h[157..157 + link.len()].copy_from_slice(link.as_bytes());
        h[257..263].copy_from_slice(b"ustar\0");
        h[263..265].copy_from_slice(b"00");
        h[148..156].copy_from_slice(b"        ");
        let sum: u32 = h.iter().map(|b| *b as u32).sum();
        h[148..155].copy_from_slice(format!("{sum:06o}\0").as_bytes());
        out.extend_from_slice(&h);
        out.extend_from_slice(data);
        out.extend(std::iter::repeat_n(0u8, (512 - data.len() % 512) % 512));
    }
    out.extend([0u8; 1024]);
    out
}

#[test]
fn tar_pax_dates_survive_listing_and_extraction() {
    let scratch = crate::test_dir::new("pax-dates-");
    let root = scratch.path();
    let archive = root.join("notes.tar");
    let bytes = raw_tar(&[
        ("PaxHeaders/notes", b'x', "", b"20 mtime=-315619200\n"),
        ("notes/", b'5', "", b""),
        ("PaxHeaders/old", b'x', "", b"22 mtime=-0.250000000\n"),
        ("notes/old", b'0', "", b"letter"),
        ("notes/epoch", b'0', "", b""),
        ("PaxHeaders/early", b'x', "", b"23 mtime=-60.000000001\n"),
        ("notes/early", b'0', "", b""),
        ("notes/alias", b'1', "notes/old", b""),
        ("PaxHeaders/overflow", b'x', "", b"32 mtime=-9223372036854775808.1\n"),
        ("notes/overflow", b'0', "", b""),
    ]);
    fs::write(&archive, bytes).unwrap();
    let (stop, mut said) = quiet();
    let ctl = Control::new(&stop, &mut said);
    let items = list(&archive, None, &stop).unwrap();
    let listed = |path: &str| items.iter().find(|e| e.path.as_deref() == Some(Path::new(path))).unwrap().mtime;
    extract(&archive, root, None, &ctl).unwrap();
    for (name, time) in [("notes", -315_619_200), ("notes/old", -1), ("notes/epoch", 0), ("notes/early", -61)] {
        assert_eq!(listed(name), Some(time), "{name}");
        assert_eq!(root.join(name).metadata().unwrap().mtime(), time, "{name}");
    }
    assert_eq!(listed("notes/overflow"), None);

    // Extract Selected rereads the original member for this link.
    let made = extract_some(&archive, &["notes/alias".into()], "notes", root, None, &ctl).unwrap();
    assert_eq!(made, [root.join("alias")]);
    assert_eq!(fs::read(&made[0]).unwrap(), b"letter");
    assert_eq!(made[0].metadata().unwrap().mtime(), -1);
}

#[test]
fn tar_keeps_negative_dates_from_older_archives_and_writes_signed_gnu_times() {
    let scratch = crate::test_dir::new("gnu-dates-");
    let root = scratch.path();
    let archive = root.join("old.tar");
    // Earlier Olo archives encoded the last second of 1969 as u64::MAX.
    let mut old = tar::Header::new_gnu();
    old.set_mode(0o600);
    old.set_size(3);
    old.set_mtime(u64::MAX);
    let mut writer = tar::Builder::new(File::create(&archive).unwrap());
    writer.append_data(&mut old, "note", &b"old"[..]).unwrap();
    writer.into_inner().unwrap();

    let (stop, mut said) = quiet();
    let ctl = Control::new(&stop, &mut said);
    let files = extract(&archive, root, None, &ctl).unwrap();
    assert_eq!(files[0].metadata().unwrap().mtime(), -1);
    let new = root.join("new.tar");
    compress(&files, Format::Tar, &new, None, &ctl).unwrap();
    // Other tar readers use all twelve bytes of the signed field.
    let bytes = fs::read(&new).unwrap();
    assert_eq!(tar::Header::from_byte_slice(&bytes[..512]).as_old().mtime, [0xff; 12]);
    assert_eq!(list(&new, None, &stop).unwrap()[0].mtime, Some(-1));
}

#[test]
fn nothing_is_written_outside() {
    let scratch = crate::test_dir::new("evil-");
    let d = scratch.path();
    let into = d.join("into");
    fs::create_dir_all(&into).unwrap();
    let evil = raw_tar(&[
        ("../escaped.txt", b'0', "", b"out"),
        ("/tmp/olo-archive-absolute.txt", b'0', "", b"abs"),
        ("ok/fine.txt", b'0', "", b"fine"),
        ("ok/up", b'2', "../../escaped-link", b""),
        ("ok/etc", b'2', "/etc", b""),
        // A link to a folder, then a file "through" it: never followed.
        ("ok/sneaky", b'2', ".", b""),
        ("ok/sneaky/x.txt", b'0', "", b"x"),
    ]);
    let t = d.join("evil.tar");
    fs::write(&t, evil).unwrap();
    let (stop, mut said) = quiet();
    let made = extract(&t, &into, None, &Control::new(&stop, &mut said));
    // (One top-level thing, "ok": it comes out as it is.)
    let made = made.unwrap();
    assert_eq!(made, vec![into.join("ok")]);
    assert!(!d.join("escaped.txt").exists() && !Path::new("/tmp/olo-archive-absolute.txt").exists());
    assert_eq!(fs::read_to_string(into.join("ok/fine.txt")).unwrap(), "fine");
    assert!(into.join("ok/up").symlink_metadata().is_err(), "a link out isn't made");
    assert!(into.join("ok/etc").symlink_metadata().is_err(), "an absolute link isn't made");
    // ok/sneaky/x.txt went in a real folder (the link to "." made after, or not).
    assert!(!into.join("x.txt").exists());
}

/// A newc cpio of `entries` (name, mode, data), with its trailer.
fn newc(entries: &[(&str, u32, &[u8])]) -> Vec<u8> {
    newc_links(entries, 1)
}

fn newc_links(entries: &[(&str, u32, &[u8])], links: u32) -> Vec<u8> {
    let mut c = Vec::new();
    for (name, mode, data) in entries.iter().chain(&[("TRAILER!!!", 0, &b""[..])]) {
        let ns = name.len() + 1;
        c.extend_from_slice(
            format!("070701{:08x}{:08x}{:08x}{:08x}{:08x}{:08x}{:08x}{:08x}{:08x}{:08x}{:08x}{:08x}{:08x}", 1, mode, 0, 0, links, 1_600_000_000u32, data.len(), 0, 0, 0, 0, ns, 0).as_bytes(),
        );
        c.extend_from_slice(name.as_bytes());
        c.push(0);
        while c.len() % 4 != 0 {
            c.push(0);
        }
        c.extend_from_slice(data);
        while c.len() % 4 != 0 {
            c.push(0);
        }
    }
    c
}

#[test]
fn selected_hard_links_share_the_data_without_extracting_the_other_names() {
    let root = crate::test_dir::new("archive-hard-links-");
    let (stop, mut said) = quiet();
    for (name, bytes) in [
        ("links.tar", raw_tar(&[("hidden", b'0', "", b"original"), ("top/one", b'1', "hidden", b""), ("top/two", b'1', "top/one", b"")])),
        ("links.rar", rar5(&[("hidden", 0o100644, b"original", None), ("top/one", 0o100644, b"", Some((4, "hidden"))), ("top/two", 0o100644, b"", Some((4, "hidden")))])),
        ("last.cpio", newc_links(&[("top/one", 0o100644, b""), ("top/two", 0o100644, b""), ("hidden", 0o100644, b"original")], 3)),
        ("first.cpio", newc_links(&[("hidden", 0o100644, b"original"), ("top/one", 0o100644, b""), ("top/two", 0o100644, b"")], 3)),
    ] {
        let archive = root.path().join(name);
        fs::write(&archive, bytes).unwrap();
        let into = root.path().join(format!("{name}.output"));
        fs::create_dir(&into).unwrap();
        let ctl = Control::new(&stop, &mut said);
        let made = extract_some(&archive, &["top/one".into(), "top/two".into()], "top", &into, None, &ctl).unwrap();
        assert_eq!(made, [into.join("one"), into.join("two")], "{name}");
        assert_eq!(fs::read(&made[0]).unwrap(), b"original", "{name}");
        assert_eq!(made[0].metadata().unwrap().ino(), made[1].metadata().unwrap().ino(), "{name}");
        assert_eq!(fs::read_dir(&into).unwrap().count(), 2, "{name}");
    }
}

#[test]
fn the_next_block_must_fit_before_extraction_writes_it() {
    let scratch = crate::test_dir::new("archive-space-");
    let (stop, mut said) = quiet();
    let mut missed = Vec::new();
    for (name, bytes) in [
        ("two.tar", raw_tar(&[("one", b'0', "", b"1234"), ("two", b'0', "", b"5678")])),
        ("link.tar", raw_tar(&[("one", b'0', "", b"1234"), ("two", b'1', "one", b"")])),
        ("two.rar", rar5(&[("one", 0o100644, b"1234", None), ("two", 0o100644, b"5678", None)])),
        ("copy.rar", rar5(&[("one", 0o100644, b"1234", None), ("two", 0o100644, b"", Some((5, "one")))])),
    ] {
        let archive = scratch.path().join(name);
        fs::write(&archive, bytes).unwrap();
        for capacity in [7, 8] {
            let into = scratch.path().join(format!("{name}-{capacity}"));
            fs::create_dir(&into).unwrap();
            fs::write(into.join("kept"), "untouched").unwrap();
            let ctl = Control::new(&stop, &mut said);
            CAPACITY.set(Some(capacity));
            NO_HARD_LINKS.set(true);
            let result = if name == "copy.rar" { extract_some(&archive, &["two".into()], "", &into, None, &ctl) } else { extract(&archive, &into, None, &ctl) };
            NO_HARD_LINKS.set(false);
            CAPACITY.set(None);
            assert_eq!(fs::read(into.join("kept")).unwrap(), b"untouched");
            if capacity == 8 {
                assert!(result.is_ok(), "{name} fits: {result:?}");
            } else if matches!(result, Err(Error::Io(e)) if e.kind() == io::ErrorKind::StorageFull) {
                assert_eq!(fs::read_dir(&into).unwrap().count(), 1, "{name} left a partial result");
            } else {
                missed.push(name);
            }
        }
    }
    assert!(missed.is_empty(), "the final block exceeded the space left for {missed:?}");
}

#[test]
fn hard_link_copies_are_counted_and_can_be_stopped() {
    let root = crate::test_dir::new("archive-link-fallback-");
    let path = root.path().join("input.tar");
    let into = root.path().join("output");
    fs::create_dir(&into).unwrap();
    let data = vec![7u8; 192 << 10];
    fs::write(&path, raw_tar(&[("top/one", b'0', "", &data), ("top/two", b'1', "top/one", b"")])).unwrap();
    let size = path.metadata().unwrap().len();
    for cancel in [true, false] {
        let stop = AtomicBool::new(false);
        let mut last = (0, 0);
        let mut progress = |p: &Progress| {
            last = (p.done, p.total);
            if cancel && p.done > size {
                stop.store(true, Ordering::Relaxed);
            }
        };
        let mut ctl = Control::new(&stop, &mut progress);
        ctl.report_each_read = true;
        NO_HARD_LINKS.set(true);
        let result = extract(&path, &into, None, &ctl);
        NO_HARD_LINKS.set(false);
        if cancel {
            assert!(matches!(result, Err(Error::Cancelled)), "{result:?}");
            assert_eq!(fs::read_dir(&into).unwrap().count(), 0);
        } else {
            let made = result.unwrap();
            assert_eq!(last, (size + data.len() as u64, size + data.len() as u64));
            assert_eq!(fs::read(made[0].join("two")).unwrap(), data);
        }
    }
}

#[test]
fn large_tar_headers_are_refused_but_data_of_the_same_size_streams() {
    let root = crate::test_dir::new("archive-tar-headers-");
    let archive = root.path().join("headers.tar");
    let into = root.path().join("output");
    fs::create_dir(&into).unwrap();
    let (stop, mut said) = quiet();
    let big = vec![b'x'; 2 << 20];
    for kind in [b'L', b'K', b'x'] {
        fs::write(&archive, raw_tar(&[("meta", kind, "", &big), ("file", b'0', "", b"contents")])).unwrap();
        assert!(list(&archive, None, &stop).is_err());
        assert!(extract(&archive, &into, None, &Control::new(&stop, &mut said)).is_err());
        assert_eq!(fs::read_dir(&into).unwrap().count(), 0);
    }
    fs::write(&archive, raw_tar(&[("file", b'0', "", &big), ("next", b'0', "", b"contents")])).unwrap();
    assert_eq!(list(&archive, None, &stop).unwrap().len(), 2);
    let made = extract(&archive, &into, None, &Control::new(&stop, &mut said)).unwrap();
    assert_eq!(fs::read(made[0].join("file")).unwrap(), big);
    assert_eq!(fs::read(made[0].join("next")).unwrap(), b"contents");
}

#[test]
fn a_single_compressed_file_and_cpio() {
    let scratch = crate::test_dir::new("single-");
    let d = scratch.path();
    let gz = d.join("log.txt.gz");
    let mut e = flate2::write::GzEncoder::new(fs::File::create(&gz).unwrap(), flate2::Compression::default());
    e.write_all(b"line\n").unwrap();
    e.finish().unwrap();
    assert_eq!(kind(&gz), Some(Kind::Single(Codec::Gzip)));
    let (stop, mut said) = quiet();
    let made = extract(&gz, d, None, &Control::new(&stop, &mut said)).unwrap();
    assert_eq!(made, vec![d.join("log.txt")]);
    assert_eq!(fs::read_to_string(d.join("log.txt")).unwrap(), "line\n");

    // A newc cpio: a folder, a file in it, a link.
    let c = newc(&[("init", 0o040755, b""), ("init/hello", 0o100644, b"hi there"), ("init/link", 0o120777, b"hello")]);
    let cp = d.join("root.cpio");
    fs::write(&cp, &c).unwrap();
    assert_eq!(kind(&cp), Some(Kind::Cpio(Codec::None)));
    let l = list(&cp, None, &stop).unwrap();
    assert_eq!(l.iter().map(|e| e.name.as_str()).collect::<Vec<_>>(), ["init", "init/hello", "init/link"]);
    let into = d.join("cp");
    fs::create_dir_all(&into).unwrap();
    extract(&cp, &into, None, &Control::new(&stop, &mut said)).unwrap();
    assert_eq!(fs::read_to_string(into.join("init/hello")).unwrap(), "hi there");
    assert_eq!(fs::read_link(into.join("init/link")).unwrap(), PathBuf::from("hello"));
}

/// The smallest ISO 9660 image: a root holding HELLO.TXT;1 and a folder
/// DOCS holding README.TXT;1.
fn tiny_iso() -> Vec<u8> {
    let mut img = vec![0u8; 24 * 2048];
    let rec = |lba: u32, len: u32, dir: bool, name: &[u8]| -> Vec<u8> {
        let nl = name.len();
        let rl = 33 + nl + (1 - nl % 2);
        let mut r = vec![0u8; rl];
        r[0] = rl as u8;
        r[2..6].copy_from_slice(&lba.to_le_bytes());
        r[6..10].copy_from_slice(&lba.to_be_bytes());
        r[10..14].copy_from_slice(&len.to_le_bytes());
        r[14..18].copy_from_slice(&len.to_be_bytes());
        r[18..25].copy_from_slice(&[126, 11, 15, 12, 0, 0, 0]);
        r[25] = if dir { 2 } else { 0 };
        r[32] = nl as u8;
        r[33..33 + nl].copy_from_slice(name);
        r
    };
    // Sector 16: the primary volume descriptor; 17: the terminator.
    img[16 * 2048] = 1;
    img[16 * 2048 + 1..16 * 2048 + 6].copy_from_slice(b"CD001");
    let root = rec(20, 2048, true, &[0]);
    img[16 * 2048 + 156..16 * 2048 + 156 + root.len()].copy_from_slice(&root);
    img[17 * 2048] = 255;
    img[17 * 2048 + 1..17 * 2048 + 6].copy_from_slice(b"CD001");
    // Sector 20: the root; 21: DOCS; 22, 23: the files.
    let mut at = 20 * 2048;
    for r in [rec(20, 2048, true, &[0]), rec(20, 2048, true, &[1]), rec(21, 2048, true, b"DOCS"), rec(22, 5, false, b"HELLO.TXT;1")] {
        img[at..at + r.len()].copy_from_slice(&r);
        at += r.len();
    }
    let mut at = 21 * 2048;
    for r in [rec(21, 2048, true, &[0]), rec(20, 2048, true, &[1]), rec(23, 6, false, b"README.TXT;1")] {
        img[at..at + r.len()].copy_from_slice(&r);
        at += r.len();
    }
    img[22 * 2048..22 * 2048 + 5].copy_from_slice(b"hello");
    img[23 * 2048..23 * 2048 + 6].copy_from_slice(b"readme");
    img
}

#[test]
fn a_disc_image_is_read() {
    let scratch = crate::test_dir::new("iso-");
    let d = scratch.path();
    let iso = d.join("disc.iso");
    fs::write(&iso, tiny_iso()).unwrap();
    assert_eq!(kind(&iso), Some(Kind::Iso));
    let (stop, mut said) = quiet();
    let mut names: Vec<String> = list(&iso, None, &stop).unwrap().into_iter().map(|e| e.name).collect();
    names.sort();
    assert_eq!(names, ["DOCS", "DOCS/README.TXT", "HELLO.TXT"]);
    let into = d.join("x");
    fs::create_dir_all(&into).unwrap();
    let made = extract(&iso, &into, None, &Control::new(&stop, &mut said)).unwrap();
    assert_eq!(made, vec![into.join("disc")]);
    assert_eq!(fs::read_to_string(into.join("disc/HELLO.TXT")).unwrap(), "hello");
    assert_eq!(fs::read_to_string(into.join("disc/DOCS/README.TXT")).unwrap(), "readme");
}

/// A UDF image from `tests/data`, unpacked into `d`.
fn udf_image(d: &Path, name: &str) -> PathBuf {
    let data = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/data").join(format!("{name}.zst"));
    let out = d.join(name);
    let mut r = Codec::Zstd.reader(File::open(data).unwrap()).unwrap();
    std::io::copy(&mut r, &mut File::create(&out).unwrap()).unwrap();
    out
}

#[test]
fn a_udf_image_is_read() {
    let scratch = crate::test_dir::new("udf-");
    let d = scratch.path();
    let (stop, mut said) = quiet();
    // genisoimage's: UDF beside an ISO 9660 tree of 8.3 names, so the
    // long names say which tree was read.
    let iso = udf_image(d, "genudf.iso");
    assert_eq!(kind(&iso), Some(Kind::Iso));
    let mut all = list(&iso, None, &stop).unwrap();
    all.sort_by(|a, b| a.name.cmp(&b.name));
    let names: Vec<&str> = all.iter().map(|e| e.name.as_str()).collect();
    assert_eq!(names, ["A long name, with spaces.txt", "Café ünïcode — 日本.txt", "Docs", "Docs/Deeper", "Docs/Deeper/deep.txt", "Docs/big.bin", "Docs/empty.txt", "hello.txt"]);
    let big = all.iter().find(|e| e.name == "Docs/big.bin").unwrap();
    assert_eq!((big.size, &big.kind), (300_000, &EntryKind::File));
    assert_eq!(all.iter().find(|e| e.name == "Docs").unwrap().kind, EntryKind::Dir);
    // 2021-03-04 05:06:07 UTC.
    assert_eq!(all.iter().find(|e| e.name == "hello.txt").unwrap().mtime, Some(1_614_834_367));
    // (genisoimage gives every file r--r--r-- and every folder r-xr-xr-x.)
    assert_eq!(all.iter().find(|e| e.name == "hello.txt").unwrap().mode, Some(0o444));
    let into = d.join("x");
    fs::create_dir_all(&into).unwrap();
    let made = extract(&iso, &into, None, &Control::new(&stop, &mut said)).unwrap();
    assert_eq!(made, vec![into.join("genudf")]);
    let x = into.join("genudf");
    assert_eq!(fs::read_to_string(x.join("hello.txt")).unwrap(), "hello");
    assert_eq!(fs::read_to_string(x.join("Café ünïcode — 日本.txt")).unwrap(), "café");
    assert_eq!(fs::read_to_string(x.join("Docs/Deeper/deep.txt")).unwrap(), "deep");
    assert_eq!(fs::read(x.join("Docs/empty.txt")).unwrap(), b"");
    let want: Vec<u8> = (0..300_000u32).map(|i| (i * 7 % 251) as u8).collect();
    assert!(fs::read(x.join("Docs/big.bin")).unwrap() == want, "big.bin differs");
    // mkudffs's, empty: 1.02 with strategy 4096 in 512-byte blocks, 2.01
    // with the root's names in its entry, 2.01 in 512-byte blocks, and
    // 2.50 as a BD-R has it (a virtual allocation table under a metadata
    // partition).
    for (name, maps) in [("u102.img", &["physical"][..]), ("u201.img", &["physical"]), ("u201s.img", &["physical"]), ("u250.img", &["physical", "virtual"])] {
        let img = udf_image(d, name);
        assert_eq!(udf::Udf::open(File::open(&img).unwrap()).unwrap().map_kinds(), maps, "{name}");
        assert_eq!(kind(&img), Some(Kind::Iso), "{name}");
        assert_eq!(list(&img, None, &stop).map(|l| l.len()).map_err(|e| e.to_string()), Ok(0), "{name}");
    }
    // UDF 2.50's metadata partition (which mkudffs doesn't make): the
    // 2.01 image with one laid over its partition in two runs, its last
    // four blocks then the rest from the start, the file set and the
    // root found through it.
    let img = udf_image(d, "u201.img");
    let mut b = fs::read(&img).unwrap();
    let bs = 2048;
    let checksum = |t: &mut [u8]| t[4] = t[..16].iter().enumerate().filter(|(i, _)| *i != 4).fold(0u8, |s, (_, v)| s.wrapping_add(*v));
    let at = |b: &[u8], i: usize| u32::from_le_bytes(b[i..i + 4].try_into().unwrap()) as usize;
    let blocks: Vec<usize> = (0..b.len() / bs).filter(|i| udf_tag(&b[i * bs..]).is_some()).collect();
    let pd = *blocks.iter().find(|&&i| udf_tag(&b[i * bs..]) == Some(5)).unwrap();
    let (start, plen) = (at(&b, pd * bs + 188), at(&b, pd * bs + 192));
    let (shift, meta_fe) = (4, plen - 1);
    for i in blocks.iter().copied().filter(|&i| udf_tag(&b[i * bs..]) == Some(6)).collect::<Vec<_>>() {
        let l = &mut b[i * bs..(i + 1) * bs];
        let fsd = at(l, 252) + shift;
        l[252..256].copy_from_slice(&(fsd as u32).to_le_bytes());
        l[256..258].copy_from_slice(&1u16.to_le_bytes());
        let mtl = at(l, 264);
        l[264..268].copy_from_slice(&(mtl as u32 + 64).to_le_bytes());
        l[268..272].copy_from_slice(&2u32.to_le_bytes());
        let m = &mut l[440 + mtl..440 + mtl + 64];
        m[..2].copy_from_slice(&[2, 64]);
        m[5..28].copy_from_slice(b"*UDF Metadata Partition");
        m[36..38].copy_from_slice(&1u16.to_le_bytes());
        m[40..44].copy_from_slice(&(meta_fe as u32).to_le_bytes());
        m[44..48].copy_from_slice(&(meta_fe as u32).to_le_bytes());
        m[48..52].copy_from_slice(&u32::MAX.to_le_bytes());
        checksum(l);
    }
    for i in blocks.iter().copied().filter(|&i| udf_tag(&b[i * bs..]) == Some(256)).collect::<Vec<_>>() {
        let l = &mut b[i * bs..(i + 1) * bs];
        let root = at(l, 404) + shift;
        l[404..408].copy_from_slice(&(root as u32).to_le_bytes());
        l[408..410].copy_from_slice(&1u16.to_le_bytes());
        checksum(l);
    }
    // The metadata file's entry: two short extents, the partition's last
    // four blocks then its first.
    let l = &mut b[(start + meta_fe) * bs..(start + meta_fe + 1) * bs];
    l.fill(0);
    l[..2].copy_from_slice(&261u16.to_le_bytes());
    l[2] = 2;
    l[16 + 4] = 4;
    l[16 + 11] = 250;
    l[56..64].copy_from_slice(&(((plen - 4 + shift) * bs) as u64).to_le_bytes());
    l[172..176].copy_from_slice(&16u32.to_le_bytes());
    l[176..180].copy_from_slice(&((shift * bs) as u32).to_le_bytes());
    l[180..184].copy_from_slice(&((plen - 4) as u32).to_le_bytes());
    l[184..188].copy_from_slice(&(((plen - 4) * bs) as u32).to_le_bytes());
    checksum(l);
    fs::write(&img, &b).unwrap();
    assert_eq!(udf::Udf::open(File::open(&img).unwrap()).unwrap().map_kinds(), ["physical", "metadata"]);
    assert_eq!(list(&img, None, &stop).map(|l| l.len()).map_err(|e| e.to_string()), Ok(0));
}

/// A UDF descriptor's tag identifier, when its checksum adds up.
fn udf_tag(b: &[u8]) -> Option<u16> {
    let sum = b[..16].iter().enumerate().filter(|(i, _)| *i != 4).fold(0u8, |s, (_, v)| s.wrapping_add(*v));
    (sum == b[4] && b[..16].iter().any(|&v| v != 0)).then(|| u16::from_le_bytes([b[0], b[1]]))
}

#[test]
fn stopping_leaves_nothing() {
    let scratch = crate::test_dir::new("stop-");
    let d = scratch.path();
    let big = d.join("big.bin");
    fs::write(&big, vec![1u8; 4 << 20]).unwrap();
    let stop = AtomicBool::new(false);
    // (Stopped as soon as it starts on its file: progress is said at most
    // every 50 ms, and 4 MB is made faster than that.)
    let mut progress = |p: &Progress| {
        if !p.item.is_empty() {
            stop.store(true, std::sync::atomic::Ordering::Relaxed);
        }
    };
    let out = d.join("big.tar.gz");
    let r = compress(std::slice::from_ref(&big), Format::TarGz, &out, None, &Control::new(&stop, &mut progress));
    assert!(matches!(r, Err(Error::Cancelled)), "{r:?}");
    assert!(!out.exists());
    assert_eq!(fs::read_dir(d).unwrap().count(), 1, "no half-made archive left");
}

#[test]
fn safe_paths() {
    assert_eq!(safe_path("a/b/c.txt"), Some(PathBuf::from("a/b/c.txt")));
    assert_eq!(safe_path("./a//b"), Some(PathBuf::from("a/b")));
    assert_eq!(safe_path("a\\b.txt"), Some(PathBuf::from("a/b.txt")));
    for bad in ["../x", "a/../../x", "/etc/passwd", "C:/x", "", ".", "a\0b"] {
        assert_eq!(safe_path(bad), None, "{bad:?}");
    }
    assert_eq!(Format::of_word("tar.gz"), Some(Format::TarGz));
}

#[test]
fn rar_is_read() {
    let data = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/data");
    let scratch = crate::test_dir::new("rar-");
    let d = scratch.path();
    let (stop, mut said) = quiet();
    for name in ["solid.rar", "unicode.rar", "crypted.rar"] {
        let rar = data.join(name);
        assert_eq!(kind(&rar), Some(Kind::Rar), "{name}");
        let pw = (name == "crypted.rar").then_some("unrar");
        if pw.is_some() {
            let into = d.join("nopw");
            fs::create_dir_all(&into).unwrap();
            let r = extract(&rar, &into, None, &Control::new(&stop, &mut said));
            assert!(matches!(r, Err(Error::Password(false))), "{name}: {r:?}");
            let r = extract(&rar, &into, Some("wrong"), &Control::new(&stop, &mut said));
            assert!(matches!(r, Err(Error::Password(true))), "{name}: {r:?}");
            // (No password has a NUL in it: the unpacker's wrapper panics on one.)
            let r = extract(&rar, &into, Some("un\0rar"), &Control::new(&stop, &mut said));
            assert!(matches!(r, Err(Error::Password(true))), "{name}: {r:?}");
            assert_eq!(fs::read_dir(&into).unwrap().count(), 0, "nothing is left of an extraction that failed");
        }
        let entries = list(&rar, pw, &stop).unwrap();
        assert!(!entries.is_empty(), "{name}");
        let into = d.join(name.replace('.', "-"));
        fs::create_dir_all(&into).unwrap();
        let made = extract(&rar, &into, pw, &Control::new(&stop, &mut said)).unwrap_or_else(|e| panic!("{name}: {e}"));
        assert!(!made.is_empty(), "{name}");
        for e in entries.iter().filter(|e| e.kind == EntryKind::File) {
            let at = if made[0].is_dir() && made[0].file_name() != e.path.as_ref().unwrap().components().next().map(|c| c.as_os_str()) {
                made[0].join(e.path.as_ref().unwrap())
            } else {
                into.join(e.path.as_ref().unwrap())
            };
            assert_eq!(fs::metadata(&at).map(|m| m.len()).unwrap_or(u64::MAX), e.size, "{name}: {}", e.name);
        }
    }
}

#[test]
fn some_of_it_comes_out() {
    let scratch = crate::test_dir::new("some-");
    let d = scratch.path();
    let src = d.join("src");
    fs::create_dir_all(&src).unwrap();
    let sources = tree(&src);
    let (stop, mut said) = quiet();
    for format in [Format::Zip, Format::TarGz, Format::SevenZip] {
        let out = d.join(format!("a{}", format.extension()));
        compress(&sources, format, &out, None, &Control::new(&stop, &mut said)).unwrap();
        let into = d.join(format!("some{}", format.extension().replace('.', "-")));
        fs::create_dir_all(&into).unwrap();
        // From inside "photos": its "sub" folder and a.jpg, as they are there.
        let made = extract_some(&out, &["photos/sub".into(), "photos/a.jpg".into()], "photos", &into, None, &Control::new(&stop, &mut said)).unwrap();
        let mut names: Vec<String> = made.iter().map(|p| p.file_name().unwrap().to_string_lossy().into_owned()).collect();
        names.sort();
        assert_eq!(names, ["a.jpg", "sub"], "{format:?}");
        assert_eq!(fs::read_to_string(into.join("sub/b.txt")).unwrap(), "hello", "{format:?}");
        assert!(!into.join("notes.txt").exists() && !into.join("run.sh").exists(), "{format:?}: only what was asked for");
    }
}

/// Whether something, a dangling link too, is at `path`.
fn there(path: &Path) -> bool {
    path.symlink_metadata().is_ok()
}

#[test]
fn a_link_is_followed_through_the_other_links_before_it_is_made() {
    let scratch = crate::test_dir::new("chain-");
    let d = scratch.path();
    let into = d.join("deep/into");
    fs::create_dir_all(&into).unwrap();
    fs::write(into.join("outside.txt"), "beside the archive").unwrap();
    let t = d.join("chain.tar");
    fs::write(
        &t,
        raw_tar(&[
            ("top/dir/in.txt", b'0', "", b"in"),
            ("top/alias", b'2', "dir", b""),
            ("top/via", b'2', "alias/in.txt", b""),
            // The folder everything comes out in, then two folders above it.
            ("top/root", b'2', "..", b""),
            ("top/above", b'2', "root/top/root/../..", b""),
            ("top/beside", b'2', "../outside.txt", b""),
            ("top/loop", b'2', "loop", b""),
            // By the folder's own name, which is another's when this one lands as "top 2".
            ("top/twin", b'2', "../top/dir/in.txt", b""),
        ]),
    )
    .unwrap();
    let (stop, mut said) = quiet();
    assert_eq!(extract(&t, &into, None, &Control::new(&stop, &mut said)).unwrap(), vec![into.join("top")]);
    assert_eq!(fs::read_to_string(into.join("top/via")).unwrap(), "in", "a link through a link that stays inside is kept");
    let made: Vec<&str> = ["root", "above", "beside", "loop", "twin"].into_iter().filter(|name| there(&into.join("top").join(name))).collect();
    assert!(made.is_empty(), "links that end outside what came out: {made:?}");

    // Several things at the top come out in one folder, and a link from one to another holds.
    let t = d.join("pair.tar");
    fs::write(&t, raw_tar(&[("a/x", b'2', "../b/y", b""), ("b/y", b'0', "", b"y"), ("latest", b'2', "b/y", b"")])).unwrap();
    let made = extract(&t, &into, None, &Control::new(&stop, &mut said)).unwrap();
    assert_eq!(made, vec![into.join("pair")]);
    assert_eq!((fs::read_to_string(made[0].join("a/x")).unwrap(), fs::read_to_string(made[0].join("latest")).unwrap()), ("y".into(), "y".into()));

    // A link is judged against the links that are made. `s` is a real
    // folder once a file goes in it, so a link in it is made. The first
    // link of a name is the only one of that name: `dup` is a loop, so
    // no `dup` is made, nor `ref`, which was followed into the loop.
    let t = d.join("placed.tar");
    let entries = [
        ("placed/dir/in.txt", b'0', "", &b"in"[..]),
        ("placed/s", b'2', "dir", b""),
        ("placed/s/x.txt", b'0', "", b"x"),
        ("placed/s/another", b'2', "x.txt", b""),
        ("placed/dup", b'2', "dup", b""),
        ("placed/dup", b'2', "dir/in.txt", b""),
        ("placed/ref", b'2', "dup", b""),
    ];
    fs::write(&t, raw_tar(&entries)).unwrap();
    assert_eq!(extract(&t, &into, None, &Control::new(&stop, &mut said)).unwrap(), vec![into.join("placed")]);
    assert_eq!(fs::read_to_string(into.join("placed/s/another")).unwrap(), "x");
    assert!(!there(&into.join("placed/dup")) && !there(&into.join("placed/ref")));

    // A link whose own path goes through another link is left out, and the rest comes out.
    let t = d.join("under.tar");
    fs::write(&t, raw_tar(&[("under/dir/in.txt", b'0', "", b"in"), ("under/alias", b'2', "dir", b""), ("under/alias/more", b'2', "in.txt", b"")])).unwrap();
    assert_eq!(extract(&t, &into, None, &Control::new(&stop, &mut said)).unwrap(), vec![into.join("under")]);
    assert_eq!(fs::read_link(into.join("under/alias")).unwrap(), Path::new("dir"));
    assert!(!there(&into.join("under/dir/more")));
}

#[test]
fn an_extraction_is_private_and_lands_only_in_the_folder_it_began_in() {
    let scratch = crate::test_dir::new("extract-moved-");
    let d = scratch.path();
    let (into, moved) = (d.join("into"), d.join("moved"));
    fs::create_dir(&into).unwrap();
    let t = d.join("a.tar");
    fs::write(&t, raw_tar(&[("top/one.txt", b'0', "", b"one"), ("top/two.txt", b'0', "", b"two")])).unwrap();
    let stop = AtomicBool::new(false);
    let mut modes = Vec::new();
    let mut progress = |p: &Progress| {
        if p.item == "top/two.txt" && !moved.exists() {
            modes = fs::read_dir(&into).unwrap().map(|e| e.unwrap().metadata().unwrap().mode() & 0o777).collect();
            fs::rename(&into, &moved).unwrap();
            fs::create_dir(&into).unwrap();
        }
    };
    let result = extract(&t, &into, None, &Control::new(&stop, &mut progress));
    let left = |dir: &Path| fs::read_dir(dir).unwrap().count();
    assert_eq!((matches!(&result, Err(Error::Io(_))), left(&moved), left(&into)), (true, 0, 0), "{result:?}");
    assert_eq!(modes, [0o700], "all that is in the folder meanwhile is the extraction's own, closed to others");
}

#[test]
fn a_late_placement_failure_reports_the_actual_name_for_undo() {
    let scratch = crate::test_dir::new("extract-partial-");
    let into = scratch.path().join("output");
    fs::create_dir(&into).unwrap();
    let (stop, mut said) = quiet();
    let long = "z".repeat(255);
    fs::write(into.join("a.txt"), "earlier").unwrap();
    fs::write(into.join(&long), "keep").unwrap();
    let src = scratch.path().join("source");
    fs::create_dir(&src).unwrap();
    fs::write(src.join("a.txt"), "new").unwrap();
    fs::write(src.join(&long), "too long once numbered").unwrap();
    let zip = scratch.path().join("both.zip");
    compress(&[src.join("a.txt"), src.join(&long)], Format::Zip, &zip, None, &Control::new(&stop, &mut said)).unwrap();
    let mut published = Vec::new();
    let mut record = |p: &Path, m: Metadata| published.push((p.to_owned(), m.ino()));
    let result = extract_some(&zip, &["a.txt".into(), long.clone()], "", &into, None, &Control::new(&stop, &mut said).on_published(&mut record));
    let Err(Error::Partial { made, .. }) = result else { panic!("{result:?}") };
    assert_eq!(made, [into.join("a 2.txt")]);
    assert_eq!(published, [(made[0].clone(), made[0].symlink_metadata().unwrap().ino())]);
    assert_eq!(fs::read(&made[0]).unwrap(), b"new");
    assert_eq!(fs::read(into.join("a.txt")).unwrap(), b"earlier");
    assert_eq!(fs::read(into.join(long)).unwrap(), b"keep");
}

#[test]
fn replacing_an_item_during_extraction_never_gives_undo_the_replacement() {
    let scratch = crate::test_dir::new("extract-undo-");
    let root = scratch.path();
    let tar = root.join("two.tar");
    fs::write(&tar, raw_tar(&[("a/item", b'0', "", b"first"), ("b", b'0', "", b"second")])).unwrap();
    let saved = root.join("saved");
    let mut published = Vec::new();
    let mut record = |path: &Path, item: Metadata| {
        let stamp = |m: &Metadata| (m.dev(), m.ino(), m.ctime(), m.ctime_nsec());
        assert_eq!(stamp(&item), stamp(&path.symlink_metadata().unwrap()));
        if path == root.join("a") {
            // Between the two placements someone keeps the first folder
            // elsewhere and saves files at both original names.
            fs::rename(path, &saved).unwrap();
            fs::write(path, "replacement").unwrap();
            fs::write(root.join("b"), "theirs").unwrap();
        }
        published.push((path.to_owned(), item.ino()));
    };
    let (stop, mut said) = quiet();
    let made = extract_some(&tar, &["a".into(), "b".into()], "", root, None, &Control::new(&stop, &mut said).on_published(&mut record)).unwrap();
    assert_eq!(made, [root.join("a"), root.join("b 2")]);
    assert_eq!(published, [(made[0].clone(), saved.symlink_metadata().unwrap().ino()), (made[1].clone(), made[1].symlink_metadata().unwrap().ino())]);
    assert_eq!(fs::read(saved.join("item")).unwrap(), b"first");
    assert_eq!(fs::read(&made[0]).unwrap(), b"replacement");
    assert_eq!(fs::read(root.join("b")).unwrap(), b"theirs");
    assert_eq!(fs::read(&made[1]).unwrap(), b"second");
}

#[test]
fn a_destination_swapped_between_placements_keeps_what_landed_and_is_not_named() {
    let scratch = crate::test_dir::new("extract-swapped-");
    let d = scratch.path();
    let (into, moved) = (d.join("into"), d.join("moved"));
    fs::create_dir(&into).unwrap();
    let t = d.join("two.tar");
    fs::write(&t, raw_tar(&[("a/one.txt", b'0', "", b"one"), ("b/two.txt", b'0', "", b"two")])).unwrap();
    let (stop, mut said) = quiet();
    SWAPPED_WHILE_PLACING.set(Some((into.clone(), moved.clone(), 0)));
    let result = extract_some(&t, &["a".into(), "b".into()], "", &into, None, &Control::new(&stop, &mut said));
    SWAPPED_WHILE_PLACING.set(None);
    assert_eq!((matches!(&result, Err(Error::Io(_))), fs::read_dir(&into).unwrap().count()), (true, 0), "{result:?}");
    // What landed first stays, with what was saved in it since: it is
    // no longer the extraction's to take back. `b` never landed.
    let landed: Vec<_> = fs::read_dir(&moved).unwrap().map(|e| e.unwrap().file_name()).collect();
    assert_eq!(landed, ["a"]);
    let kept = |name: &str| fs::read_to_string(moved.join(name)).unwrap();
    assert_eq!((kept("a/one.txt"), kept("a/saved.txt")), ("one".to_owned(), "saved".to_owned()));
}

#[test]
fn an_archive_named_without_a_folder_comes_out_in_the_working_folder() {
    // The empty path is what `Path::parent` gives for "photos.zip". The
    // test runs again as a child whose working folder is the test's
    // own, and extracts only there.
    const HERE: &str = "OLO_ARCHIVE_EXTRACT_HERE";
    if let Some(here) = std::env::var_os(HERE) {
        assert_eq!(std::env::current_dir().unwrap(), Path::new(&here));
        let (stop, mut said) = quiet();
        let made = extract(Path::new("one.tar"), Path::new(""), None, &Control::new(&stop, &mut said)).unwrap();
        assert_eq!(made, vec![PathBuf::from("here.txt")]);
        return;
    }
    let scratch = crate::test_dir::new("extract-here-");
    let d = scratch.path().canonicalize().unwrap();
    fs::write(d.join("one.tar"), raw_tar(&[("here.txt", b'0', "", b"here")])).unwrap();
    let child = std::process::Command::new(std::env::current_exe().unwrap()).args(["--exact", std::thread::current().name().unwrap(), "--nocapture"]).env(HERE, &d).current_dir(&d).status().unwrap();
    assert!(child.success());
    assert_eq!(fs::read_to_string(d.join("here.txt")).unwrap(), "here");
}

#[test]
fn a_zip_link_target_is_kept_as_bytes_or_left_out() {
    use std::os::unix::ffi::OsStrExt as _;
    let scratch = crate::test_dir::new("zip-links-");
    let d = scratch.path();
    let z = d.join("links.zip");
    let mut w = zip::ZipWriter::new(fs::File::create(&z).unwrap());
    let o = zip::write::SimpleFileOptions::default();
    w.start_file("top/ok.txt", o).unwrap();
    w.write_all(b"ok").unwrap();
    w.add_symlink("top/long", "a/".repeat(1 << 19), o).unwrap();
    w.add_symlink("top/raw", "cafX", o).unwrap();
    w.finish().unwrap();
    // The last link's target, with a byte that isn't UTF-8, and its checksum.
    let crc = |bytes: &[u8]| {
        let mut crc = flate2::Crc::new();
        crc.update(bytes);
        crc.sum().to_le_bytes()
    };
    let mut bytes = fs::read(&z).unwrap();
    let mut swapped = 0;
    for (from, to) in [(&b"cafX"[..], &b"caf\xe9"[..]), (&crc(b"cafX"), &crc(b"caf\xe9"))] {
        for at in 0..bytes.len() - 3 {
            if bytes[at..at + 4] == *from {
                bytes[at..at + 4].copy_from_slice(to);
                swapped += 1;
            }
        }
    }
    assert_eq!(swapped, 3, "the target once, its checksum in both headers");
    fs::write(&z, bytes).unwrap();
    let (stop, mut said) = quiet();
    let made = extract(&z, d, None, &Control::new(&stop, &mut said)).unwrap();
    assert_eq!(made, vec![d.join("top")]);
    assert_eq!(fs::read_to_string(d.join("top/ok.txt")).unwrap(), "ok");
    assert!(!there(&d.join("top/long")), "a target too long for a link is left out");
    assert_eq!(fs::read_link(d.join("top/raw")).unwrap().as_os_str().as_bytes(), b"caf\xe9");
}

#[test]
fn a_cpio_link_too_long_to_make_is_left_out() {
    let scratch = crate::test_dir::new("cpio-link-");
    let d = scratch.path();
    let cp = d.join("root.cpio");
    fs::write(&cp, newc(&[("top", 0o040755, b""), ("top/long", 0o120777, &[b'a'; 5000]), ("top/after.txt", 0o100644, b"after")])).unwrap();
    let (stop, mut said) = quiet();
    assert_eq!(extract(&cp, d, None, &Control::new(&stop, &mut said)).unwrap(), vec![d.join("top")]);
    assert_eq!(fs::read_to_string(d.join("top/after.txt")).unwrap(), "after");
    assert!(!there(&d.join("top/long")));
}

/// An entry of a RAR 5 archive: its name, Unix mode, stored data and
/// redirection (1 a symbolic link, 2 a Windows one, 4 a hard link, 5 a
/// file copy) to a target.
type Rar5Entry<'a> = (&'a str, u32, &'a [u8], Option<(u8, &'a str)>);

/// A RAR 5 archive of `entries`, written by hand.
fn rar5(entries: &[Rar5Entry]) -> Vec<u8> {
    fn vint(mut n: u64, out: &mut Vec<u8>) {
        while n >= 0x80 {
            out.push(n as u8 | 0x80);
            n >>= 7;
        }
        out.push(n as u8);
    }
    fn block(body: &[u8], data: &[u8], out: &mut Vec<u8>) {
        let mut sized = Vec::new();
        vint(body.len() as u64, &mut sized);
        sized.extend(body);
        let mut crc = flate2::Crc::new();
        crc.update(&sized);
        out.extend(crc.sum().to_le_bytes());
        out.extend(sized);
        out.extend(data);
    }
    let mut out = b"Rar!\x1a\x07\x01\x00".to_vec();
    block(&[1, 0, 0], &[], &mut out);
    for (name, mode, data, redirect) in entries {
        let mut extra = Vec::new();
        if let Some((kind, target)) = redirect {
            let mut record = vec![5, *kind, 0];
            vint(target.len() as u64, &mut record);
            record.extend(target.as_bytes());
            vint(record.len() as u64, &mut extra);
            extra.extend(record);
        }
        // The block's type and flags, the sizes of what follows it, then the file's own fields.
        let mut body = vec![2];
        vint(u64::from(!extra.is_empty()) | (2 * u64::from(!data.is_empty())), &mut body);
        for size in [extra.len(), data.len()].into_iter().filter(|size| *size > 0) {
            vint(size as u64, &mut body);
        }
        let folder = u64::from(mode & 0o170000 == 0o040000);
        for field in [folder, data.len() as u64, u64::from(*mode), 0, 1, name.len() as u64] {
            vint(field, &mut body);
        }
        body.extend(name.as_bytes());
        body.extend(extra);
        block(&body, data, &mut out);
    }
    block(&[5, 0, 0], &[], &mut out);
    out
}

/// A RAR 4 archive written by hand: a stored file, and a Unix symbolic
/// link to it, whose target is the entry's data.
fn rar4_with_a_link() -> Vec<u8> {
    fn header(bytes: &[u8], out: &mut Vec<u8>) {
        let mut crc = flate2::Crc::new();
        crc.update(bytes);
        out.extend((crc.sum() as u16).to_le_bytes());
        out.extend(bytes);
    }
    let mut out = b"Rar!\x1a\x07\x00".to_vec();
    header(&[0x73, 0, 0, 13, 0, 0, 0, 0, 0, 0, 0], &mut out);
    for (name, mode, data) in [("f", 0x81a4u32, &b"data"[..]), ("l", 0xa1ff, b"f")] {
        let mut crc = flate2::Crc::new();
        crc.update(data);
        let size = (data.len() as u32).to_le_bytes();
        let mut h = vec![0x74, 0x00, 0x80, 32 + name.len() as u8, 0];
        h.extend([size, size].concat());
        h.push(3);
        h.extend(crc.sum().to_le_bytes());
        h.extend([0, 0, 0, 0, 20, 0x30, name.len() as u8, 0]);
        h.extend(mode.to_le_bytes());
        h.extend(name.as_bytes());
        header(&h, &mut out);
        out.extend(data);
    }
    out
}

#[test]
fn a_rar_file_comes_out_without_special_bits() {
    let scratch = crate::test_dir::new("rar-bits-");
    let d = scratch.path();
    let rar = d.join("tool.rar");
    fs::write(&rar, rar5(&[("tool", 0o106755, b"#!", None)])).unwrap();
    let (stop, mut said) = quiet();
    assert_eq!(extract(&rar, d, None, &Control::new(&stop, &mut said)).unwrap(), vec![d.join("tool")]);
    assert_eq!(fs::read(d.join("tool")).unwrap(), b"#!");
    assert_eq!(d.join("tool").metadata().unwrap().mode() & 0o7777, 0o755);
}

#[test]
fn rar_links_are_made_last_and_by_the_same_rule() {
    let scratch = crate::test_dir::new("rar-links-");
    let d = scratch.path();
    let rar = d.join("links.rar");
    let link = |name, target| (name, 0o120777, &b""[..], Some((1, target)));
    fs::write(
        &rar,
        rar5(&[
            ("top/tool", 0o100644, b"tool", None),
            ("top/sub/deep", 0o100644, b"deep", None),
            ("top/in", 0o120777, b"", Some((1, "tool"))),
            // A link as Windows names it.
            ("top/win", 0o100644, b"", Some((2, "sub\\deep"))),
            link("top/root", ".."),
            link("top/up", "../../x"),
            // A link, then a file through it: the file goes in a real folder.
            link("top/s", "."),
            ("top/s/x.txt", 0o100644, b"x", None),
        ]),
    )
    .unwrap();
    let (stop, mut said) = quiet();
    assert_eq!(extract(&rar, d, None, &Control::new(&stop, &mut said)).unwrap(), vec![d.join("top")]);
    assert_eq!(fs::read_to_string(d.join("top/in")).unwrap(), "tool");
    assert_eq!(fs::read_link(d.join("top/win")).unwrap(), Path::new("sub/deep"));
    assert!(!there(&d.join("top/root")) && !there(&d.join("top/up")));
    assert!(d.join("top/s").symlink_metadata().unwrap().is_dir());
    assert_eq!(fs::read_to_string(d.join("top/s/x.txt")).unwrap(), "x");
    assert!(!there(&d.join("top/x.txt")));

    // RAR 4 keeps a link's target in its data, where the header pass can't see it.
    let rar = d.join("old.rar");
    fs::write(&rar, rar4_with_a_link()).unwrap();
    let made = extract(&rar, d, None, &Control::new(&stop, &mut said)).unwrap();
    assert_eq!(fs::read_to_string(made[0].join("f")).unwrap_or_else(|_| fs::read_to_string(&made[0]).unwrap()), "data");
    assert!(!there(&d.join("l")) && !there(&made[0].join("l")));
}

/// A RAR 5 archive of a file, a copy of it, a hard link to it, and
/// another copy in a folder, then `more`.
fn same_rar(more: &[Rar5Entry]) -> Vec<u8> {
    let entry = |name, kind, target| (name, 0o100644, &b""[..], Some((kind, target)));
    let same: [Rar5Entry; 4] = [("top/a.txt", 0o100640, b"same", None), entry("top/copy.txt", 5, "top/a.txt"), entry("top/hard.txt", 4, "top/a.txt"), entry("top/sub/far.txt", 5, "top/a.txt")];
    rar5(&[&same, more].concat())
}

#[test]
fn a_rar_copy_or_hard_link_of_a_copy_is_refused_however_it_is_taken_out() {
    let scratch = crate::test_dir::new("rar-twice-");
    let d = scratch.path();
    let (stop, mut said) = quiet();
    let rar = d.join("twice.rar");
    let into = d.join("into");
    fs::create_dir(&into).unwrap();
    // A copy stands for a file with its bytes in the archive, never for another copy.
    for kind in [5, 4] {
        fs::write(&rar, same_rar(&[("top/again.txt", 0o100644, b"", Some((kind, "top/copy.txt")))])).unwrap();
        let whole = extract(&rar, &into, None, &Control::new(&stop, &mut said));
        let alone = extract_some(&rar, &["top/again.txt".into()], "top", &into, None, &Control::new(&stop, &mut said));
        for r in [whole, alone] {
            assert!(matches!(&r, Err(Error::Bad(why)) if why.contains("top/again.txt refers to top/copy.txt")), "{kind}: {r:?}");
        }
        assert_eq!(fs::read_dir(&into).unwrap().count(), 0, "{kind}");
    }
}

#[test]
fn a_rar_copy_or_hard_link_is_of_a_file_in_its_archive() {
    let scratch = crate::test_dir::new("rar-copies-");
    let d = scratch.path();
    let stop = AtomicBool::new(false);
    let rar = d.join("same.rar");
    fs::write(&rar, same_rar(&[])).unwrap();
    let listed: Vec<(String, EntryKind, u64)> = list(&rar, None, &stop).unwrap().into_iter().map(|e| (e.name, e.kind, e.size)).collect();
    let file = |name: &str, size| (name.to_owned(), EntryKind::File, size);
    assert_eq!(listed, [file("top/a.txt", 4), file("top/copy.txt", 0), file("top/hard.txt", 0), file("top/sub/far.txt", 0)]);
    // The bytes written, and the bytes there were to write: the file and its two copies.
    let mut last = (0, 0);
    let mut progress = |p: &Progress| last = (p.done, p.total);
    assert_eq!(extract(&rar, d, None, &Control::new(&stop, &mut progress)).unwrap(), vec![d.join("top")]);
    assert_eq!(last, (12, 12));
    let ino = |name: &str| d.join("top").join(name).metadata().unwrap().ino();
    assert_eq!(fs::read_to_string(d.join("top/copy.txt")).unwrap(), "same");
    assert_eq!(fs::read_to_string(d.join("top/hard.txt")).unwrap(), "same");
    assert_eq!((ino("copy.txt") == ino("a.txt"), ino("hard.txt") == ino("a.txt")), (false, true), "a copy is a file of its own, a hard link is the same file");
}

#[test]
fn a_rar_copy_or_hard_link_taken_out_alone_has_its_sources_bytes() {
    let scratch = crate::test_dir::new("rar-alone-");
    let d = scratch.path();
    let (stop, mut said) = quiet();
    let rar = d.join("same.rar");
    fs::write(&rar, same_rar(&[])).unwrap();
    // (The file each stands for stays in the archive.)
    for (name, made) in [("top/copy.txt", "copy.txt"), ("top/hard.txt", "hard.txt"), ("top/sub", "sub/far.txt")] {
        let into = d.join(made.replace('/', "-"));
        fs::create_dir(&into).unwrap();
        let top = into.join(made.split('/').next().unwrap());
        assert_eq!(extract_some(&rar, &[name.into()], "top", &into, None, &Control::new(&stop, &mut said)).unwrap(), vec![top.clone()], "{name}");
        assert_eq!(fs::read_to_string(into.join(made)).unwrap(), "same", "{name}");
        assert_eq!(fs::read_dir(&into).unwrap().map(|e| e.unwrap().path()).collect::<Vec<_>>(), [top], "{name}");
    }
}

#[test]
fn a_rar_entry_never_copies_or_links_a_file_outside_its_archive() {
    let scratch = crate::test_dir::new("rar-reach-");
    let d = scratch.path();
    let (stop, mut said) = quiet();
    let entry = |name, kind, target| (name, 0o100644, &b""[..], Some((kind, target)));
    // The tests run in the crate's folder, which has a Cargo.toml.
    assert!(Path::new("Cargo.toml").is_file());
    let rar = d.join("reach.rar");
    for (kind, target) in [(5, "Cargo.toml"), (5, "../../Cargo.toml"), (4, "Cargo.toml")] {
        fs::write(&rar, rar5(&[("out/kept.txt", 0o100644, b"kept", None), entry("out/reached", kind, target)])).unwrap();
        let r = extract(&rar, d, None, &Control::new(&stop, &mut said));
        assert!(matches!(&r, Err(Error::Bad(why)) if why.contains("out/reached refers to")), "{kind} {target}: {r:?}");
        let left: Vec<_> = fs::read_dir(d).unwrap().map(|e| e.unwrap().file_name()).collect();
        assert_eq!(left, ["reach.rar"], "{kind} {target}: nothing is copied or linked from outside the archive");
    }
}
