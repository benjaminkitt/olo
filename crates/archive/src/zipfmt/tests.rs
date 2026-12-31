use std::{
    fs::{self, File},
    io::Write,
    os::unix::fs::MetadataExt,
    sync::atomic::AtomicBool,
    time::{Duration, UNIX_EPOCH},
};

use zip::{DateTime, ExtraField, ZipArchive, ZipWriter, write::FullFileOptions};

use crate::{Control, Format, compress, extract, list};

#[test]
fn listing_and_extracting_zip_dates_agree_on_ntfs_unix_and_dos() {
    let d = crate::test_dir::new("zip-date-fields-");
    let archive = d.path().join("Notes.zip");
    let mut writer = ZipWriter::new(File::create(&archive).unwrap());
    let dos = DateTime::from_date_and_time(1984, 1, 1, 0, 0, 0).unwrap();
    let mut ntfs = [0; 32];
    ntfs[4] = 1;
    ntfs[6] = 24;
    // December 31, 1969 at 23:59:59.75 UTC.
    ntfs[8..16].copy_from_slice(&116_444_735_997_500_000u64.to_le_bytes());
    let epoch = [1, 0, 0, 0, 0];
    let mut empty = ntfs;
    empty[8..16].fill(0);
    let mut sentinel = ntfs;
    sentinel[8..16].fill(255);
    type Fields<'a> = &'a [(u16, &'a [u8])];
    let cases: [(&str, Fields<'_>, i64); 9] = [
        ("Before", &[(0x5455, &epoch), (0x000a, &ntfs)], -1),
        ("Reversed", &[(0x000a, &ntfs), (0x5455, &epoch)], -1),
        ("Epoch", &[(0x5455, &epoch)], 0),
        ("Last day", &[(0x5455, &[1, 255, 165, 206, 18])], 315_532_799),
        ("Missing", &[(0x000a, &empty)], 441_763_200),
        ("Sentinel", &[(0x000a, &sentinel)], 441_763_200),
        ("Ambiguous", &[(0x5455, &[1, 255, 255, 255, 255])], 441_763_200),
        ("Incomplete", &[(0x000a, &[0; 8]), (0x5455, &[0])], 441_763_200),
        ("Ordinary", &[], 441_763_200),
    ];
    for (name, fields, _) in &cases {
        let mut opts = FullFileOptions::default().last_modified_time(dos);
        for &(id, data) in *fields {
            opts.add_extra_field(id, data, false).unwrap();
        }
        writer.start_file(*name, opts).unwrap();
        writer.write_all(name.as_bytes()).unwrap();
    }
    writer.finish().unwrap();
    let cancel = AtomicBool::new(false);
    let listed = list(&archive, None, &cancel).unwrap();
    let into = d.path().join("out");
    fs::create_dir(&into).unwrap();
    let made = extract(&archive, &into, None, &Control::new(&cancel, &mut |_| {})).unwrap();
    for (name, _, expected) in cases {
        let entry = listed.iter().find(|e| e.name == name).unwrap();
        let target = made[0].join(name);
        assert_eq!(fs::read_to_string(&target).unwrap(), name);
        assert_eq!((entry.mtime, fs::metadata(target).unwrap().mtime()), (Some(expected), expected), "{name}");
    }
}

#[test]
fn a_zip_keeps_early_file_and_folder_times_in_standard_fields() {
    let d = crate::test_dir::new("zip-early-");
    let source = d.path().join("Notes");
    fs::create_dir(&source).unwrap();
    let old = source.join("December.txt");
    let january = source.join("January.txt");
    fs::write(&old, "December").unwrap();
    fs::write(&january, "January").unwrap();
    File::open(&old).unwrap().set_modified(UNIX_EPOCH - Duration::from_millis(250)).unwrap();
    File::open(&january).unwrap().set_modified(UNIX_EPOCH).unwrap();
    File::open(&source).unwrap().set_modified(UNIX_EPOCH - Duration::from_secs(315_619_200)).unwrap();
    let archive = d.path().join("Early.zip");
    let cancel = AtomicBool::new(false);
    compress(&[source], Format::Zip, &archive, None, &Control::new(&cancel, &mut |_| {})).unwrap();
    let mut raw = ZipArchive::new(File::open(&archive).unwrap()).unwrap();
    let listed = list(&archive, None, &cancel).unwrap();
    let into = d.path().join("out");
    fs::create_dir(&into).unwrap();
    extract(&archive, &into, None, &Control::new(&cancel, &mut |_| {})).unwrap();
    for (name, ticks, expected) in [("Notes/", 113_288_544_000_000_000u64, -315_619_200), ("Notes/December.txt", 116_444_735_997_500_000, -1), ("Notes/January.txt", 116_444_736_000_000_000, 0)] {
        let file = raw.by_name(name).unwrap();
        assert!(file.extra_data_fields().any(|f| matches!(f, ExtraField::Ntfs(t) if t.mtime() == ticks)), "{name}");
        let unix = file.extra_data_fields().find_map(|f| match f {
            ExtraField::ExtendedTimestamp(t) => t.mod_time(),
            _ => None,
        });
        assert_eq!(unix, (expected == 0).then_some(0), "{name}");
        let entry = listed.iter().find(|e| e.name == name).unwrap();
        assert_eq!((entry.mtime, fs::metadata(into.join(name)).unwrap().mtime()), (Some(expected), expected), "{name}");
    }
}
