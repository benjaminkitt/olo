//! Files on the clipboard, written and read back the same on every
//! platform (`clipboard::files`, `clipboard::copied_uris` and
//! `clipboard::copied_files`).

use std::sync::Arc;

/// What goes on the clipboard: each form's MIME type and data.
pub type Clip = Vec<(String, Arc<[u8]>)>;

/// Files on the clipboard, in the forms file managers paste first:
/// GNOME's (and Chrome's, Electron's, Qt's) `x-special/gnome-copied-files`,
/// then `text/uri-list` (`Cx::paste_data` takes the first it has).
pub const FILES: [&str; 2] = ["x-special/gnome-copied-files", "text/uri-list"];

/// `paths`, copied (or `cut`, to move on paste) as file managers do: the
/// forms of [`FILES`], KDE's cut mark, and the paths as text (for a
/// terminal or a text field).
pub fn files(paths: &[std::path::PathBuf], cut: bool) -> Clip {
    let uris: Vec<String> = paths.iter().map(|p| crate::files::file_uri(p)).collect();
    let gnome = format!("{}\n{}", if cut { "cut" } else { "copy" }, uris.join("\n"));
    let list: String = uris.iter().map(|u| format!("{u}\r\n")).collect();
    // A text field needs one UTF-8 line per path. Use the file URI for
    // names whose bytes or line breaks would otherwise change the list.
    let text = paths.iter().zip(&uris).map(|(p, uri)| p.to_str().filter(|s| !s.contains(['\r', '\n'])).unwrap_or(uri)).collect::<Vec<_>>().join("\n");
    let mut clip: Clip = vec![(FILES[0].into(), gnome.into_bytes().into()), (FILES[1].into(), list.into_bytes().into())];
    if cut {
        clip.push(("application/x-kde-cutselection".into(), Arc::from(&b"1"[..])));
    }
    let text: Arc<[u8]> = text.into_bytes().into();
    clip.extend(["text/plain;charset=utf-8", "text/plain", "UTF8_STRING"].iter().map(|t| (t.to_string(), text.clone())));
    clip
}

/// The entries in clipboard data of one of [`FILES`] (`mime`) as
/// written, blank lines and `#` comments left out, and whether they were
/// cut. None for another type, data that isn't UTF-8, or GNOME's list
/// without its `copy` or `cut` line.
pub fn copied_uris<'a>(mime: &str, data: &'a [u8]) -> Option<(Vec<&'a str>, bool)> {
    let gnome = match mime {
        "x-special/gnome-copied-files" => true,
        "text/uri-list" => false,
        _ => return None,
    };
    let text = std::str::from_utf8(data).ok()?;
    let (cut, list) = if gnome {
        let (action, rest) = text.split_once('\n').unwrap_or((text, ""));
        let cut = match action.trim() {
            "copy" => false,
            "cut" => true,
            _ => return None,
        };
        (cut, rest)
    } else {
        (false, text)
    };
    Some((list.lines().map(str::trim_start).filter(|l| !l.is_empty() && !l.starts_with('#')).collect(), cut))
}

/// The files in clipboard data of one of [`FILES`] (`mime`): their local
/// paths, and whether they were cut. None if it names none here.
pub fn copied_files(mime: &str, data: &[u8]) -> Option<(Vec<std::path::PathBuf>, bool)> {
    let (uris, cut) = copied_uris(mime, data)?;
    let paths: Vec<_> = uris.into_iter().flat_map(crate::files::uri_list_paths).collect();
    (!paths.is_empty()).then_some((paths, cut))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cut_files_keep_each_path_on_its_own_line() {
        use std::{ffi::OsStr, os::unix::ffi::OsStrExt as _, path::PathBuf};
        let paths = [PathBuf::from("/A link"), PathBuf::from(OsStr::from_bytes(b"/a-\xff")), PathBuf::from("/two\nlines"), PathBuf::from("/a+b")];
        let clip = files(&paths, true);
        let data = |mime: &str| clip.iter().find(|(kind, _)| kind == mime).unwrap().1.as_ref();
        let (pasted, cut) = copied_files(FILES[0], data(FILES[0])).unwrap();
        assert!(cut);
        assert_eq!(pasted, paths);
        assert_eq!(data("text/plain"), b"/A link\nfile:///a-%FF\nfile:///two%0Alines\n/a+b");
        assert_eq!(data("UTF8_STRING"), data("text/plain"));
    }
}
