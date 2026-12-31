//! Folders and archives: what is inside, read natively (zip, tar with
//! gzip/xz/bzip2/zstd, 7-Zip).

use std::{
    io::Read,
    path::Path,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};

use super::load::{Body, Update, counted, open_regular_file};
use olo_kit_base::{files as fs, tr, words};

/// List at most this many items (the count still covers everything).
const MAX_ITEMS: usize = 5000;

#[derive(Debug, Clone)]
pub struct Item {
    pub name: String,
    pub is_dir: bool,
    pub size: u64,
    pub mode: u32,
}

pub fn folder(path: &Path, cancel: &Arc<AtomicBool>) -> Result<Body, String> {
    use std::os::unix::fs::PermissionsExt as _;

    let mut items = Vec::new();
    let mut total = 0;
    // (A folder that fails partway is said so, not shown cut short.)
    for e in std::fs::read_dir(path).map_err(|e| e.to_string())? {
        if cancel.load(Ordering::Relaxed) {
            break;
        }
        let e = e.map_err(|e| e.to_string())?;
        let name = e.file_name().to_string_lossy().into_owned();
        if name.starts_with('.') {
            continue;
        }
        total += 1;
        if items.len() < MAX_ITEMS {
            let lmeta = e.metadata().ok();
            let target_meta = if lmeta.as_ref().is_some_and(|m| m.file_type().is_symlink()) { std::fs::metadata(e.path()).ok() } else { lmeta };
            let is_dir = target_meta.as_ref().is_some_and(|m| m.is_dir());
            let mode = target_meta.as_ref().map_or(if is_dir { 0o755 } else { 0o644 }, |m| m.permissions().mode());
            items.push(Item { name, is_dir, size: target_meta.filter(|m| !m.is_dir()).map_or(0, |m| m.len()), mode });
        }
    }
    sort(&mut items);
    Ok(Body::Listing { items, note: folder_note(total) })
}

/// The footer counts every visible item, including those past the
/// preview limit, in a local folder or on a host.
pub fn folder_note(total: usize) -> String {
    let count = words::grouped_count(total as u64, "1 item", "{n} items");
    counted(fs::Kind::Folder.display_name(), &count)
}

fn sort(items: &mut [Item]) {
    items.sort_by_cached_key(|a| (!a.is_dir, a.name.to_lowercase()));
}

fn archive_name(kind: olo_archive::Kind) -> String {
    use olo_archive::{Codec, Kind};
    let (name, compression) = match kind {
        Kind::Zip => return tr!("{} archive", "Zip"),
        Kind::SevenZip => return tr!("{} archive", "7-Zip"),
        Kind::Rar => return tr!("{} archive", "RAR"),
        Kind::Iso => return tr!("Disc image").to_owned(),
        Kind::Tar(codec) => (tr!("{} archive", "Tar"), codec),
        Kind::Cpio(codec) => (tr!("{} archive", "cpio"), codec),
        Kind::Single(codec) => (tr!("Compressed file").to_owned(), codec),
    };
    let codec = match compression {
        Codec::None => return name,
        Codec::Gzip => "gzip",
        Codec::Bzip2 => "bzip2",
        Codec::Xz => "xz",
        Codec::Zstd => "zstd",
    };
    tr!("{} ({})", name, codec)
}

