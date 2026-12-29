//! A workbook save replaces only the file opened here or confirmed in the panel.

use std::{
    io::{self, Read},
    path::Path,
};

use olo_kit::files::{
    Identity,
    entry::{Entry, Refused, System},
};

use crate::{
    sheet::Sheet,
    workbook::{MAX_BOOK, Workbook},
};

fn describe(error: io::Error) -> String {
    error.to_string()
}

const CHANGED: &str = "The file changed on disk. Use Save As to choose where to save your changes.";

pub fn read(path: &Path, tick: &mut impl FnMut(usize) -> Result<(), String>) -> Result<(Vec<u8>, Identity), String> {
    let entry = Entry::open_to_read(path).map_err(describe)?.ok_or("The file no longer exists.")?;
    let file = entry.read_file().map_err(describe)?;
    let before = Identity::of(&file.metadata().map_err(describe)?);
    let mut bytes = Vec::new();
    let mut reader = (&file).take(MAX_BOOK as u64 + 1);
    let mut buffer = [0; 32 * 1024];
    loop {
        tick(bytes.len())?;
        let n = reader.read(&mut buffer).map_err(describe)?;
        if n == 0 {
            break;
        }
        bytes.extend_from_slice(&buffer[..n]);
    }
    if bytes.len() > MAX_BOOK {
        return Err("Choose a file up to 24 MiB.".into());
    }
    if Identity::of(&file.metadata().map_err(describe)?) != before {
        return Err("The file changed while Tables was reading it. Open it again.".into());
    }
    Ok((bytes, before))
}

pub fn extension(path: &Path) -> String {
    path.extension().and_then(|s| s.to_str()).unwrap_or_default().to_ascii_lowercase()
}

pub fn open(path: &Path, tick: &mut impl FnMut(usize) -> Result<(), String>) -> Result<(Workbook, Identity, Vec<String>), String> {
    let (bytes, stamp) = read(path, tick)?;
    let mut warnings = Vec::new();
    let book = match extension(path).as_str() {
        ext @ ("xlsx" | "ods") => {
            let (mut book, notes) = crate::office::import(&bytes, ext == "ods", tick)?;
            book.measure()?;
            warnings = notes;
            book
        }
        "" if bytes.starts_with(br#"{"format":1,"#) => Workbook::decode(&bytes, tick)?,
        "olotables" => Workbook::decode(&bytes, tick)?,
        ext => {
            let text = std::str::from_utf8(&bytes).map_err(|_| "Use Import Text to choose the file’s character encoding.")?;
            Workbook::single(Sheet::from_delimited(text, if ext == "tsv" { b'\t' } else { b',' }, tick)?)
        }
    };
    Ok((book, stamp, warnings))
}

pub fn can_save_in_place(path: &Path, book: &Workbook) -> bool {
    match extension(path).as_str() {
        "olotables" => true,
        "csv" | "tsv" => book.simple_csv(),
        _ => false,
    }
}

pub fn save(path: &Path, expected: Option<Identity>, book: &Workbook, tick: &mut impl FnMut(usize) -> Result<(), String>) -> Result<Identity, String> {
    let bytes = match extension(path).as_str() {
        "csv" | "tsv" if !book.simple_csv() => return Err("Choose a Tables workbook to keep all sheets, formatting and charts.".into()),
        "csv" => book.sheet().csv().into_bytes(),
        "tsv" => book.sheet().tsv(tick)?,
        "olotables" | "" => book.encode()?.into_bytes(),
        _ => return Err("Use an .olotables name to save the workbook, or choose an export format.".into()),
    };
    write(path, expected, &bytes, tick)
}

pub fn write(path: &Path, expected: Option<Identity>, data: &[u8], tick: &mut impl FnMut(usize) -> Result<(), String>) -> Result<Identity, String> {
    let entry = Entry::open(path).map_err(describe)?.ok_or(CHANGED)?;
    if expected.is_some() && !entry.writable() {
        return Err("This file is read-only. Use Save As to save a copy.".into());
    }
    let mut draft = entry.draft(if expected.is_some() { 0o600 } else { 0o666 }).map_err(describe)?;
    let mut written = 0;
    for bytes in data.chunks(32 * 1024) {
        tick(written)?;
        draft.write(bytes).map_err(describe)?;
        written += bytes.len();
    }
    let id = draft.seal(None).map_err(describe)?;
    tick(written)?;
    let result = match expected {
        Some(old) => entry.replace(draft, &old, &System),
        None => entry.put_new(draft, &System),
    };
    result.map(|_| id).map_err(|refused| match refused {
        Refused::Failed { error, .. } => error.to_string(),
        Refused::Taken | Refused::Changed { .. } => CHANGED.to_owned(),
        Refused::Unfinished { displaced, .. } => olo_kit::tr!("The file changed during the save. Check “{}” before trying again.", entry.folder().join(displaced).display()),
        _ => "Tables can’t safely save here. Choose a different folder.".to_owned(),
    })
}
