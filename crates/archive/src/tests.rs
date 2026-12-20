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
    static REPLACEMENT: std::cell::RefCell<Option<PathBuf>> = const { std::cell::RefCell::new(None) };
    static UNREADABLE_ENTRIES: std::cell::RefCell<Option<PathBuf>> = const { std::cell::RefCell::new(None) };
}

pub(super) fn walk_entries(path: &Path, entries: fs::ReadDir) -> impl Iterator<Item = io::Result<fs::DirEntry>> {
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
    let result = compress(&[file], Format::Zip, &output, None, &Control::new(&stop, &mut progress));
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
    compress(&[d.join("report.pdf")], Format::Zip, &out, None, &Control::new(&stop, &mut said)).unwrap();
    // report.pdf is there already: the one coming out is "report 2.pdf".
    let made = extract(&out, d, None, &Control::new(&stop, &mut said)).unwrap();
    assert_eq!(made, vec![d.join("report 2.pdf")]);
    assert_eq!(unique(&d.join("report.pdf.zip")), d.join("report.pdf 2.zip"));
    assert_eq!(base_name(Path::new("photos.tar.gz"), Kind::Tar(Codec::Gzip)), "photos");
    assert_eq!(base_name(Path::new("x.TGZ"), Kind::Tar(Codec::Gzip)), "x");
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
    let mut c = Vec::new();
    let mut add = |name: &str, mode: u32, data: &[u8]| {
        let ns = name.len() + 1;
        c.extend_from_slice(
            format!("070701{:08x}{:08x}{:08x}{:08x}{:08x}{:08x}{:08x}{:08x}{:08x}{:08x}{:08x}{:08x}{:08x}", 1, mode, 0, 0, 1, 1_600_000_000u32, data.len(), 0, 0, 0, 0, ns, 0).as_bytes(),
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
    };
    add("init", 0o040755, b"");
    add("init/hello", 0o100644, b"hi there");
    add("init/link", 0o120777, b"hello");
    add("TRAILER!!!", 0, b"");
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
            assert!(matches!(r, Err(Error::Password(_))), "{name}: {r:?}");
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
