use super::*;

fn file() -> Vec<u8> {
    let mut data = header("two words", false, 4).unwrap().as_bytes().to_vec();
    data.extend_from_slice(b"data");
    data.extend_from_slice(&END[..padding(4)]);
    data.extend_from_slice(&END);
    data
}

async fn read(data: &[u8], name: &str, root: Option<&Path>) -> Result<(), String> {
    let expected = Expected { name, directory: false, entries: Some(1), size: Some(4) };
    unpack(&mut &data[..], expected, root, None, |_| Ok(())).await
}

#[tokio::test]
async fn only_a_complete_named_root_can_be_published() {
    let data = file();
    let temp = tempfile::tempdir().unwrap();
    read(&data, "two words", Some(temp.path())).await.unwrap();
    let output = temp.path().join("two words");
    assert_eq!(std::fs::read(&output).unwrap(), b"data");
    assert_eq!(std::fs::metadata(&output).unwrap().mode() & 0o111, 0);
    assert!(read(&data, "two words", Some(temp.path())).await.is_err(), "must not overwrite");
    for n in [0, 511, 513, 1024, 1536, data.len() - 1] {
        assert!(read(&data[..n], "two words", None).await.is_err(), "length {n}");
    }
    let mut bad = data.clone();
    bad[0] ^= 1;
    assert!(read(&bad, "two words", None).await.is_err());
    bad = data.clone();
    bad[516] = 1;
    assert!(read(&bad, "two words", None).await.is_err());
    assert!(read(&data, "another name", None).await.is_err());
    assert!(read(&[&data[..1024], &data].concat(), "two words", None).await.is_err());
    let expected = Expected { name: "two words", directory: false, entries: Some(1), size: Some(5) };
    assert!(unpack(&mut &data[..], expected, None, None, |_| Ok(())).await.is_err());
    let expected = Expected { name: "two words", directory: false, entries: Some(1), size: Some(4) };
    assert!(unpack(&mut &data[..], expected, None, None, |_| Err(CHANGED.into())).await.is_err());
}

#[tokio::test]
async fn unpack_keeps_mtime_after_writing_a_file_and_its_parent() {
    use std::time::UNIX_EPOCH;
    let time = 1_710_000_000;
    let mut folder = header("root", true, 0).unwrap();
    folder.set_mtime(time);
    folder.set_cksum();
    let mut data = folder.as_bytes().to_vec();
    let fields = b"26 mtime=1710000002.12500\n";
    let mut ext = header("PaxHeaders/path", false, fields.len() as u64).unwrap();
    ext.set_entry_type(tar::EntryType::XHeader);
    ext.set_cksum();
    data.extend_from_slice(ext.as_bytes());
    data.extend_from_slice(fields);
    data.resize(BLOCK * 3, 0);
    let mut child = header("root/May", false, 4).unwrap();
    child.set_mtime(time + 1);
    child.set_cksum();
    data.extend_from_slice(child.as_bytes());
    data.extend_from_slice(&file()[BLOCK..]);

    let home = tempfile::tempdir().unwrap();
    let want = Expected { name: "root", directory: true, entries: Some(2), size: Some(4) };
    unpack(&mut &data[..], want, Some(home.path()), None, |_| Ok(())).await.unwrap();
    let modified = |p: &str| std::fs::metadata(home.path().join(p)).unwrap().modified().unwrap().duration_since(UNIX_EPOCH).unwrap();
    assert_eq!(modified("root/May"), Duration::new(time + 2, 125_000_000));
    assert_eq!(modified("root"), Duration::from_secs(time));
}

#[test]
fn malformed_archive_timestamps_are_refused() {
    for record in [b"13 mtime=NaN\n".as_slice(), b"12 mtime=1.\n", b"11 mtime=1\n11 mtime=2\n"] {
        assert!(extended_path(record).is_err());
    }
}

#[tokio::test]
async fn names_in_extended_headers_preserve_unicode_and_stay_below_the_destination() {
    let name = "站点照片🌲".repeat(12);
    let mut bytes = wire_header(&name, false, 4, SystemTime::UNIX_EPOCH).unwrap();
    bytes.extend_from_slice(&file()[BLOCK..]);
    read(&bytes, &name, None).await.unwrap();
    assert!(extended_path(b"18 path=../escape\n").is_err());
    assert!(extended_path(b"0 path=empty\n").is_err());
    assert!(extended_path(b"13 path=name\n13 path=next\n").is_err());
}

#[tokio::test]
async fn a_later_drop_rechecks_the_original_file_or_folder_before_reading_it() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("Second");
    let other = root.path().join("Revision");
    let choose = || DroppedPath::new(path.clone(), &path.symlink_metadata().unwrap());

    std::fs::write(&path, b"one").unwrap();
    let file = choose();
    assert_eq!(file.collect().await.unwrap().count, Count { entries: 1, size: 3 });
    std::fs::write(&other, b"two").unwrap();
    std::fs::rename(&other, &path).unwrap();
    assert_eq!(file.collect().await.err().as_deref(), Some(CHANGED_FILE));

    let removed = choose();
    std::fs::remove_file(&path).unwrap();
    assert_eq!(removed.collect().await.err().as_deref(), Some(CHANGED_FILE));

    std::fs::create_dir(&path).unwrap();
    let folder = choose();
    assert_eq!(folder.collect().await.unwrap().count.entries, 1);
    std::fs::rename(&path, &other).unwrap();
    std::fs::create_dir(&path).unwrap();
    assert_eq!(folder.collect().await.err().as_deref(), Some(CHANGED_FILE));
}

#[tokio::test]
async fn duplicate_members_and_special_files_are_rejected() {
    let mut wire = header("root", true, 0).unwrap().as_bytes().to_vec();
    let child = header("root/child", false, 0).unwrap();
    wire.extend_from_slice(child.as_bytes());
    wire.extend_from_slice(child.as_bytes());
    wire.extend_from_slice(&END);
    let expected = Expected { name: "root", directory: true, entries: None, size: None };
    assert!(unpack(&mut &wire[..], expected, None, None, |_| Ok(())).await.is_err());
    for kind in [tar::EntryType::Symlink, tar::EntryType::Link, tar::EntryType::Fifo] {
        let mut h = header("root", false, 0).unwrap();
        h.set_entry_type(kind);
        h.set_cksum();
        assert!(decode(h.as_bytes(), None).is_err());
    }
    for name in ["../file", "/etc/file", "root/../file", "root/./file", "root//file", "root\\child", "root/a\nb"] {
        assert!(!safe_name(name));
    }
    let temp = tempfile::tempdir().unwrap();
    let base = temp.path().join("folder");
    std::fs::create_dir(&base).unwrap();
    std::fs::write(base.join("notes"), b"a").unwrap();
    assert_eq!(Tree::collect(base.clone()).await.unwrap().count, Count { entries: 2, size: 1 });
    std::os::unix::fs::symlink(base.join("notes"), base.join("alias")).unwrap();
    assert!(Tree::collect(base).await.is_err());
}