/// What's in an archive (`olo_archive`: zip, tar in its compressions,
/// 7-Zip, RAR, disc images, cpio), or what a single compressed file holds.
pub fn archive(path: &Path, name: &str, cancel: &Arc<AtomicBool>) -> Result<Update, String> {
    let _ = name;
    let unsupported = || Ok(Update::Body(Body::Card { note: tr!("Archive (no preview for this format)").into() }));
    let Ok((file, _)) = open_regular_file(path) else { return unsupported() };
    let Some(kind) = olo_archive::kind_of_file(&file, path) else {
        return unsupported();
    };
    let mut items: Vec<Item> = if let olo_archive::Kind::Single(codec) = kind {
        // One file: say what it unpacks to, and how big (counting as we go).
        // One that can't be unpacked to its end (cut short, damaged) can't
        // be read: its size so far isn't what it unpacks to.
        let unreadable = |e: std::io::Error| tr!("This archive can’t be read ({}).", e);
        let mut r = codec.reader(file).map_err(unreadable)?;
        let mut size = 0u64;
        let mut buf = vec![0u8; 1 << 16];
        while !cancel.load(Ordering::Relaxed) {
            match r.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => size += n as u64,
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
                Err(e) => return Err(unreadable(e)),
            }
        }
        vec![Item { name: olo_archive::base_name(path, kind), is_dir: false, size, mode: 0o644 }]
    } else {
        match olo_archive::list_file(&file, path, kind, None, cancel) {
            Ok(entries) => entries
                .into_iter()
                .map(|e| {
                    let is_dir = e.kind == olo_archive::EntryKind::Dir;
                    let mode = e.mode.unwrap_or(if is_dir { 0o755 } else { 0o644 });
                    Item { name: e.name.trim_end_matches('/').to_owned(), is_dir, size: e.size, mode }
                })
                .filter(|i| !i.name.is_empty() && i.name != ".")
                .collect(),
            Err(olo_archive::Error::Password(_)) => return Ok(Update::Body(Body::Card { note: tr!("{}, protected by a password", archive_name(kind)) })),
            Err(olo_archive::Error::Cancelled) => Vec::new(),
            Err(olo_archive::Error::Unsupported(_)) if kind == olo_archive::Kind::Rar => return unsupported(),
            Err(e) => return Err(tr!("This archive can’t be read ({}).", e)),
        }
    };
    // (Every entry's size, also of those past the rows shown, added so
    // that a header claiming any size can't overflow the sum.)
    let total = items.len();
    let unpacked = items.iter().fold(0u64, |sum, i| sum.saturating_add(i.size));
    sort(&mut items);
    items.truncate(MAX_ITEMS);
    let count = words::grouped_count(total as u64, "1 item", "{n} items");
    let note = counted(&counted(&archive_name(kind), &count), &tr!("{} unpacked", fs::format_size(unpacked)));
    Ok(Update::Body(Body::Listing { items, note }))
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;

    /// A RAR4 first volume with a one-byte piece of a split file.
    pub(crate) fn write_first_rar_volume(path: &Path) {
        let mut data = b"Rar!\x1a\x07\x00".to_vec();
        let mut header = |bytes: &[u8]| {
            let mut crc = flate2::Crc::new();
            crc.update(bytes);
            data.extend((crc.sum() as u16).to_le_bytes());
            data.extend(bytes);
        };
        // Main header: first of several volumes, with new-style part names.
        header(&[0x73, 0x11, 0x01, 13, 0, 0, 0, 0, 0, 0, 0]);
        // File header: one stored byte of a two-byte file, continuing in part 2.
        header(&[0x74, 0x02, 0x80, 33, 0, 1, 0, 0, 0, 2, 0, 0, 0, 3, 0, 0, 0, 0, 0, 0, 0, 0, 20, 0x30, 1, 0, 0xa4, 0x81, 0, 0, b'a']);
        data.push(b'a');
        std::fs::write(path, data).unwrap();
    }

    #[test]
    fn a_single_volume_rar_lists_through_an_open_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("packed.rar");
        std::fs::write(&path, include_bytes!("../../archive/tests/data/solid.rar")).unwrap();
        let (file, _) = open_regular_file(&path).unwrap();
        std::fs::remove_file(&path).unwrap();
        let kind = olo_archive::kind_of_file(&file, &path).unwrap();
        let entries = olo_archive::list_file(&file, &path, kind, None, &AtomicBool::new(false)).unwrap();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].name, ".gitignore");
    }

    #[test]
    fn zip_and_targz() {
        let scratch = tempfile::tempdir().unwrap();
        let dir = scratch.path();
        let zp = dir.join("a.zip");
        {
            let mut w = zip::ZipWriter::new(std::fs::File::create(&zp).unwrap());
            w.add_directory("docs/", zip::write::SimpleFileOptions::default()).unwrap();
            w.start_file("docs/readme.txt", zip::write::SimpleFileOptions::default()).unwrap();
            std::io::Write::write_all(&mut w, b"hello").unwrap();
            w.finish().unwrap();
        }
        let cancel = Arc::new(AtomicBool::new(false));
        let Ok(Update::Body(Body::Listing { items, note, .. })) = archive(&zp, "a.zip", &cancel) else { panic!() };
        assert!(note.contains("2 items"), "{note}");
        assert!(items[0].is_dir && items[1].name == "docs/readme.txt" && items[1].size == 5);

        let tp = dir.join("b.tar.gz");
        {
            let gz = flate2::write::GzEncoder::new(std::fs::File::create(&tp).unwrap(), flate2::Compression::fast());
            let mut t = tar::Builder::new(gz);
            let mut h = tar::Header::new_gnu();
            h.set_size(3);
            h.set_cksum();
            t.append_data(&mut h, "x.bin", &b"abc"[..]).unwrap();
            t.into_inner().unwrap().finish().unwrap();
        }
        let Ok(Update::Body(Body::Listing { items, note, .. })) = archive(&tp, "b.tar.gz", &cancel) else { panic!() };
        assert_eq!(items[0].name, "x.bin");
        assert!(note.starts_with("Tar archive (gzip)"), "{note}");
    }

    #[test]
    fn folder_follows_symlink_modes_and_preserves_exec_bits() {
        use std::os::unix::fs::PermissionsExt as _;

        let scratch = tempfile::tempdir().unwrap();
        let dir = scratch.path();

        let exec = dir.join("deploy.sh");
        std::fs::write(&exec, b"#!/bin/sh\n").unwrap();
        std::fs::set_permissions(&exec, std::fs::Permissions::from_mode(0o755)).unwrap();

        let plain = dir.join("notes.py");
        std::fs::write(&plain, b"print(1)\n").unwrap();
        std::fs::set_permissions(&plain, std::fs::Permissions::from_mode(0o644)).unwrap();

        std::os::unix::fs::symlink(&plain, dir.join("link_notes.py")).unwrap();
        std::os::unix::fs::symlink(dir.join("missing_target.sh"), dir.join("broken.sh")).unwrap();

        let cancel = Arc::new(AtomicBool::new(false));
        let Body::Listing { items, .. } = folder(dir, &cancel).unwrap() else { panic!() };
        let mode_of = |name: &str| items.iter().find(|i| i.name == name).unwrap().mode;
        assert_ne!(mode_of("deploy.sh") & 0o111, 0);
        assert_eq!(mode_of("link_notes.py") & 0o111, 0, "symlink to 0644 must not inherit 0777");
        assert_eq!(mode_of("broken.sh") & 0o111, 0, "broken symlink must fall back to non-exec 0644");
    }

    /// An archive's unpacked size counts every entry, also those past
    /// the rows shown.
    #[test]
    fn the_unpacked_size_counts_the_entries_not_shown() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("many.tar");
        let mut tar = tar::Builder::new(std::fs::File::create(&path).unwrap());
        let mut add = |name: &str, bytes: &[u8]| {
            let mut header = tar::Header::new_gnu();
            header.set_size(bytes.len() as u64);
            header.set_mode(0o644);
            header.set_cksum();
            tar.append_data(&mut header, name, bytes).unwrap();
        };
        for i in 0..MAX_ITEMS {
            add(&format!("f{i:05}"), b"x");
        }
        // (Last by name: not shown.)
        add("zzz-big", &vec![0; 1 << 20]);
        tar.into_inner().unwrap();
        let Ok(Update::Body(Body::Listing { items, note })) = archive(&path, "many.tar", &Arc::new(AtomicBool::new(false))) else { panic!("the archive wasn't listed") };
        assert_eq!(items.len(), MAX_ITEMS);
        assert!(items.iter().all(|i| i.name != "zzz-big"));
        let all = format!("{} items, {} unpacked", olo_kit_base::numbers::english_integer(MAX_ITEMS as u64 + 1), fs::format_size(MAX_ITEMS as u64 + (1 << 20)));
        assert!(note.ends_with(&all), "{note}");
    }

    /// A compressed file cut short can't be read. Its size so far was
    /// shown as what it unpacks to.
    #[test]
    fn a_compressed_file_cut_short_cant_be_read() {
        use std::io::Write as _;

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("notes.txt.gz");
        let text: Vec<u8> = (0..64u32 << 10).map(|i| b"abcdefghijklmnopqrstuvwxyz \n"[(i.wrapping_mul(2_654_435_761) >> 24) as usize % 28]).collect();
        let mut gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
        gz.write_all(&text).unwrap();
        let whole = gz.finish().unwrap();
        let cancel = Arc::new(AtomicBool::new(false));
        std::fs::write(&path, &whole).unwrap();
        let Ok(Update::Body(Body::Listing { items, .. })) = archive(&path, "notes.txt.gz", &cancel) else { panic!("the whole file wasn't listed") };
        assert_eq!(items.iter().map(|i| i.size).collect::<Vec<_>>(), [text.len() as u64]);
        std::fs::write(&path, &whole[..whole.len() - 16]).unwrap();
        match archive(&path, "notes.txt.gz", &cancel) {
            Err(why) => assert!(why.starts_with("This archive can’t be read ("), "{why}"),
            Ok(Update::Body(Body::Listing { items, note })) => panic!("cut short, it was listed: {note}, {:?}", items.iter().map(|i| i.size).collect::<Vec<_>>()),
            Ok(_) => panic!("cut short, it was shown"),
        }
    }
}
