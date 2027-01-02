//! Opening files and URLs with the right application, natively (what
//! `xdg-open` does, without running it): Olo's own app when one is
//! installed for the type, else the user's default from mimeapps.list,
//! else any installed app that lists the type.

use olo_sync::Mutex;
use std::{
    ffi::OsString,
    io,
    path::{Path, PathBuf},
};

use crate::{
    config_home,
    desktop_entry::{self, DesktopEntry},
    experimental, find_program, mime, reference,
};

/// What to open.
#[derive(Debug, Clone)]
pub enum Target {
    Path(PathBuf),
    Url(String),
}

impl Target {
    /// A path, a local `file:` URL (RFC 8089: empty authority, `localhost`, or
    /// minimal single-slash `file:/path`), or any other URL.
    pub fn parse(s: &str) -> Target {
        if let Some(path) = parse_local_file_url(s) {
            Target::Path(path)
        } else if is_file_scheme(s) || s.contains("://") || s.starts_with("mailto:") {
            Target::Url(s.to_owned())
        } else {
            Target::Path(PathBuf::from(s))
        }
    }

    pub fn mime(&self) -> String {
        match self {
            Target::Path(p) => mime::for_path(p),
            Target::Url(u) => mime::for_url(u),
        }
    }
}

/// True when `s` starts with the `file:` scheme (case-insensitive).
pub(crate) fn is_file_scheme(s: &str) -> bool {
    s.get(..5).is_some_and(|p| p.eq_ignore_ascii_case("file:"))
}

/// Validate a non-empty RFC 8089 / RFC 3986 file URI host authority.
fn is_valid_local_file_authority(auth: &str) -> bool {
    if auth.is_empty() {
        return true;
    }
    if auth.bytes().any(|b| b <= 0x20 || b == 0x7f || matches!(b, b'?' | b'#' | b'@' | b'\\' | b'/' | b':' | b'[' | b']')) {
        return false;
    }
    let norm = auth.strip_suffix('.').unwrap_or(auth);
    !norm.is_empty() && !norm.bytes().all(|b| b == b'.')
}

/// Whether a `file:` URI's authority names this computer (RFC 8089):
/// none, `localhost` or this computer's hostname, in any case, with a
/// trailing dot or without.
pub fn is_this_computer(authority: &str) -> bool {
    if authority.is_empty() {
        return true;
    }
    if !is_valid_local_file_authority(authority) {
        return false;
    }
    let norm = authority.strip_suffix('.').unwrap_or(authority);
    norm.eq_ignore_ascii_case("localhost") || local_hostname().is_some_and(|h| norm.eq_ignore_ascii_case(h.strip_suffix('.').unwrap_or(&h)))
}

fn local_hostname() -> Option<String> {
    #[cfg(unix)]
    {
        let mut buf = [0u8; 256];
        // SAFETY: `buf` is valid writable memory of length `buf.len()`.
        if unsafe { libc::gethostname(buf.as_mut_ptr().cast(), buf.len()) } != 0 {
            return None;
        }
        let len = buf.iter().position(|&b| b == 0).unwrap_or(buf.len());
        let s = std::str::from_utf8(&buf[..len]).ok()?.trim();
        (!s.is_empty()).then(|| s.to_owned())
    }
    #[cfg(not(unix))]
    {
        None
    }
}

/// One local file URI from a file list or a FileManager1 argument. The
/// whole URI names the file, so the sender must escape line breaks,
/// question marks and number signs in its name.
pub fn file_uri_path(uri: &str) -> Option<PathBuf> {
    if uri.contains(['\r', '\n', '?', '#']) {
        return None;
    }
    parse_local_file_url(uri)
}

/// Parse a local RFC 8089 `file:` URI (`file:///path`, `file://localhost/path`,
/// `file://localhost./path`, `file://<this-hostname>/path`, or minimal
/// `file:/path`), stripping `?query`/`#fragment` before strict percent-decoding
/// and rejecting foreign hostnames, malformed authorities or `%` escapes,
/// non-absolute paths, or embedded NUL bytes.
pub(crate) fn parse_local_file_url(s: &str) -> Option<PathBuf> {
    if !is_file_scheme(s) {
        return None;
    }
    let rest = &s[5..];
    let path_and_tail = if let Some(after) = rest.strip_prefix("//") {
        if after.starts_with('/') {
            after
        } else {
            let slash = after.find('/')?;
            if !is_this_computer(&after[..slash]) {
                return None;
            }
            &after[slash..]
        }
    } else if rest.starts_with('/') {
        rest
    } else {
        return None;
    };
    let path_encoded = match path_and_tail.find(['?', '#']) {
        Some(i) => &path_and_tail[..i],
        None => path_and_tail,
    };
    let bytes = percent_decode_bytes_strict(path_encoded)?;
    if bytes.is_empty() || bytes[0] != b'/' || bytes.contains(&0) {
        return None;
    }
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStringExt;
        Some(PathBuf::from(OsString::from_vec(bytes)))
    }
    #[cfg(not(unix))]
    {
        Some(PathBuf::from(String::from_utf8_lossy(&bytes).into_owned()))
    }
}

fn percent_decode_bytes_strict(s: &str) -> Option<Vec<u8>> {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%' {
            if i + 2 >= b.len() || !b[i + 1].is_ascii_hexdigit() || !b[i + 2].is_ascii_hexdigit() {
                return None;
            }
            let hi = (b[i + 1] as char).to_digit(16)? as u8;
            let lo = (b[i + 2] as char).to_digit(16)? as u8;
            out.push((hi << 4) | lo);
            i += 3;
        } else {
            out.push(b[i]);
            i += 1;
        }
    }
    Some(out)
}

/// Format a local filesystem path as a percent-encoded RFC 8089 `file://` URI
/// for desktop entries taking `%u` / `%U` so `#`, `?`, `%`, spaces, relative
/// paths, and raw Unix bytes round-trip safely.
fn path_to_file_url(path: &Path) -> OsString {
    let abs: std::borrow::Cow<'_, Path> = if path.is_absolute() {
        std::borrow::Cow::Borrowed(path)
    } else if let Ok(cwd) = std::env::current_dir() {
        std::borrow::Cow::Owned(cwd.join(path))
    } else {
        std::borrow::Cow::Borrowed(path)
    };
    #[cfg(unix)]
    let bytes = {
        use std::os::unix::ffi::OsStrExt;
        abs.as_os_str().as_bytes()
    };
    #[cfg(not(unix))]
    let bytes = abs.as_os_str().as_encoded_bytes();

    let mut out = String::with_capacity(7 + bytes.len());
    out.push_str("file://");
    for &b in bytes {
        if b.is_ascii_alphanumeric() || matches!(b, b'/' | b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    OsString::from(out)
}

/// Who opens a type.
#[derive(Debug, Clone, PartialEq)]
pub enum Handler {
    /// One of ours, by program name.
    Ours(&'static str),
    Entry(Box<DesktopEntry>),
}

impl Handler {
    fn is_otalk(&self) -> bool {
        matches!(self, Handler::Entry(e) if e.is_otalk())
    }

    pub fn name(&self) -> String {
        match self {
            Handler::Ours(bin) => crate::apps::our_app(bin.trim_start_matches("olo-")).map(|(n, _)| n.to_string()).unwrap_or_else(|| bin.trim_start_matches("olo-").to_owned()),
            Handler::Entry(e) => e.name.clone(),
        }
    }

    /// Its icon's name (or path, as a desktop entry may give one).
    pub fn icon(&self) -> String {
        match self {
            Handler::Ours(bin) => crate::apps::our_app(bin.trim_start_matches("olo-")).map_or("application", |(_, i)| i).to_owned(),
            Handler::Entry(e) => e.icon.clone().unwrap_or_else(|| "application".into()),
        }
    }
}

/// Olo's own app for a type, if it is installed.
fn ours(mime: &str) -> Option<&'static str> {
    ours_among(mime, |bin| find_program(bin).is_some())
}

/// [`ours`], among the programs `installed` says are there.
fn ours_among(mime: &str, installed: impl Fn(&str) -> bool) -> Option<&'static str> {
    ours_ranked(mime).into_iter().filter(|(rank, _)| *rank == 0).map(|(_, bin)| bin).find(|bin| installed(bin))
}

/// What one of Olo's apps opens. A kind is a type ("application/pdf")
/// or every type of a family ("text/*").
struct Opens {
    bin: &'static str,
    /// The kinds it is the app for: they open in it.
    opens: &'static [&'static str],
    /// Kinds whose every narrower kind it opens too (anything that is
    /// text, or XML): what opens in it where no installed app says it
    /// opens that very kind.
    narrower: &'static [&'static str],
    /// Kinds, and the narrower kinds of them, it is offered for (Open
    /// With) without being what they open in.
    also: &'static [&'static str],
}

/// What each of Olo's apps opens, said once, here: an app is offered in
/// Open With for every kind it names, the entries other programs read
/// are written from the same (`for_others`), and the app a kind opens in
/// is the first that names it in `opens`. An app that learns to open
/// something says so here and nowhere else. (It was a rule by kind, and
/// what an app opened had to be remembered in it: a Word document was
/// offered the Viewer and not StyledEdit, which opens and writes them,
/// and nothing of Olo's was offered for a YAML file, an EPUB, a 7z or an
/// old Excel sheet, all of which Olo opens. Ben, 2026-11-17: "an app
/// should register the extensions it supports (e.g. here StyledEdit
/// supports it) and appear in the Open With menu". The test
/// `what_olos_apps_open` holds every extension the apps read to it.)
const WEB: &[&str] = &["text/html", "application/xhtml+xml", "x-scheme-handler/http", "x-scheme-handler/https"];
const OPENS: &[Opens] = &[
    Opens { bin: "olo-tracker", opens: &["inode/directory"], narrower: &[], also: &[] },
    Opens { bin: "olo-chrome", opens: WEB, narrower: &[], also: &[] },
    Opens { bin: "olo-browser", opens: &[], narrower: &[], also: WEB },
    Opens { bin: "olo-slack", opens: &["x-scheme-handler/slack"], narrower: &[], also: &[] },
    // A number to call (`tel:`): its card in Phone, where Call calls it.
    Opens { bin: "olo-phone", opens: &["x-scheme-handler/tel"], narrower: &[], also: &[] },
    Opens { bin: "olo-preferences", opens: &[crate::mime::SETTINGS_BACKUP], narrower: &[], also: &[] },
    Opens {
        bin: "olo-styled-edit",
        opens: &[
            "text/*",
            "application/x-shellscript",
            "application/json",
            "application/xml",
            "application/toml",
            "application/yaml",
            "application/x-yaml",
            "application/javascript",
            "application/sql",
            "application/rtf",
        ],
        narrower: &["text/plain", "application/json", "application/xml"],
        also: &["application/vnd.openxmlformats-officedocument.wordprocessingml.document", "application/vnd.oasis.opendocument.text"],
    },
    Opens {
        bin: "olo-viewer",
        opens: &[
            "image/*",
            "audio/*",
            "video/*",
            "font/*",
            "application/pdf",
            // Archives (`olo_archive::kind`), and what is one inside.
            "application/zip",
            "application/x-tar",
            "application/x-compressed-tar",
            "application/x-bzip2-compressed-tar",
            "application/x-xz-compressed-tar",
            "application/x-zstd-compressed-tar",
            "application/gzip",
            "application/x-bzip2",
            "application/x-xz",
            "application/zstd",
            "application/x-7z-compressed",
            "application/vnd.rar",
            "application/x-cpio",
            "application/x-cd-image",
            "application/vnd.efi.iso",
            "application/epub+zip",
            "application/java-archive",
            "application/vnd.android.package-archive",
            // Documents, sheets and decks (`olo_preview`).
            "application/vnd.openxmlformats-officedocument.wordprocessingml.document",
            "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet",
            "application/vnd.openxmlformats-officedocument.presentationml.presentation",
            "application/vnd.openxmlformats-officedocument.presentationml.slideshow",
            "application/vnd.openxmlformats-officedocument.presentationml.template",
            "application/vnd.ms-excel",
            "application/vnd.ms-excel.sheet.macroEnabled.12",
            "application/vnd.ms-excel.sheet.binary.macroEnabled.12",
            "application/vnd.oasis.opendocument.text",
            "application/vnd.oasis.opendocument.spreadsheet",
            "application/vnd.oasis.opendocument.presentation",
        ],
        narrower: &[],
        // Anything that is text, it shows.
        also: &["text/*", "text/plain", "application/json", "application/xml", "application/rtf"],
    },
];

/// Olo's apps for `mime` ([`OPENS`]), each with how it has it: 0, the
/// app for the kind; 1, by a broader kind it takes the narrower ones
/// of; 2, offered.
fn ours_ranked(mime: &str) -> Vec<(u8, &'static str)> {
    let names = |kind: &str, t: &str| kind == t || kind.strip_suffix("/*").is_some_and(|family| t.split_once('/').is_some_and(|(major, _)| major == family));
    let broader = ancestors(mime);
    let in_chain = |kinds: &[&str]| kinds.iter().any(|k| names(k, mime) || broader.iter().any(|t| names(k, t)));
    let mut out: Vec<(u8, &'static str)> = Vec::new();
    for app in OPENS {
        // Viewer plays individual sounds. Its audio wildcard must leave
        // multitrack projects to a launcher that declares the project type.
        if app.bin == "olo-viewer" && mime == mime::RECORDER_PROJECT {
            continue;
        }
        if app.opens.iter().any(|k| names(k, mime)) {
            out.push((0, app.bin));
        } else if app.narrower.iter().any(|k| broader.iter().any(|t| t == k)) {
            out.push((1, app.bin));
        } else if in_chain(app.also) {
            out.push((2, app.bin));
        }
    }
    out.sort_by_key(|(rank, _)| *rank);
    out
}

/// Olo's apps that open `mime`, the one it opens in first, then the
/// others offered for it.
fn ours_for(mime: &str) -> Vec<&'static str> {
    ours_ranked(mime).into_iter().map(|(_, bin)| bin).collect()
}

/// Olo's apps that open files for other programs too: binary, what kind
/// of app it is.
const OPENERS: &[(&str, &str)] = &[("olo-viewer", "Image, Media and Document Viewer"), ("olo-styled-edit", "Text Editor"), ("olo-tracker", "File Manager")];

/// What marks a desktop entry as one [`for_others`] wrote.
pub const WRITTEN: &str = "X-Olo-Written=true";

/// What other programs need to open files in Olo's apps as Olo's own
/// [`handler`] does (xdg-desktop-portal's OpenURI, `gio open` and so
/// xdg-open, GTK's show-uri): a hidden desktop entry for each of Olo's
/// apps that opens files (file name, text), named by its app id
/// (`olo.viewer.desktop`), listing every type shared-mime-info knows that
/// Olo opens with it; and an `olo-mimeapps.list` making them the defaults
/// (read before `mimeapps.list` while `XDG_CURRENT_DESKTOP` names Olo).
/// Web pages and links stay the person's choice. `bin_dir` is where
/// Olo's programs are. A list of `choices` that is there but can't be
/// read gives no copy for others (Err: why), for theirs to stay as it is.
pub fn for_others(bin_dir: &Path, choices: &Path) -> (Vec<(String, String)>, io::Result<String>) {
    let installed = |bin: &str| bin_dir.join(bin).is_file();
    let mut types: Vec<(&str, Vec<String>)> = OPENERS.iter().map(|(bin, _)| (*bin, Vec::new())).collect();
    for t in mime::known() {
        if is_web(&t) {
            continue;
        }
        if let Some(bin) = ours_among(&t, installed)
            && let Some((_, list)) = types.iter_mut().find(|(b, _)| *b == bin)
        {
            list.push(t);
        }
    }
    let mut entries = Vec::new();
    // Olo's app for each type: (the type, its line).
    let mut ours: Vec<(&str, String)> = Vec::new();
    for ((bin, kind), (_, list)) in OPENERS.iter().zip(&types) {
        let (Some(app_id), false) = (crate::apps::app_id_of(bin), list.is_empty()) else { continue };
        let (name, icon) = crate::apps::our_app(&app_id).unwrap_or((bin, "application"));
        let exec = bin_dir.join(bin);
        entries.push((
            format!("{app_id}.desktop"),
            format!(
                "[Desktop Entry]\nType=Application\nName={name}\nGenericName={kind}\nExec=\"{}\" %F\nIcon={icon}\nNoDisplay=true\nStartupWMClass={app_id}\nMimeType={};\n{WRITTEN}\n",
                exec.display(),
                list.join(";")
            ),
        ));
        for t in list {
            ours.push((t, format!("{t}={app_id}.desktop;\n")));
        }
    }
    // Browser can be chosen for links and HTML. Installing it does not
    // change any default, even on a system where Chrome is absent.
    if installed("olo-browser") {
        let exec = bin_dir.join("olo-browser");
        entries.push((
            "olo.browser.desktop".into(),
            format!(
                "[Desktop Entry]\nType=Application\nName=Browser\nGenericName=Web Browser\nExec=\"{}\" %U\nIcon=browser\nNoDisplay=true\nStartupWMClass=olo.browser\nMimeType={};\n{WRITTEN}\n",
                exec.display(),
                WEB.join(";")
            ),
        ));
    }
    // The person's own choices over Olo's (Preferences ▸ Default Apps):
    // the last line for a type wins, and one with no app takes Olo's away.
    let mut chosen: Vec<Option<String>> = Vec::new();
    let mut at: std::collections::HashMap<String, usize> = std::collections::HashMap::new();
    let text = match read_list_for_edit(choices) {
        Ok(text) => text.unwrap_or_default(),
        Err(e) => return (entries, Err(e)),
    };
    let otalk = experimental::otalk_enabled();
    let mut inside = false;
    for line in text.lines().map(str::trim) {
        if line.starts_with('[') {
            inside = line == DEFAULTS;
        } else if inside && let Some((t, ids)) = line.split_once('=') {
            let t = t.trim();
            // (As written: rebuilt, `;` and all, a line could make the
            // person's lines longer than their list.)
            let written = if !otalk && ids.split(';').any(|id| experimental::is_otalk_id(id.trim())) {
                // Filter only the copy for other apps. If no choice remains,
                // let the usual Olo handler stand until OTalk is enabled.
                let kept: String = ids.split_inclusive(';').filter(|id| !experimental::is_otalk_id(id.trim())).collect();
                if kept.split(';').all(|id| id.trim().is_empty()) {
                    if let Some(i) = at.remove(t) {
                        chosen[i] = None;
                    }
                    continue;
                }
                Some(format!("{t}={kept}\n"))
            } else {
                ids.split(';').any(|id| !id.trim().is_empty()).then(|| format!("{line}\n"))
            };
            match at.get(t) {
                Some(&i) => chosen[i] = written,
                None => {
                    at.insert(t.to_owned(), chosen.len());
                    chosen.push(written);
                }
            }
        }
    }
    // As long as a mirror may be (`set_default` reads it back): the
    // person's lines, then the comments and Olo's lines for the types they
    // didn't choose, as many as fit (`fit_mirror`).
    let mut defaults = String::from("# Written by olo-session: other programs open files in Olo's apps, as\n# Olo does (web pages and links stay with your default browser).\n");
    defaults.push_str(DEFAULTS);
    defaults.push('\n');
    for line in chosen.iter().flatten() {
        defaults.push_str(line);
    }
    for (_, line) in ours.iter().filter(|(t, _)| !at.contains_key(*t)) {
        defaults.push_str(line);
    }
    // (It fits once they go: with the section's line, the person's lines
    // are no longer than their list but for its last line break, which
    // `fit_mirror` leaves out if need be.)
    (entries, fit_mirror(&defaults, &text))
}

/// Olo's Google Chrome's desktop entry (`apps/chrome`), in
/// `~/.local/share/applications`.
pub const CHROME_ENTRY: &str = "google-chrome.desktop";

/// Chrome offered as the default browser: what goes in `olo-mimeapps.list`
/// in `apps` (`~/.local/share/applications`), naming Olo's Chrome for web
/// pages and links, or None while it isn't installed there. That file is
/// read after every `mimeapps.list` in the config directories, so a
/// browser the person chose (Chrome's own "Make Default", another
/// browser's) still wins; it is only ahead of the system's lists, which
/// would otherwise pick whichever browser came with the system.
pub fn browser_offer(apps: &Path) -> Option<String> {
    apps.join(CHROME_ENTRY).is_file().then(|| {
        let mut text = String::from("# Written by Olo: web pages and links open in Google Chrome unless you\n# choose another browser (in ~/.config/mimeapps.list).\n[Default Applications]\n");
        for t in ["x-scheme-handler/http", "x-scheme-handler/https", "text/html", "application/xhtml+xml"] {
            text.push_str(&format!("{t}={CHROME_ENTRY};\n"));
        }
        text
    })
}

/// Write [`browser_offer`] in `apps` (or take it away once Chrome is
/// gone). Leave unreadable offers in place. True if it changed.
pub fn offer_browser(apps: &Path) -> io::Result<bool> {
    // With no config folder, the person has no lists to keep clear of.
    let lists = if crate::user_config_home().is_some() { vec![choices_file(), mirror_file(), crate::mime::own_kinds_file()] } else { Vec::new() };
    offer_browser_in(&config_home(), apps, &lists.iter().map(PathBuf::as_path).collect::<Vec<_>>())
}

/// [`offer_browser`], keeping clear of the person's `lists` (their
/// choices, the copy for others, their own kinds) in their config folder
/// `config`, and of the lists other programs read: the offer is left
/// alone, not written or taken away, when it is one file with one of
/// them, or would be made while one is a link to nothing
/// ([`files_apart`], [`offer_apart_from_others`]).
pub fn offer_browser_in(config: &Path, apps: &Path, lists: &[&Path]) -> io::Result<bool> {
    let path = apps.join("olo-mimeapps.list");
    let apart = || {
        let apart = lists.iter().try_for_each(|list| files_apart(&[list, &path], &[&path])).and_then(|()| offer_apart_from_others(config, apps, &path));
        if let Err(error) = &apart {
            tracing::warn!(path = %path.display(), %error, "Leaving the Chrome browser offer alone");
        }
        apart.is_ok()
    };
    let current = match read_list_for_edit(&path) {
        Ok(current) => current,
        Err(error) => {
            tracing::warn!(path = %path.display(), %error, "Skipping the Chrome browser offer");
            return Ok(false);
        }
    };
    match browser_offer(apps) {
        Some(text) if current.as_deref() == Some(text.as_str()) => Ok(false),
        None if current.is_none() => Ok(false),
        _ if !apart() => Ok(false),
        Some(text) => {
            crate::replace_file(&path, text.as_bytes())?;
            Ok(true)
        }
        None => match std::fs::remove_file(&path) {
            Ok(()) => Ok(true),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
            Err(e) => Err(e),
        },
    }
}

/// The `mimeinfo.cache` for the desktop entries in `dir` and below, as
/// update-desktop-database writes it (GIO finds which apps open a type
/// only through it): each type, and the entries that open it. A folder
/// that can't be read whole, or an entry in it that can't be looked at,
/// is an error, so a cache made from part of the folder never takes the
/// place of a whole one. An entry gone meanwhile, or a link to nothing,
/// is no app; so is a desktop entry that can't be read, as for
/// update-desktop-database (GIO can't read it either).
pub fn mime_cache(dir: &Path) -> io::Result<String> {
    // (Each folder once, by its device and inode: a link to a folder
    // above it would loop.)
    fn walk(dir: &Path, prefix: &str, walked: &mut std::collections::HashSet<(u64, u64)>, out: &mut std::collections::BTreeMap<String, Vec<String>>) -> io::Result<()> {
        use std::os::unix::fs::MetadataExt;
        let folder = std::fs::metadata(dir)?;
        if !walked.insert((folder.dev(), folder.ino())) {
            return Ok(());
        }
        let mut files = std::fs::read_dir(dir)?.map(|e| e.map(|e| e.path())).collect::<io::Result<Vec<_>>>()?;
        files.sort();
        for p in files {
            let Some(name) = p.file_name().map(|n| n.to_string_lossy().into_owned()) else { continue };
            let is_dir = match std::fs::metadata(&p) {
                Ok(m) => m.is_dir(),
                Err(e) if e.kind() == io::ErrorKind::NotFound => false,
                Err(e) => return Err(e),
            };
            if is_dir {
                walk(&p, &format!("{prefix}{name}-"), walked, out)?;
            } else if name.ends_with(".desktop")
                && let Some(e) = desktop_entry::parse(&p)
            {
                for t in e.mime_types {
                    out.entry(t).or_default().push(format!("{prefix}{name}"));
                }
            }
        }
        Ok(())
    }
    let mut types = std::collections::BTreeMap::new();
    walk(dir, "", &mut std::collections::HashSet::new(), &mut types)?;
    let mut text = String::from("[MIME Cache]\n");
    for (t, ids) in types {
        text.push_str(&format!("{t}={};\n", ids.join(";")));
    }
    Ok(text)
}

/// Links and pages: what a web browser opens.
fn is_web(mime: &str) -> bool {
    matches!(mime, "x-scheme-handler/http" | "x-scheme-handler/https" | "text/html" | "application/xhtml+xml")
}

/// mimeapps.list files, most important first.
fn mimeapps_files() -> Vec<PathBuf> {
    search_path(&config_home(), None)
}

/// The lists a program reads for its defaults, most important first, as
/// the spec's search path has them: in `config` (the person's) and each
/// system config folder, then in `apps` (the person's applications
/// folder, when given) and each data folder's `applications`. The
/// current desktops' lists come first in each, and `defaults.list` last
/// in the data folders'.
fn search_path(config: &Path, apps: Option<&Path>) -> Vec<PathBuf> {
    let mut v = Vec::new();
    let desktops: Vec<String> = std::env::var("XDG_CURRENT_DESKTOP").unwrap_or_default().split(':').filter(|d| !d.is_empty()).map(str::to_lowercase).collect();
    let mut config_dirs = vec![config.to_owned()];
    config_dirs.extend(crate::system_config_dirs());
    for dir in &config_dirs {
        for d in &desktops {
            v.push(dir.join(format!("{d}-mimeapps.list")));
        }
        v.push(dir.join("mimeapps.list"));
    }
    let mut app_dirs: Vec<PathBuf> = apps.map(Path::to_owned).into_iter().collect();
    for dir in desktop_entry::app_dirs() {
        if !app_dirs.contains(&dir) {
            app_dirs.push(dir);
        }
    }
    for dir in &app_dirs {
        for d in &desktops {
            v.push(dir.join(format!("{d}-mimeapps.list")));
        }
        v.push(dir.join("mimeapps.list"));
        v.push(dir.join("defaults.list"));
    }
    v
}

/// The entries listed for `mime` under `[Default Applications]`.
fn defaults_in(text: &str, mime: &str) -> Vec<String> {
    let mut in_defaults = false;
    for line in text.lines().map(str::trim) {
        if line.starts_with('[') {
            in_defaults = line == "[Default Applications]";
            continue;
        }
        if in_defaults
            && let Some((k, v)) = line.split_once('=')
            && k.trim() == mime
        {
            return v.split(';').map(str::trim).filter(|s| !s.is_empty()).map(str::to_owned).collect();
        }
    }
    Vec::new()
}

fn entry_by_file(file: &str) -> Option<DesktopEntry> {
    desktop_entry::app_dirs().into_iter().find_map(|d| desktop_entry::parse(&d.join(file)))
}

/// The broader types `mime` is a kind of (text/x-rust → text/plain), from
/// shared-mime-info's subclasses list.
fn parents(mime: &str) -> Vec<String> {
    let mut out: Vec<String> = mime::broader_of(mime).to_vec();
    if mime.starts_with("text/") && mime != "text/plain" && !out.iter().any(|p| p == "text/plain") {
        out.push("text/plain".into());
    }
    out
}

/// Every broader type `mime` is a kind of, nearest first (an Android
/// package is a Java archive, which is a zip).
fn ancestors(mime: &str) -> Vec<String> {
    let mut out = parents(mime);
    let mut k = 0;
    while k < out.len() && out.len() < 16 {
        for p in parents(&out[k]) {
            if p != mime && !out.contains(&p) {
                out.push(p);
            }
        }
        k += 1;
    }
    out
}

/// Who opens `mime`: the person's choice for it (Preferences ▸ Default
/// Apps, Always Open With), else Olo's own app, else the defaults
/// mimeapps.list names, else any app that says it opens it.
pub fn handler(mime: &str) -> Option<Handler> {
    if let Some(h) = chosen(mime) {
        return Some(h);
    }
    let files: Vec<String> = mimeapps_files().iter().filter_map(|f| reference::read_text(f, ASSOCIATION_LIMIT)).collect();
    // The web browser is the person's choice (Olo's own Chrome
    // otherwise); everything else opens in Olo's apps first.
    if is_web(mime) {
        for text in &files {
            for file in defaults_in(text, mime) {
                if let Some(e) = entry_by_file(&file) {
                    return Some(Handler::Entry(Box::new(e)));
                }
            }
        }
    }
    if let Some(bin) = ours(mime) {
        return Some(Handler::Ours(bin));
    }
    // Then whoever is the default for this very kind, or says it opens
    // it; then Olo's app that takes it as a narrower kind of what it
    // opens (a kind of text: StyledEdit); then the same for the broader
    // kinds, nearest first.
    let all = desktop_entry::all_cached();
    let of = |t: &str| -> Option<Handler> {
        let default = files.iter().flat_map(|text| defaults_in(text, t)).find_map(|file| entry_by_file(&file));
        default.or_else(|| all.iter().find(|e| e.mime_types.iter().any(|m| m == t)).cloned()).map(|e| Handler::Entry(Box::new(e)))
    };
    if let Some(h) = of(mime) {
        return Some(h);
    }
    if let Some((_, bin)) = ours_ranked(mime).into_iter().find(|(rank, bin)| *rank == 1 && find_program(bin).is_some()) {
        return Some(Handler::Ours(bin));
    }
    ancestors(mime).iter().find_map(|t| of(t))
}

// ---- the person's choices ---------------------------------------------

/// Where the person's own choices are kept, in mimeapps.list's form: the
/// app each kind opens in (`[Default Applications]`, Preferences ▸ Default
/// Apps or Open With ▸ Always Open With) and the apps Open With offers
/// for it, in order (`[Open With]`). Olo reads them before its own apps;
/// `olo-mimeapps.list` carries the defaults to other programs.
pub fn choices_file() -> PathBuf {
    choices_file_in(&config_home())
}

/// [`choices_file`] under the config folder `config` (`$XDG_CONFIG_HOME`).
pub fn choices_file_in(config: &Path) -> PathBuf {
    config.join("olo").join("default-apps.list")
}

/// Where the person's defaults are copied for other programs.
fn mirror_file() -> PathBuf {
    config_home().join("olo-mimeapps.list")
}

const ASSOCIATION_LIMIT: u64 = 4 << 20;
const DEFAULTS: &str = "[Default Applications]";
const OFFERED: &str = "[Open With]";

fn read_list_for_edit(path: &Path) -> io::Result<Option<String>> {
    match reference::try_read_text(path, ASSOCIATION_LIMIT) {
        Ok(text) => Ok(Some(text)),
        Err(e) if e.kind() == io::ErrorKind::NotFound && path.symlink_metadata().is_err_and(|e| e.kind() == io::ErrorKind::NotFound) => Ok(None),
        Err(e) => Err(e),
    }
}

/// The ids listed for `mime` in `section` of a mimeapps-style `text`: by
/// its last line there, as [`for_others`] gives it to other programs.
fn listed(text: &str, section: &str, mime: &str) -> Vec<String> {
    let mut ids = entry(text, section, mime).unwrap_or_default();
    if !experimental::otalk_enabled() {
        ids.retain(|id| !experimental::is_otalk_id(id));
    }
    ids
}

/// [`listed`], telling no line for `mime` (None) from one with no app
/// (`mime=`, which takes Olo's own app away from other programs).
fn entry(text: &str, section: &str, mime: &str) -> Option<Vec<String>> {
    let mut inside = false;
    let mut last = None;
    for line in text.lines().map(str::trim) {
        if line.starts_with('[') {
            inside = line == section;
            continue;
        }
        if inside
            && let Some((k, v)) = line.split_once('=')
            && k.trim() == mime
        {
            last = Some(v);
        }
    }
    last.map(|v| v.split(';').map(str::trim).filter(|s| !s.is_empty()).map(str::to_owned).collect())
}

/// The types `choices` gives an app in `[Default Applications]`, each by
/// its last line.
fn chosen_types(choices: &str) -> std::collections::HashSet<&str> {
    let mut last = std::collections::HashMap::new();
    let mut inside = false;
    for line in choices.lines().map(str::trim) {
        if line.starts_with('[') {
            inside = line == DEFAULTS;
        } else if inside && let Some((t, ids)) = line.split_once('=') {
            last.insert(t.trim(), ids.split(';').any(|id| !id.trim().is_empty()));
        }
    }
    last.into_iter().filter(|(_, any)| *any).map(|(t, _)| t).collect()
}

/// `mirror` made to fit ASSOCIATION_LIMIT with the person's own lines
/// kept (the types `choices` gives an app): from the end, lines for other
/// types go first (Olo's own, and any left from before), then comments
/// and blank lines; section headers stay. The last line break goes only
/// if the person's lines need its byte. Too large even so: an error.
fn fit_mirror(mirror: &str, choices: &str) -> io::Result<String> {
    if mirror.len() as u64 <= ASSOCIATION_LIMIT {
        return Ok(mirror.to_owned());
    }
    let chosen = chosen_types(choices);
    let lines: Vec<&str> = mirror.lines().collect();
    // What each line is: 0 kept, 1 another type's, 2 a comment or blank.
    let mut inside = false;
    let kinds: Vec<u8> = lines
        .iter()
        .map(|l| {
            let t = l.trim();
            if t.starts_with('[') {
                inside = t == DEFAULTS;
                0
            } else if t.is_empty() || t.starts_with('#') {
                2
            } else if inside && t.split_once('=').is_some_and(|(k, _)| chosen.contains(k.trim())) {
                0
            } else {
                1
            }
        })
        .collect();
    let mut kept = vec![true; lines.len()];
    let mut size: usize = lines.iter().map(|l| l.len() + 1).sum();
    for drop in [1, 2] {
        for i in (0..lines.len()).rev() {
            if size as u64 <= ASSOCIATION_LIMIT {
                break;
            }
            if kinds[i] == drop {
                kept[i] = false;
                size -= lines[i].len() + 1;
            }
        }
    }
    if size as u64 > ASSOCIATION_LIMIT + 1 {
        return Err(io::ErrorKind::FileTooLarge.into());
    }
    let mut out = String::with_capacity(size);
    for line in lines.iter().zip(&kept).filter(|(_, k)| **k).map(|(l, _)| l) {
        out.push_str(line);
        out.push('\n');
    }
    if size as u64 > ASSOCIATION_LIMIT {
        out.pop();
    }
    Ok(out)
}

/// `text` with `mime`'s line in `section` saying `ids` (none: taken out,
/// every line for it); the section made if it isn't there. With no line
/// for it and none to write, `text` as it is.
fn with_listed(text: &str, section: &str, mime: &str, ids: &[String]) -> String {
    with_line(text, section, mime, (!ids.is_empty()).then(|| format!("{mime}={};", ids.join(";"))))
}

/// `text` with `mime`'s [`entry`] in `section` as given: no line (None),
/// a line with no app (`mime=`), or one listing its apps.
fn with_entry(text: &str, section: &str, mime: &str, entry: Option<&[String]>) -> String {
    match entry {
        Some([]) => with_line(text, section, mime, Some(format!("{mime}="))),
        Some(ids) => with_listed(text, section, mime, ids),
        None => with_listed(text, section, mime, &[]),
    }
}

/// [`with_listed`], with the line as written (`line`).
fn with_line(text: &str, section: &str, mime: &str, line: Option<String>) -> String {
    let mut out = Vec::new();
    let (mut inside, mut done, mut seen, mut found) = (false, false, false, false);
    for l in text.lines() {
        let t = l.trim();
        if t.starts_with('[') {
            if inside && !done {
                out.extend(line.clone());
                done = true;
            }
            inside = t == section;
            seen |= inside;
        } else if inside && t.split_once('=').is_some_and(|(k, _)| k.trim() == mime) {
            found = true;
            if !done {
                out.extend(line.clone());
                done = true;
            }
            continue;
        }
        out.push(l.to_owned());
    }
    if !found && line.is_none() {
        return text.to_owned();
    }
    if !done && line.is_some() {
        if !seen {
            out.push(section.to_owned());
        }
        out.extend(line);
    }
    let mut s = out.join("\n");
    s.push('\n');
    s
}

/// The id a handler goes by in mimeapps lists (`org.gnome.Loupe.desktop`,
/// `olo.viewer.desktop`).
pub fn handler_id(h: &Handler) -> Option<String> {
    match h {
        Handler::Ours(bin) => crate::apps::app_id_of(bin).map(|id| format!("{id}.desktop")),
        Handler::Entry(e) => Some(format!("{}.desktop", e.id)),
    }
}

/// The handler an id names: one of Olo's apps if installed, else its
/// desktop entry.
pub fn handler_of_id(id: &str) -> Option<Handler> {
    let stem = id.strip_suffix(".desktop").unwrap_or(id);
    if !experimental::visible(stem) {
        return None;
    }
    if let Some(short) = stem.strip_prefix("olo.")
        && let Some(bin) = crate::apps::OUR_APPS.iter().map(|(b, _, _)| *b).find(|b| b.strip_prefix("olo-") == Some(short))
    {
        return find_program(bin).is_some().then_some(Handler::Ours(bin));
    }
    desktop_entry::all_cached().iter().find(|e| e.id == stem).cloned().map(|e| Handler::Entry(Box::new(e)))
}

/// The person's choice of app for `mime` (or a broader kind of it), if
/// they made one and it's still there.
fn chosen(mime: &str) -> Option<Handler> {
    let text = reference::read_text(&choices_file(), ASSOCIATION_LIMIT)?;
    std::iter::once(mime.to_owned()).chain(parents(mime)).find_map(|t| listed(&text, DEFAULTS, &t).iter().find_map(|id| handler_of_id(id)))
}

/// Whether the person chose `mime`'s app themselves.
pub fn is_chosen(mime: &str) -> bool {
    reference::read_text(&choices_file(), ASSOCIATION_LIMIT).is_some_and(|t| !listed(&t, DEFAULTS, mime).is_empty())
}

/// Make `handler` the app `mime` opens in (None: Olo's choice again),
/// for Olo and, through `olo-mimeapps.list`, for other programs.
pub fn set_default(mime: &str, handler: Option<&Handler>) -> io::Result<()> {
    experimental::check_enabled(handler.is_some_and(Handler::is_otalk))?;
    let mut choices = Choices::read()?;
    choices.set_default(mime, handler);
    choices.save().map(drop)
}

/// The person's choices and their copy for other programs
/// (`olo-mimeapps.list`), read for an edit: changed here, then written
/// together by [`Choices::save`], which checks both before it writes
/// either. A list that can't be read is an error; a missing one is empty.
pub struct Choices {
    choices: Edited,
    mirror: Edited,
    uses_otalk: bool,
}

/// A list of choices as it was and as it's to be, the lines changed (each
/// type's, by section), and where it was read when it's kept as a link:
/// it's written there or not at all.
struct Edited {
    path: PathBuf,
    /// Where the list was read ([`crate::list_place`]).
    place: crate::ListPlace,
    before: Option<String>,
    after: String,
    touched: Vec<(&'static str, String)>,
}

impl Edited {
    fn read(path: PathBuf) -> io::Result<Edited> {
        let place = crate::list_place(&path)?;
        Edited::read_at(path, place)
    }

    /// The list at `place` (as its folder was held,
    /// [`crate::hold_list_folder`]), read there: a list moved since is an
    /// error.
    fn read_at(path: PathBuf, place: crate::ListPlace) -> io::Result<Edited> {
        let before = read_list_for_edit(&place.path)?;
        let after = before.clone().unwrap_or_default();
        let edited = Edited { path, place, before, after, touched: Vec::new() };
        edited.check_link()?;
        Ok(edited)
    }

    /// Whether the list is where it was read ([`crate::ListPlace::check`]).
    fn check_link(&self) -> io::Result<()> {
        self.place.check(&self.path)
    }

    /// Writes `text` where the list was read, and gives where it now is
    /// ([`crate::replace_listed_file`]), for the edit to keep.
    fn write(&self, text: &str) -> io::Result<crate::ListPlace> {
        crate::replace_listed_file(&self.path, text.as_bytes(), &self.place)
    }

    /// Lists `ids` for `mime` in `section` (none: its line goes).
    fn list(&mut self, section: &'static str, mime: &str, ids: &[String]) {
        self.after = with_listed(&self.after, section, mime, ids);
        self.touched.push((section, mime.to_owned()));
    }

    fn changed(&self) -> bool {
        self.after != self.before.as_deref().unwrap_or_default()
    }

    /// This edit made again on the list as it is now: each line it
    /// touched as the edit set it, every other line as it is now, so a
    /// choice another edit saved since this one was read stays.
    fn rebase(&mut self) -> io::Result<()> {
        let now = read_list_for_edit(&self.place.path)?;
        // (Read where it was: a list moved since is an error.)
        self.check_link()?;
        if now == self.before {
            return Ok(());
        }
        let mut after = now.clone().unwrap_or_default();
        let mut done = std::collections::HashSet::new();
        for (section, mime) in &self.touched {
            if done.insert((*section, mime.as_str())) {
                after = with_entry(&after, section, mime, entry(&self.after, section, mime).as_deref());
            }
        }
        (self.before, self.after) = (now, after);
        Ok(())
    }

    /// Takes this edit back, where the list was read. If the list still
    /// holds what was saved, it's put back whole (no list, if there was
    /// none). If another writer changed it since, a line this edit changed
    /// is put back as it was (no line, or one with no app) only where it
    /// still says what the edit saved, so the other writer's choices stay.
    /// `fit`: the choices a mirror is made to fit against. A list of
    /// choices that would be too long to read again is left as it is: an
    /// error.
    fn take_back(&mut self, fit: Option<&str>) -> io::Result<()> {
        self.check_link()?;
        let now = read_list_for_edit(&self.place.path)?;
        if now.as_deref() == Some(self.after.as_str()) {
            return match &self.before {
                Some(text) => {
                    self.place = self.write(text)?;
                    Ok(())
                }
                None => crate::remove_listed_file(&self.path, &self.place),
            };
        }
        let now = now.unwrap_or_default();
        let before = self.before.as_deref().unwrap_or_default();
        let mut text = now.clone();
        let mut done = std::collections::HashSet::new();
        for (section, mime) in &self.touched {
            if !done.insert((*section, mime.as_str())) {
                continue;
            }
            let (was, saved) = (entry(before, section, mime), entry(&self.after, section, mime));
            if was != saved && entry(&now, section, mime) == saved {
                text = with_entry(&text, section, mime, was.as_deref());
            }
        }
        if let Some(choices) = fit {
            text = fit_mirror(&text, choices)?;
        } else if text.len() as u64 > ASSOCIATION_LIMIT {
            return Err(io::ErrorKind::FileTooLarge.into());
        }
        if text == now {
            return Ok(());
        }
        self.place = self.write(&text)?;
        Ok(())
    }
}

/// Checks, before either list is written, that none of the person's lists
/// is one file with another ([`lists_apart`], `writing`: whether the
/// choices and the mirror are to be written) and that the choices and
/// their copy for other programs are both where they were read, the list
/// that isn't to be written too.
fn both_as_read(choices: &Edited, mirror: &Edited, writing: (bool, bool)) -> io::Result<()> {
    let paths: Vec<&Path> = [(writing.0, &choices.path), (writing.1, &mirror.path)].into_iter().filter_map(|(w, p)| w.then_some(p.as_path())).collect();
    lists_apart(&paths)?;
    choices.check_link()?;
    mirror.check_link()
}

/// Checks that none of the person's three lists (their choices, the copy
/// for other programs and their own kinds) is one file with another
/// ([`files_apart`]), nor is or leads to a list other programs read
/// ([`apart_from_others`]). Otherwise nothing may be written to any of
/// them. A person with no data folder has no applications folder to
/// look in.
pub(crate) fn lists_apart(writing: &[&Path]) -> io::Result<()> {
    let ours: [&Path; 3] = [&choices_file(), &mirror_file(), &crate::mime::own_kinds_file()];
    files_apart(&ours, writing)?;
    let apps = crate::user_data_home().map(|data| data.join("applications"));
    apart_from_others(&ours, &config_home(), apps.as_deref(), writing)
}

/// Checks that none of `lists` is one file with another (kept as a link
/// to it, a hard link, or one name in one real folder) and, when a list in
/// `writing` is to be made (nothing is there yet), that none of them is a
/// link to nothing, which could name it and read it once it's made.
/// Otherwise none of them may be written.
pub fn files_apart(lists: &[&Path], writing: &[&Path]) -> io::Result<()> {
    for (i, a) in lists.iter().enumerate() {
        for b in &lists[i + 1..] {
            if one_file(a, b)? {
                return Err(io::Error::new(io::ErrorKind::InvalidInput, "two of the person's lists are one file"));
            }
        }
    }
    none_a_link_to_nothing(lists.iter().copied(), writing, "another of the person's lists")
}

/// Checks that none of the person's lists `ours` is, or leads to, a list
/// other programs read for their defaults. Writing through such a link
/// replaced that list for every desktop. Two checks:
/// - no link among ours names, through any number of links, a file with
///   the name of such a list ([`others_name`]), wherever that file is: in
///   a folder that can't be listed, in a system folder, or in a dotfiles
///   folder another computer links in;
/// - none of ours is one file with a list on the search path
///   ([`others_lists_in`]): kept as a link to it, a hard link, or one
///   name in one real folder.
///
/// When a list in `writing` is to be made, none of those lists may be a
/// link to nothing, which could name it. `config` is the person's config
/// folder and `apps` their applications folder, when they have one.
/// (Theirs may be one file with each other, as `mimeapps.list` kept in
/// both places often is.)
///
/// Where `config` or `apps` can be searched but not listed, the lists
/// other programs read there can't all be seen, so none of ours is
/// written ([`others_lists_in`]).
pub fn apart_from_others(ours: &[&Path], config: &Path, apps: Option<&Path>, writing: &[&Path]) -> io::Result<()> {
    for list in ours {
        leads_to_no_others_list(list)?;
    }
    let theirs = others_lists_in(config, apps, &[&config.join("olo-mimeapps.list")])?;
    for list in ours {
        apart_from_theirs(list, &theirs)?;
    }
    none_a_link_to_nothing(theirs.iter().map(|t| t.path.as_path()), writing, "a list other programs read")
}

/// Checks that Olo's browser offer `offer` in `apps` is not one file with
/// a list other programs read, and, when it is to be made, that none of
/// those is a link to nothing, which could name it ([`others_lists_in`];
/// the offer and the copy for others in `config` are Olo's own). Its
/// links are never written through: the offer replaces or removes the
/// link itself.
fn offer_apart_from_others(config: &Path, apps: &Path, offer: &Path) -> io::Result<()> {
    let theirs = others_lists_in(config, Some(apps), &[&config.join("olo-mimeapps.list"), offer])?;
    apart_from_theirs(offer, &theirs)?;
    none_a_link_to_nothing(theirs.iter().map(|t| t.path.as_path()), &[offer], "a list other programs read")
}

/// The file a list names, through links, if it exists.
fn list_id(list: &Path) -> io::Result<Option<(u64, u64)>> {
    use std::os::unix::fs::MetadataExt as _;
    let m = match std::fs::metadata(list) {
        Ok(m) => m,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        // Near the 40-link limit, stat can report ELOOP on an unchanged
        // chain. Resolve it once as we do when reading the list. Keep
        // the error if we can't identify the file that way either.
        Err(e) if e.raw_os_error() == Some(libc::ELOOP) => list.canonicalize().and_then(std::fs::metadata).map_err(|_| e)?,
        Err(e) => return Err(e),
    };
    Ok(Some((m.dev(), m.ino())))
}

/// Checks that `list` is not one file with any of `theirs`: by its file
/// through links, or by its name in the real folder it is in.
fn apart_from_theirs(list: &Path, theirs: &[Theirs]) -> io::Result<()> {
    let id = list_id(list)?;
    let place = crate::entry_place(list)?;
    if theirs.iter().any(|t| (id.is_some() && t.id == id) || t.place.as_ref() == Some(&place)) {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "one of the person's lists is one file with a list other programs read"));
    }
    Ok(())
}

/// A list other programs read, as it was found: its file's device and
/// inode, through links, and its name in the real folder it is in. Each
/// is None where nothing can be there ([`found`]).
struct Theirs {
    path: PathBuf,
    id: Option<(u64, u64)>,
    place: Option<PathBuf>,
}

/// The lists other programs read for their defaults: those on the search
/// path ([`search_path`]), each `*-mimeapps.list` in `config` but Olo's
/// copy and in `apps` (another desktop's), and Olo's browser offer in
/// `apps`. The search path's are named whether they're there or not, so
/// a link to one not made yet counts, and so do they in a folder that
/// can't be listed. A list at the name of one of `own` (Olo's own: the
/// copy, which is the offer where `config` is `apps`) isn't theirs.
///
/// Err where `config` or `apps` can be searched but not listed (0300,
/// 0100): a desktop's list there, unseen, could be one file with one of
/// Olo's. A folder that can't be reached at all (0000, or under one)
/// holds nothing anyone else running as the person can read, and counts
/// as none.
fn others_lists_in(config: &Path, apps: Option<&Path>, own: &[&Path]) -> io::Result<Vec<Theirs>> {
    let mut paths = search_path(config, apps);
    paths.extend(apps.map(|apps| apps.join("olo-mimeapps.list")));
    for (folder, ours) in [(Some(config), Some("olo-mimeapps.list")), (apps, None)] {
        let Some(folder) = folder else { continue };
        let entries = match std::fs::read_dir(folder) {
            Ok(entries) => entries,
            Err(e) if e.kind() == io::ErrorKind::PermissionDenied => match found(std::fs::symlink_metadata(folder.join("."))) {
                Ok(Some(_)) => {
                    return Err(io::Error::new(
                        io::ErrorKind::PermissionDenied,
                        format!("{} can be searched but not listed, so a list other programs read there could be one file with Olo's", folder.display()),
                    ));
                }
                Ok(None) => continue,
                Err(e) => return Err(e),
            },
            Err(e) if matches!(e.kind(), io::ErrorKind::NotFound | io::ErrorKind::NotADirectory) => continue,
            Err(e) => return Err(e),
        };
        for entry in entries {
            let name = entry?.file_name();
            // (A desktop's name is plain ASCII.)
            let Some(name) = name.to_str() else { continue };
            if name.ends_with("-mimeapps.list") && Some(name) != ours {
                paths.push(folder.join(name));
            }
        }
    }
    let mut own_places = Vec::with_capacity(own.len());
    for list in own {
        own_places.extend(found(crate::entry_place(list))?);
    }
    let mut theirs: Vec<Theirs> = Vec::with_capacity(paths.len());
    for path in paths {
        let place = found(crate::entry_place(&path))?;
        if place.as_ref().is_some_and(|place| own_places.contains(place)) || theirs.iter().any(|t| t.path == path) {
            continue;
        }
        let id = found(list_id(&path))?.flatten();
        theirs.push(Theirs { path, id, place });
    }
    Ok(theirs)
}

/// Whether `name` is the name of a list other programs read for their
/// defaults: `mimeapps.list`, `defaults.list`, or a desktop's
/// `*-mimeapps.list` but Olo's own.
fn others_name(name: &str) -> bool {
    name == "mimeapps.list" || name == "defaults.list" || (name.ends_with("-mimeapps.list") && name != "olo-mimeapps.list")
}

/// Checks that `list`, if it is a link, names no file with the name of a
/// list other programs read ([`others_name`]), nor does any link it leads
/// through. A link is read without listing its folder, so this holds in
/// a folder that can't be listed.
fn leads_to_no_others_list(list: &Path) -> io::Result<()> {
    let mut at = list.to_owned();
    // (As many links as the kernel follows in one path: a 41st is a loop.)
    let mut links = 0;
    loop {
        match found(std::fs::symlink_metadata(&at))? {
            Some(m) if m.file_type().is_symlink() => {}
            _ => return Ok(()),
        }
        if links == 40 {
            return Err(io::Error::from_raw_os_error(libc::ELOOP));
        }
        links += 1;
        let target = std::fs::read_link(&at)?;
        at = at.parent().unwrap_or(Path::new("/")).join(target);
        if at.file_name().and_then(|name| name.to_str()).is_some_and(others_name) {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "one of the person's lists is a link to a list other programs read"));
        }
    }
}

/// What a lookup found: None where nothing can be there (nothing by that
/// name, a file where a folder would be, a folder the person can't look
/// in). No write of theirs can reach such a name, and no program running
/// as them can read it. Any other error is the lookup's.
fn found<T>(looked: io::Result<T>) -> io::Result<Option<T>> {
    match looked {
        Ok(t) => Ok(Some(t)),
        Err(e) if matches!(e.kind(), io::ErrorKind::NotFound | io::ErrorKind::NotADirectory | io::ErrorKind::PermissionDenied) => Ok(None),
        Err(e) => Err(e),
    }
}

/// Whether the lists `a` and `b` are one file ([`files_apart`]).
fn one_file(a: &Path, b: &Path) -> io::Result<bool> {
    Ok(matches!((list_id(a)?, list_id(b)?), (Some(x), Some(y)) if x == y) || crate::entry_place(a)? == crate::entry_place(b)?)
}

/// Checks, when a list in `writing` is to be made (nothing is there yet),
/// that none of `lists` is a link to nothing, which could name it and read
/// it once it's made; `which` says what they are. A list where nothing
/// can be ([`found`]) is none.
fn none_a_link_to_nothing<'a>(lists: impl IntoIterator<Item = &'a Path>, writing: &[&Path], which: &str) -> io::Result<()> {
    let mut making = false;
    for path in writing {
        making |= match std::fs::symlink_metadata(path) {
            Ok(_) => false,
            Err(e) if e.kind() == io::ErrorKind::NotFound => true,
            Err(e) => return Err(e),
        };
    }
    if !making {
        return Ok(());
    }
    for list in lists {
        if !found(std::fs::symlink_metadata(list))?.is_some_and(|m| m.file_type().is_symlink()) {
            continue;
        }
        // (A link into a folder the person can't look in, or through a
        // file, names nothing they could make.)
        match list_id(list) {
            Ok(None) => {
                return Err(io::Error::new(io::ErrorKind::InvalidInput, format!("a list would be made while {which} is a link to nothing")));
            }
            Err(e) if !matches!(e.kind(), io::ErrorKind::NotADirectory | io::ErrorKind::PermissionDenied) => return Err(e),
            _ => {}
        }
    }
    Ok(())
}

impl Choices {
    pub fn read() -> io::Result<Choices> {
        Ok(Choices { choices: Edited::read(choices_file())?, mirror: Edited::read(mirror_file())?, uses_otalk: false })
    }

    /// Makes `handler` the app `mime` opens in (None: Olo's choice again),
    /// for Olo and for other programs.
    pub fn set_default(&mut self, mime: &str, handler: Option<&Handler>) {
        self.uses_otalk |= handler.is_some_and(Handler::is_otalk);
        let ids: Vec<String> = handler.and_then(handler_id).into_iter().collect();
        // Others: the choice, or Olo's own app again.
        let theirs: Vec<String> = if ids.is_empty() { ours(mime).and_then(|b| handler_id(&Handler::Ours(b))).into_iter().collect() } else { ids.clone() };
        self.choices.list(DEFAULTS, mime, &ids);
        self.mirror.list(DEFAULTS, mime, &theirs);
    }

    /// Sets the apps Open With offers for `mime`, in order (none: Olo's
    /// own choice).
    pub fn set_offered(&mut self, mime: &str, handlers: &[Handler]) {
        self.uses_otalk |= handlers.iter().any(Handler::is_otalk);
        let ids: Vec<String> = handlers.iter().filter_map(handler_id).collect();
        self.choices.list(OFFERED, mime, &ids);
    }

    /// Forgets every choice of the person's for `mime`: its app, here and
    /// for other programs, and the apps Open With offers for it.
    pub fn forget(&mut self, mime: &str) {
        self.set_default(mime, None);
        self.set_offered(mime, &[]);
    }

    /// Writes the lists that changed, the choices first, once both are
    /// checked: the choices fit, and the mirror is made to fit with the
    /// person's own lines kept (`fit_mirror`). If the mirror can't be
    /// written, the choices are taken back. A list kept as a link is
    /// written through it, where it was read. Both lists are checked
    /// before either is written (`both_as_read`).
    ///
    /// The lists are checked as read, then held while they're read
    /// again and written (`crate::hold_list_folder`): this edit's lines
    /// go on the lists as they are then, so another edit saved since this
    /// one was read keeps its choices. The choices are read and written
    /// in the folder held, and nowhere else.
    pub fn save(self) -> io::Result<Saved> {
        self.save_with(|| ())
    }

    /// [`Choices::save`], with `after_hold` run once the lists are held
    /// (a test's way in).
    fn save_with(mut self, after_hold: impl FnOnce()) -> io::Result<Saved> {
        both_as_read(&self.choices, &self.mirror, (self.choices.changed(), self.mirror.changed()))?;
        let crate::HeldFolder { lock: _held, place } = crate::hold_list_folder(&self.choices.path, &self.choices.place)?;
        self.choices.place = place;
        after_hold();
        self.choices.rebase()?;
        self.mirror.rebase()?;
        if self.choices.after.len() as u64 > ASSOCIATION_LIMIT {
            return Err(io::ErrorKind::FileTooLarge.into());
        }
        if self.mirror.changed() {
            self.mirror.after = fit_mirror(&self.mirror.after, &self.choices.after)?;
        }
        let (choices, mirror) = (self.choices.changed(), self.mirror.changed());
        both_as_read(&self.choices, &self.mirror, (choices, mirror))?;
        experimental::check_enabled(self.uses_otalk)?;
        if choices {
            self.choices.place = self.choices.write(&self.choices.after)?;
        }
        if mirror {
            match self.mirror.write(&self.mirror.after) {
                Ok(place) => self.mirror.place = place,
                Err(e) => {
                    if choices && let Err(error) = self.choices.take_back(None) {
                        tracing::warn!(path = %self.choices.path.display(), %error, "The default apps chosen were not put back");
                    }
                    forget_handlers();
                    return Err(e);
                }
            }
        }
        forget_handlers();
        Ok(Saved { choices: self.choices, mirror: self.mirror, wrote: (choices, mirror) })
    }
}

/// The person's lists of choices and their copy for other programs, held
/// by one program while it reads and writes them ([`lock_lists`]); let
/// go when dropped.
pub struct ListsHeld {
    _folder: Option<rustix::fd::OwnedFd>,
    /// The choices, and where they are, bound to the folder held.
    choices: PathBuf,
    place: crate::ListPlace,
}

impl ListsHeld {
    /// Whether the choices are still where they were held, in the folder
    /// held: a link to them or above them that names another file now, or
    /// another folder renamed into that one's place (the person's config
    /// folder switched to another profile), is an error.
    pub fn check(&self) -> io::Result<()> {
        self.place.check(&self.choices)
    }

    /// Where `list`, another of the person's lists (their copy for other
    /// programs), is while the lists are held ([`crate::list_place`]):
    /// [`ListsHeld::write`] writes it there or not at all.
    pub fn bind(&self, list: &Path) -> io::Result<BoundList> {
        Ok(BoundList { path: list.to_owned(), place: crate::list_place(list)? })
    }

    /// Writes `bytes` as `list`, as Default Apps writes the person's lists
    /// ([`crate::replace_listed_file`]): one kept as a link (in a dotfiles
    /// folder) through it, to the regular file it names, so the link
    /// stays. Right before it's published, `check` must pass, the choices
    /// must be where they were held ([`ListsHeld::check`]) and `list`
    /// where it was bound, in the folder it was in then (not another
    /// profile's); else what was there stays, and that's the error. A link
    /// to what isn't a regular file is an error too.
    pub fn write(&self, list: &BoundList, bytes: &[u8], check: impl FnOnce() -> io::Result<()>) -> io::Result<()> {
        crate::replace_listed_file_checked(&list.path, bytes, &list.place, || check().and_then(|()| self.check())).map(|_| ())
    }
}

/// One of the person's lists and where it was while their lists were
/// held ([`ListsHeld::bind`]).
pub struct BoundList {
    path: PathBuf,
    place: crate::ListPlace,
}

/// Holds the person's lists of choices, `choices` and their copy for
/// other programs, while a program reads the one and writes the other
/// (olo-session at sign-in): Default Apps' saves and undos wait for it,
/// and it for them. They're held on the folder `choices` is in, made if
/// it isn't there, once `choices` is checked to be where it is now
/// (`crate::hold_list_folder`).
pub fn lock_lists(choices: &Path) -> io::Result<ListsHeld> {
    let held = crate::hold_list_folder(choices, &crate::list_place(choices)?)?;
    Ok(ListsHeld { _folder: held.lock, choices: choices.to_owned(), place: held.place })
}

/// What a [`Choices::save`] wrote, to put back if what's saved after it
/// can't be (Default Apps' own kinds).
#[must_use]
pub struct Saved {
    choices: Edited,
    mirror: Edited,
    // Which of the two the save wrote.
    wrote: (bool, bool),
}

impl Saved {
    /// Takes back what the save wrote: whole if nothing else wrote since,
    /// else only its own types' lines, so a choice another program made in
    /// between stays. A list it made, unchanged since, goes. The choices go
    /// first, then the mirror, made to fit against the choices as they are
    /// then, read in the folder held. If the choices can't be taken back,
    /// or read again, the mirror stays as it is, so the two still agree. Both lists are checked before either is
    /// written (`both_as_read`), before they're held and again once they
    /// are; a save that wrote neither has nothing to take back.
    pub fn undo(self) -> io::Result<()> {
        self.undo_with(|| ())
    }

    /// [`Saved::undo`], with `after_hold` run once the lists are held (a
    /// test's way in).
    fn undo_with(mut self, after_hold: impl FnOnce()) -> io::Result<()> {
        let (choices, mirror) = self.wrote;
        if !choices && !mirror {
            return Ok(());
        }
        both_as_read(&self.choices, &self.mirror, self.wrote)?;
        let crate::HeldFolder { lock: _held, place } = crate::hold_list_folder(&self.choices.path, &self.choices.place)?;
        self.choices.place = place;
        after_hold();
        // (Again: a list may have moved while the hold waited.)
        both_as_read(&self.choices, &self.mirror, self.wrote)?;
        let undone = if choices { self.choices.take_back(None) } else { Ok(()) }.and_then(|()| {
            if !mirror {
                return Ok(());
            }
            // (Read where they're held: choices that can't be read leave
            // the mirror as it is, since it would be fitted against none.)
            let choices_now = read_list_for_edit(&self.choices.place.path)?;
            self.choices.check_link()?;
            self.mirror.take_back(Some(choices_now.as_deref().unwrap_or_default()))
        });
        forget_handlers();
        undone
    }
}

/// The apps Open With offers for `mime`, in order, as the person set
/// them (none: Olo's own choice, [`handlers_for`]).
pub fn set_offered(mime: &str, handlers: &[Handler]) -> io::Result<()> {
    experimental::check_enabled(handlers.iter().any(Handler::is_otalk))?;
    let ids: Vec<String> = handlers.iter().filter_map(handler_id).collect();
    // (Checked before its folder is made or held, and again once read.)
    lists_apart(&[&choices_file()])?;
    let held = lock_lists(&choices_file())?;
    let mut choices = Edited::read_at(held.choices.clone(), held.place.clone())?;
    choices.list(OFFERED, mime, &ids);
    if choices.after.len() as u64 > ASSOCIATION_LIMIT {
        return Err(io::ErrorKind::FileTooLarge.into());
    }
    lists_apart(&[&choices.path])?;
    choices.write(&choices.after)?;
    forget_handlers();
    Ok(())
}

/// Whether the person set which apps Open With offers for `mime`.
pub fn is_offered_set(mime: &str) -> bool {
    reference::read_text(&choices_file(), ASSOCIATION_LIMIT).is_some_and(|t| !listed(&t, OFFERED, mime).is_empty())
}

/// How many apps Open With offers at most.
const OFFER: usize = 8;

// Olo's built-in openers were added above. Installed OTalk apps have
// their own file handlers and appear only as desktop entries.
fn offer_entry(entry: &DesktopEntry) -> bool {
    !entry.no_display && (!entry.id.starts_with("olo.") || entry.is_otalk())
}

/// The apps Open With offers for `mime`: as the person set them, else a
/// curated few: the one it opens in, Olo's own that open it, then those
/// whose desktop entries say they open it (or a broader kind of it), by
/// name; never a long list. Reads files: off the UI thread, or through
/// [`offer_cached`].
pub fn handlers_for(mime: &str) -> Vec<Handler> {
    let mut out: Vec<Handler> = Vec::new();
    let add = |h: Handler, out: &mut Vec<Handler>| {
        let id = handler_id(&h);
        if !out.iter().any(|o| handler_id(o) == id) {
            out.push(h);
        }
    };
    if let Some(text) = reference::read_text(&choices_file(), ASSOCIATION_LIMIT) {
        let set = listed(&text, OFFERED, mime);
        if !set.is_empty() {
            for h in set.iter().filter_map(|id| handler_of_id(id)) {
                add(h, &mut out);
            }
            return out;
        }
    }
    if let Some(h) = handler(mime) {
        add(h, &mut out);
    }
    for bin in ours_for(mime).into_iter().filter(|b| find_program(b).is_some()) {
        add(Handler::Ours(bin), &mut out);
    }
    let mut types = vec![mime.to_owned()];
    types.extend(ancestors(mime));
    let all = desktop_entry::all_cached();
    let mut claimed: Vec<(usize, &DesktopEntry)> =
        all.iter().filter(|e| offer_entry(e) && e.exec.is_some()).filter_map(|e| types.iter().position(|t| e.mime_types.contains(t)).map(|k| (k, e))).collect();
    claimed.sort_by_key(|(k, e)| (*k, e.name.to_lowercase()));
    for (_, e) in claimed {
        add(Handler::Entry(Box::new(e.clone())), &mut out);
    }
    out.truncate(OFFER);
    out
}

/// What Open With offers for a kind, worked out: the id of the app it
/// opens in, and the apps offered.
#[derive(Debug, Clone, Default)]
pub struct Offer {
    pub default: Option<String>,
    pub handlers: Vec<Handler>,
}

/// Every app that can open files, for Open With ▸ Other…: Olo's that
/// open others' files, then every installed app's desktop entry (shown in
/// menus, whose command takes files), by name. Reads files: off the UI
/// thread.
pub fn every_app() -> Vec<Handler> {
    let mut out: Vec<Handler> = OPENERS.iter().map(|(bin, _)| *bin).filter(|b| find_program(b).is_some()).map(Handler::Ours).collect();
    let all = desktop_entry::all_cached();
    let mut entries: Vec<&DesktopEntry> = all.iter().filter(|e| offer_entry(e) && e.takes_files()).collect();
    entries.sort_by_key(|e| e.name.to_lowercase());
    out.extend(entries.into_iter().map(|e| Handler::Entry(Box::new(e.clone()))));
    out
}

/// What an offer was worked out from: the person's choices (which file,
/// when its text or its permissions last changed, how long it is) and
/// the applications installed, by when each last changed.
type Stamp = (Option<crate::FileStamp>, Vec<Option<std::time::SystemTime>>);
type Offers = Mutex<std::collections::HashMap<String, (Stamp, Offer)>>;
static OFFERS: std::sync::OnceLock<Offers> = std::sync::OnceLock::new();

fn offer_stamp() -> Stamp {
    (crate::file_stamp(&choices_file()), desktop_entry::stamps())
}

/// [`handlers_for`] (and the default) as last worked out by [`warm`], if
/// it was and still holds (the choices changed since, here or in
/// another app, or an app was installed or removed: it doesn't): what a
/// menu built on the UI thread offers. A few `stat`s. None: to work out
/// ([`offer`]).
pub fn offer_cached(mime: &str) -> Option<Offer> {
    let stamp = offer_stamp();
    OFFERS.get_or_init(Default::default).lock().unwrap().get(mime).filter(|(s, _)| *s == stamp).map(|(_, o)| o.clone())
}

/// What Open With offers for `mime`: as kept, else worked out now and
/// kept (0.1 to 0.2 ms once the desktop entries are read, 6 ms the first
/// time in a program or after an app is installed).
pub fn offer(mime: &str) -> Offer {
    if let Some(o) = offer_cached(mime) {
        return o;
    }
    let stamp = offer_stamp();
    let offer = Offer { default: handler(mime).as_ref().and_then(handler_id), handlers: handlers_for(mime) };
    OFFERS.get_or_init(Default::default).lock().unwrap().insert(mime.to_owned(), (stamp, offer.clone()));
    offer
}

/// Work out what Open With offers for the kinds in `mimes` (a folder's:
/// off the UI thread), so a menu finds them at once.
pub fn warm(mimes: impl IntoIterator<Item = String>) {
    for m in mimes {
        offer(&m);
    }
}

/// The kind Open With goes by for a file named `name` (by its name
/// alone: no reading it, as a menu needs), or a folder.
pub fn kind_of(name: &str, is_dir: bool) -> String {
    if is_dir { "inode/directory".to_owned() } else { mime::from_name(name).unwrap_or_else(|| "application/octet-stream".to_owned()) }
}

/// The person changed a choice: what was worked out is worked out again.
fn forget_handlers() {
    if let Some(o) = OFFERS.get() {
        o.lock().unwrap().clear();
    }
    if let Some(c) = HANDLERS.get() {
        c.lock().unwrap().clear();
    }
}

type Handlers = Mutex<std::collections::HashMap<String, (std::time::Instant, (Option<crate::FileStamp>, u64), Option<Handler>)>>;
static HANDLERS: std::sync::OnceLock<Handlers> = std::sync::OnceLock::new();

/// [`handler`], remembered per type for a while (it reads many files),
/// and until the person's choices change (here or in another app, by
/// any change to the file: [`crate::FileStamp`]).
pub fn handler_cached(mime: &str) -> Option<Handler> {
    const FRESH: std::time::Duration = std::time::Duration::from_secs(30);
    let stamp = (crate::file_stamp(&choices_file()), experimental::generation());
    let cache = HANDLERS.get_or_init(Default::default);
    if let Some((at, s, h)) = cache.lock().unwrap().get(mime)
        && at.elapsed() < FRESH
        && *s == stamp
    {
        return h.clone();
    }
    let h = handler(mime);
    cache.lock().unwrap().insert(mime.to_owned(), (std::time::Instant::now(), stamp, h.clone()));
    h
}

/// The command line for `entry` opening `target`, with the Exec field codes
/// (%f %F %u %U %i %c %k) expanded. Arguments are passed as-is, never
/// through a shell.
pub fn command_line(entry: &DesktopEntry, target: &Target) -> Option<Vec<OsString>> {
    command_line_for(entry, entry.exec.as_ref()?, Some(target), false)
}

/// The command line that starts `entry` with nothing to open (Deskbar's
/// launch, a login item): the field codes dropped, quoting kept.
pub fn launch_line(entry: &DesktopEntry) -> Option<Vec<OsString>> {
    command_line_for(entry, entry.exec.as_ref()?, None, false)
}

/// [`launch_line`] for `exec`, the command of one of `entry`'s actions:
/// its field codes expanded from `entry` (`%c` its name, `%k` its file).
pub(crate) fn launcher_line(entry: &DesktopEntry, exec: &str) -> Option<Vec<OsString>> {
    command_line_for(entry, exec, None, true)
}

fn command_line_for(entry: &DesktopEntry, exec: &str, target: Option<&Target>, launcher: bool) -> Option<Vec<OsString>> {
    if !entry.visible() {
        return None;
    }
    let (as_file, as_url): (Option<OsString>, Option<OsString>) = match target {
        Some(Target::Path(p)) => (Some(p.clone().into_os_string()), Some(path_to_file_url(p))),
        Some(Target::Url(u)) => (Some(u.into()), Some(u.into())),
        None => (None, None),
    };
    // Count before copying each expansion. A short Exec can repeat a
    // long name or icon many times. The complete warning must fit too.
    let mut argv: Vec<OsString> = Vec::new();
    // Reserve the wrapper's words and spaces, but wrap only a real program.
    let limit = if entry.terminal { 254 } else { 256 };
    let mut left = 8192usize - if entry.terminal { "olo-terminal -e ".len() } else { 0 };
    let mut push = |word: &std::ffi::OsStr| -> Option<()> {
        if launcher {
            if argv.len() >= limit || word.len() > left {
                return None;
            }
            left = left.checked_sub(crate::launcher::bounded_word(word, left)?.len() + usize::from(!argv.is_empty()))?;
        }
        argv.push(word.to_owned());
        Some(())
    };
    let mut used = false;
    for word in split_limited(exec, if launcher { 256 } else { usize::MAX })? {
        match word.as_str() {
            "%f" | "%F" => {
                if let Some(file) = as_file.as_deref() {
                    push(file)?;
                }
                used = true;
            }
            "%u" | "%U" => {
                if let Some(url) = as_url.as_deref() {
                    push(url)?;
                }
                used = true;
            }
            "%i" => {
                if let Some(icon) = &entry.icon {
                    push("--icon".as_ref())?;
                    push(icon.as_ref())?;
                }
            }
            "%c" => push(entry.name.as_ref())?,
            "%k" => push(entry.path.as_os_str())?,
            "%%" => push("%".as_ref())?,
            w if w.len() == 2 && w.starts_with('%') => {}
            w => push(w.replace("%%", "%").as_ref())?,
        }
    }
    if !used && let Some(file) = as_file.as_deref() {
        push(file)?;
    }
    if argv.first()?.is_empty() {
        return None;
    }
    if entry.terminal {
        argv.splice(..0, ["olo-terminal".into(), "-e".into()]);
    }
    Some(argv)
}

/// Expand a desktop entry's `Exec` line for a multi-path batch (`%F` / `%U`),
/// splicing every path directly at the actual field-code token while walking
/// parsed Exec words (so literal flags matching a path or escaped `%%U` tokens
/// never confuse placement or format). Returns `None` if `entry` has no Exec
/// line or does not contain a `%F`/`%U` multi-file placeholder.
fn command_line_for_many(entry: &DesktopEntry, paths: &[PathBuf]) -> Option<Vec<OsString>> {
    let exec = entry.exec.as_ref()?;
    let words = split_exec(exec);
    if !words.iter().any(|w| matches!(w.as_str(), "%F" | "%U")) {
        return None;
    }
    let mut argv = Vec::new();
    for word in words {
        match word.as_str() {
            "%F" => argv.extend(paths.iter().map(|p| p.clone().into_os_string())),
            "%U" => argv.extend(paths.iter().map(|p| path_to_file_url(p))),
            "%f" => {
                if let Some(first) = paths.first() {
                    argv.push(first.clone().into_os_string());
                }
            }
            "%u" => {
                if let Some(first) = paths.first() {
                    argv.push(path_to_file_url(first));
                }
            }
            "%i" => {
                if let Some(icon) = &entry.icon {
                    argv.push("--icon".into());
                    argv.push(icon.into());
                }
            }
            "%c" => argv.push(entry.name.clone().into()),
            "%k" => argv.push(entry.path.clone().into_os_string()),
            "%%" => argv.push("%".into()),
            w if w.len() == 2 && w.starts_with('%') => {}
            w => argv.push(w.replace("%%", "%").into()),
        }
    }
    if entry.terminal {
        let mut t: Vec<OsString> = vec!["olo-terminal".into(), "-e".into()];
        t.extend(argv);
        argv = t;
    }
    (!argv.is_empty()).then_some(argv)
}

/// Reject non-UTF-8 arguments before spawning an Olo binary (including via a
/// `Terminal=true` or `olo.*.desktop` entry), since Olo apps read `std::env::args()`.
pub(crate) fn check_ours_utf8_argv(argv: &[OsString]) -> io::Result<()> {
    if argv.first().is_some_and(|p| crate::scope::ours(p)) && argv.iter().any(|a| a.to_str().is_none()) {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "Olo applications cannot open a non-UTF-8 path"));
    }
    Ok(())
}

/// Split an Exec value into words, honouring its double quotes and
/// backslash escapes.
pub(crate) fn split_exec(exec: &str) -> Vec<String> {
    split_limited(exec, usize::MAX).unwrap()
}

fn split_limited(exec: &str, limit: usize) -> Option<Vec<String>> {
    let mut words = Vec::new();
    let mut cur = String::new();
    let (mut quoted, mut escaped, mut any) = (false, false, false);
    for ch in exec.chars() {
        if escaped {
            cur.push(ch);
            escaped = false;
        } else if ch == '\\' {
            escaped = true;
        } else if ch == '"' {
            quoted = !quoted;
            any = true;
        } else if ch.is_whitespace() && !quoted {
            if any || !cur.is_empty() {
                if words.len() >= limit {
                    return None;
                }
                words.push(std::mem::take(&mut cur));
            }
            any = false;
        } else {
            cur.push(ch);
        }
    }
    if any || !cur.is_empty() {
        words.push(cur);
    }
    (words.len() <= limit).then_some(words)
}

enum OpenPlan {
    Direct(Vec<OsString>),
    DesktopEntry { argv: Vec<OsString>, entry: Box<DesktopEntry> },
}

fn resolve_open_plan(target: &Target) -> io::Result<OpenPlan> {
    resolve_open_plan_with(target, handler_cached)
}

fn resolve_open_plan_with<F>(target: &Target, lookup: F) -> io::Result<OpenPlan>
where
    F: FnOnce(&str) -> Option<Handler>,
{
    let owned;
    let target = match target {
        Target::Url(u) if is_file_scheme(u) => match parse_local_file_url(u) {
            Some(p) => {
                owned = Target::Path(p);
                &owned
            }
            None => return Err(io::Error::new(io::ErrorKind::InvalidInput, format!("invalid or non-local file URI: {u}"))),
        },
        other => other,
    };
    let mime = target.mime();
    match lookup(&mime) {
        Some(Handler::Ours(bin)) => {
            let arg: OsString = match target {
                Target::Path(p) => {
                    if p.to_str().is_none() {
                        return Err(io::Error::new(io::ErrorKind::InvalidInput, format!("{bin} cannot open a non-UTF-8 path")));
                    }
                    p.clone().into()
                }
                Target::Url(u) => u.into(),
            };
            Ok(OpenPlan::Direct(vec![find_program(bin).map(PathBuf::into_os_string).unwrap_or_else(|| bin.into()), arg]))
        }
        Some(Handler::Entry(e)) => {
            let argv = command_line(&e, target).ok_or_else(|| io::Error::other(format!("{} has no Exec line", e.name)))?;
            check_ours_utf8_argv(&argv)?;
            Ok(OpenPlan::DesktopEntry { argv, entry: e })
        }
        None => Err(io::Error::new(io::ErrorKind::NotFound, format!("no application opens {mime}"))),
    }
}

/// Open `target` with its handler, detached from us.
pub fn open(target: &Target) -> io::Result<()> {
    open_activated(target, |_| None)
}

/// The caller supplies a fresh token only for an explicit launch.
pub type Activation = fn(&DesktopEntry) -> Option<LaunchToken>;

pub struct LaunchToken {
    pub token: String,
    /// Called while the child still owns its PID, even if it already exited.
    pub started: Box<dyn FnOnce(u32)>,
}

pub fn open_activated(target: &Target, activate: Activation) -> io::Result<()> {
    open_activated_in(target, activate, None)
}

/// A short-lived launcher can wait for its scope requests after opening all targets.
pub fn open_activated_in(target: &Target, activate: Activation, scopes: Option<&mut crate::scope::Pending>) -> io::Result<()> {
    match resolve_open_plan(target)? {
        OpenPlan::Direct(argv) => spawn(&argv),
        OpenPlan::DesktopEntry { argv, entry } => spawn_entry_in(&argv, &entry, activate, false, scopes),
    }
}

/// Open `paths` with `handler` (dropped on an app in Deskbar): ours get
/// them all as arguments; a desktop entry gets them all at once if its
/// Exec takes several (%F %U), else is started once for each.
pub fn open_with(handler: &Handler, paths: &[PathBuf]) -> io::Result<()> {
    open_with_activated(handler, paths, |_| None)
}

pub fn open_with_activated(handler: &Handler, paths: &[PathBuf], activate: Activation) -> io::Result<()> {
    if paths.is_empty() {
        return Ok(());
    }
    match handler {
        Handler::Ours(bin) => {
            if paths.iter().any(|p| p.to_str().is_none()) {
                return Err(io::Error::new(io::ErrorKind::InvalidInput, format!("{bin} cannot open a non-UTF-8 path")));
            }
            let mut argv = vec![find_program(bin).map(PathBuf::into_os_string).unwrap_or_else(|| bin.into())];
            argv.extend(paths.iter().map(|p| p.clone().into_os_string()));
            spawn(&argv)
        }
        Handler::Entry(e) => {
            experimental::check_enabled(e.is_otalk())?;
            if let Some(argv) = command_line_for_many(e, paths) {
                check_ours_utf8_argv(&argv)?;
                spawn_entry(&argv, e, activate, false)
            } else {
                for p in paths {
                    let argv = command_line(e, &Target::Path(p.clone())).ok_or_else(|| io::Error::other(format!("{} has no Exec line", e.name)))?;
                    check_ours_utf8_argv(&argv)?;
                    spawn_entry(&argv, e, activate, false)?;
                }
                Ok(())
            }
        }
    }
}

/// Run `argv` in its own session and reap it when it exits.
pub fn spawn(argv: &[OsString]) -> io::Result<()> {
    crate::reap_child(spawn_child(argv, None, &[])?);
    Ok(())
}

/// Run `argv` as [`spawn`] does and wait up to `at_most` for it to exit.
/// None: it still runs, and is reaped when it exits. Call this on a
/// worker. A launch handed to a copy that already runs exits within
/// moments, and so does one its program refuses.
pub fn spawn_watched(argv: &[OsString], at_most: std::time::Duration) -> io::Result<Option<std::process::ExitStatus>> {
    let mut child = spawn_child(argv, None, &[])?;
    let (exited, exit) = std::sync::mpsc::channel();
    std::thread::spawn(move || exited.send(child.wait()));
    exit.recv_timeout(at_most).map_or(Ok(None), |status| status.map(Some))
}

/// Run `argv` for desktop entry `app_id`, detached, in a scope of its own
/// (`scope`; not Olo's own programs).
pub fn spawn_app(argv: &[OsString], app_id: &str) -> io::Result<()> {
    spawn_scoped(argv, app_id, None, &[], experimental::is_otalk_id(app_id), None)
}

/// [`spawn_app`] for a login item, which this process starts as the
/// session. The program can ask [`crate::started_at_login`].
pub fn spawn_login_item(argv: &[OsString], app_id: &str) -> io::Result<()> {
    let session = std::process::id().to_string();
    spawn_scoped(argv, app_id, None, &[(crate::LOGIN_ITEM, &session)], experimental::is_otalk_id(app_id), None)
}

/// Launch the expanded desktop command directly. A terminal entry
/// starts a shell or a command in Terminal with no launch token.
pub fn spawn_entry(argv: &[OsString], entry: &DesktopEntry, activate: Activation, new_instance: bool) -> io::Result<()> {
    spawn_entry_in(argv, entry, activate, new_instance, None)
}

fn spawn_entry_in(argv: &[OsString], entry: &DesktopEntry, activate: Activation, new_instance: bool, scopes: Option<&mut crate::scope::Pending>) -> io::Result<()> {
    let otalk = entry.is_otalk();
    experimental::check_enabled(otalk)?;
    if entry.terminal {
        return spawn(argv);
    }
    let copy: &[_] = if new_instance { &[(crate::NEW_INSTANCE, "1")] } else { &[] };
    spawn_scoped(argv, &entry.id, activate(entry), copy, otalk, scopes)
}

fn spawn_scoped(argv: &[OsString], app_id: &str, launch: Option<LaunchToken>, env: &[(&str, &str)], otalk: bool, scopes: Option<&mut crate::scope::Pending>) -> io::Result<()> {
    // Asking for an activation token can take long enough for a setting to change.
    experimental::check_enabled(otalk)?;
    let child = spawn_child(argv, launch.as_ref(), env)?;
    if let Some(launch) = launch {
        (launch.started)(child.id());
    }
    if !app_id.is_empty() && argv.first().is_some_and(|p| !crate::scope::ours(p)) {
        crate::scope::place_child(child, app_id, scopes);
    } else {
        crate::reap_child(child);
    }
    Ok(())
}

fn spawn_child(argv: &[OsString], launch: Option<&LaunchToken>, env: &[(&str, &str)]) -> io::Result<std::process::Child> {
    let (program, args) = argv.split_first().ok_or_else(|| io::Error::other("empty command"))?;
    let mut c = std::process::Command::new(program);
    crate::detach(&mut c, Some(program));
    if let Some(launch) = launch {
        c.env("XDG_ACTIVATION_TOKEN", &launch.token);
    }
    c.args(args).envs(env.iter().copied()).spawn()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{fs, os::unix::fs::symlink};

    const FIXTURE_KIND: &str = "application/x-olo-default-app-fixture";
    const OTHER_CHOICE: &[u8] = b"[Default Applications]\nimage/png=other.desktop;\n";

    #[test]
    fn a_recording_project_opens_in_its_registered_editor_while_wav_still_uses_viewer() {
        crate::in_environment(
            &["sound project"],
            |_, root| {
                let mut env = crate::private_env(root);
                env.push(("PATH", root.join("bin").into()));
                env.push(("XDG_DATA_DIRS", root.join("other").into()));
                env.push(("XDG_CONFIG_DIRS", root.join("etc").into()));
                env
            },
            |_, root| {
                let apps = root.join("home/.local/share/applications");
                fs::create_dir_all(&apps).unwrap();
                fs::create_dir_all(root.join("bin")).unwrap();
                symlink(std::env::current_exe().unwrap(), root.join("bin/olo-viewer")).unwrap();
                fs::write(
                    apps.join("olo.otalk.recorder.desktop"),
                    "[Desktop Entry]\nType=Application\nName=Sound Recorder\nExec=otalk open recorder %F\nMimeType=audio/x-olo-recorder;audio/x-wav;\nX-Olo-Otalk=olo.otalk.recorder\n",
                )
                .unwrap();
                let file = root.join("Harbor trip.olorec");
                fs::write(&file, b"OLREC1\r\n").unwrap();
                let project = Target::Path(file.clone());
                experimental::set_otalk_enabled(true);
                let OpenPlan::DesktopEntry { argv, entry } = resolve_open_plan(&project).unwrap() else { panic!("Viewer claimed a recording project") };
                assert_eq!(entry.name, "Sound Recorder");
                assert_eq!(argv.last(), Some(&file.into_os_string()));
                assert!(matches!(handler("audio/x-wav"), Some(Handler::Ours("olo-viewer"))));
                experimental::set_otalk_enabled(false);
                assert!(resolve_open_plan(&project).is_err());
            },
        );
    }

    #[test]
    fn looking_up_a_choice_skips_a_fifo_list() {
        crate::in_private_config(&["FIFO choices"], |_, _| {
            let path = choices_file();
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            crate::open_tests::fifo(&path);
            assert!(!is_chosen(FIXTURE_KIND));
        });
    }

    #[test]
    fn looking_up_a_handler_reaches_the_next_list_after_a_fifo() {
        crate::in_private_config(&["FIFO mimeapps.list"], |_, root| {
            let config = root.join("config");
            fs::create_dir_all(&config).unwrap();
            crate::open_tests::fifo(&config.join("mimeapps.list"));
            let apps = root.join("home/.local/share/applications");
            fs::create_dir_all(&apps).unwrap();
            fs::write(apps.join("olo-test-handler.desktop"), "[Desktop Entry]\nType=Application\nName=Test handler\nExec=/bin/true %F\n").unwrap();
            fs::write(apps.join("mimeapps.list"), format!("{DEFAULTS}\n{FIXTURE_KIND}=olo-test-handler.desktop;\n")).unwrap();
            assert_eq!(handler(FIXTURE_KIND).as_ref().and_then(handler_id).as_deref(), Some("olo-test-handler.desktop"));
        });
    }

    #[test]
    fn a_bad_default_apps_mirror_preserves_both_inputs() {
        crate::in_private_config(&["invalid mirror"], |_, root| {
            let choice = choices_file();
            let others = root.join("config/olo-mimeapps.list");
            let invalid = b"[Default Applications]\ntext/plain=\xff.desktop;\n";
            fs::create_dir_all(choice.parent().unwrap()).unwrap();
            fs::write(&choice, OTHER_CHOICE).unwrap();
            fs::write(&others, invalid).unwrap();
            let result = set_default(FIXTURE_KIND, Some(&Handler::Ours("olo-viewer")));
            let observed = (result.as_ref().err().map(io::Error::kind), fs::read(choice).unwrap() == OTHER_CHOICE, fs::read(others).unwrap() == invalid);
            assert_eq!(observed, (Some(io::ErrorKind::InvalidData), true, true));
        });
    }

    /// A default the mirror can't take, with only the person's own lines
    /// left in it, changes neither list.
    #[test]
    fn a_default_that_would_make_the_mirror_too_large_preserves_both_inputs() {
        crate::in_private_config(&["mirror output limit"], |_, root| {
            let choice = choices_file();
            let others = root.join("config/olo-mimeapps.list");
            fs::create_dir_all(choice.parent().unwrap()).unwrap();
            fs::write(&choice, OTHER_CHOICE).unwrap();
            // The line for the type the person chose (image/png) fills it.
            let mut mirror = b"[Default Applications]\nimage/png=".to_vec();
            mirror.resize((4 << 20) - 2, b'x');
            mirror.extend(b";\n");
            fs::write(&others, &mirror).unwrap();
            let result = set_default(FIXTURE_KIND, Some(&Handler::Ours("olo-viewer")));
            let observed = (result.as_ref().err().map(io::Error::kind), fs::read(&choice).unwrap() == OTHER_CHOICE, fs::read(&others).unwrap() == mirror);
            assert_eq!(observed, (Some(io::ErrorKind::FileTooLarge), true, true));
        });
    }

    #[test]
    fn editing_offers_preserves_invalid_choices_and_dangling_links() {
        crate::in_private_config(&["unreadable offers"], |_, _| {
            let path = choices_file();
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            let invalid = b"[Open With]\nimage/png=\xff.desktop;\n";
            fs::write(&path, invalid).unwrap();
            let hands = [Handler::Ours("olo-viewer")];
            let invalid_edit = set_offered(FIXTURE_KIND, &hands);
            let same_bytes = fs::read(&path).unwrap() == invalid;
            fs::remove_file(&path).unwrap();
            symlink("absent.list", &path).unwrap();
            let dangling_edit = set_offered(FIXTURE_KIND, &hands);
            let same_link = fs::read_link(&path).is_ok_and(|p| p == Path::new("absent.list"));
            assert_eq!(
                (invalid_edit.as_ref().err().map(io::Error::kind), same_bytes, dangling_edit.as_ref().err().map(io::Error::kind), same_link),
                (Some(io::ErrorKind::InvalidData), true, Some(io::ErrorKind::NotFound), true)
            );
        });
    }

    fn check_config_fallback(value: &str) {
        crate::in_private_config_with(
            &[value],
            |case, _| PathBuf::from(case),
            |case, root| {
                let home = root.join("home/.config");
                let other = Path::new(case);
                let choices = home.join("olo/default-apps.list");
                let mirror = home.join("olo-mimeapps.list");
                fs::create_dir_all(choices.parent().unwrap()).unwrap();
                fs::write(&choices, OTHER_CHOICE).unwrap();
                fs::write(&mirror, OTHER_CHOICE).unwrap();
                set_default(FIXTURE_KIND, Some(&Handler::Ours("olo-viewer"))).unwrap();
                for path in [choices, mirror] {
                    let text = fs::read_to_string(path).unwrap();
                    assert_eq!(listed(&text, DEFAULTS, FIXTURE_KIND), ["olo.viewer.desktop"]);
                    assert_eq!(listed(&text, DEFAULTS, "image/png"), ["other.desktop"]);
                }
                assert!(!other.join("olo/default-apps.list").exists());
                assert!(!other.join("olo-mimeapps.list").exists());
            },
        );
    }

    #[test]
    fn relative_config_home_keeps_associations_under_home() {
        check_config_fallback("relative");
    }

    #[test]
    fn empty_config_home_keeps_associations_under_home() {
        check_config_fallback("");
    }

    #[test]
    fn publishing_the_browser_offer_leaves_the_old_temporary_file_alone() {
        let dir = crate::test_dir::new("browser-offer-");
        let apps = dir.path();
        let chrome = apps.join(CHROME_ENTRY);
        let old = apps.join(".olo-mimeapps.list.new");
        fs::write(&chrome, "").unwrap();
        fs::write(&old, "keep this file").unwrap();
        assert!(offer_browser(apps).unwrap());
        assert_eq!(fs::read_to_string(&old).as_deref().ok(), Some("keep this file"));
        let list = apps.join("olo-mimeapps.list");
        assert_eq!(defaults_in(&fs::read_to_string(&list).unwrap(), "text/html"), [CHROME_ENTRY]);
        assert!(!offer_browser(apps).unwrap());
        fs::remove_file(chrome).unwrap();
        assert!(offer_browser(apps).unwrap());
        assert!(!list.exists());
    }

    #[test]
    fn publishing_the_browser_offer_leaves_the_old_temporary_fifo_alone() {
        use std::os::unix::fs::FileTypeExt;

        crate::in_private_config(&["FIFO browser temporary file"], |_, root| {
            fs::write(root.join(CHROME_ENTRY), "").unwrap();
            let old = root.join(".olo-mimeapps.list.new");
            crate::open_tests::fifo(&old);
            assert!(offer_browser(root).unwrap());
            assert!(old.symlink_metadata().unwrap().file_type().is_fifo());
        });
    }

    fn check_bad_browser_offers(chrome: bool) {
        use std::os::unix::fs::FileTypeExt;

        enum Input<'a> {
            File(&'a [u8]),
            Fifo,
            DanglingLink,
        }

        crate::in_private_config(&["unreadable browser offers"], |_, root| {
            let invalid = b"[Default Applications]\ntext/html=\xff.desktop;\n";
            let oversized = vec![b' '; ASSOCIATION_LIMIT as usize + 1];
            let inputs = [("invalid", Input::File(invalid)), ("fifo", Input::Fifo), ("dangling", Input::DanglingLink), ("oversized", Input::File(&oversized))];
            let mut observed = Vec::new();
            for (name, input) in inputs {
                let apps = root.join(name);
                fs::create_dir(&apps).unwrap();
                if chrome {
                    fs::write(apps.join(CHROME_ENTRY), "[Desktop Entry]\nType=Application\nName=Google Chrome\n").unwrap();
                }
                let path = apps.join("olo-mimeapps.list");
                match &input {
                    Input::File(bytes) => fs::write(&path, bytes).unwrap(),
                    Input::Fifo => crate::open_tests::fifo(&path),
                    Input::DanglingLink => symlink("missing.list", &path).unwrap(),
                }
                let result = offer_browser(&apps);
                let preserved = match input {
                    Input::File(bytes) => fs::read(&path).is_ok_and(|actual| actual == bytes),
                    Input::Fifo => path.symlink_metadata().is_ok_and(|m| m.file_type().is_fifo()),
                    Input::DanglingLink => fs::read_link(&path).is_ok_and(|target| target == Path::new("missing.list")),
                };
                observed.push((name, result, preserved));
            }
            assert!(observed.iter().all(|(_, result, preserved)| matches!(result, Ok(false)) && *preserved), "{observed:?}");
        });
    }

    #[test]
    fn installing_chrome_preserves_unreadable_browser_offers() {
        check_bad_browser_offers(true);
    }

    #[test]
    fn removing_chrome_preserves_unreadable_browser_offers() {
        check_bad_browser_offers(false);
    }

    #[test]
    fn desktop_children_keep_olos_log_and_only_requested_copies() {
        use std::process::Command;

        // Give the launcher its own PATH and inherited flag without
        // changing the environment of any other test.
        const PROBE: &str = "OLO_TEST_DESKTOP_CHILD";
        const SEARCH: &str = "/person/bin:/other tools";
        const TEST: &str = "open::tests::desktop_children_keep_olos_log_and_only_requested_copies";
        let exe = std::env::current_exe().unwrap();
        if let Some(dir) = std::env::var_os(PROBE) {
            // Read the environment in the child itself. Under SSH a shell
            // can read ~/.bashrc and change PATH before it reports it.
            let invoked = PathBuf::from(std::env::args_os().next().unwrap());
            if invoked.parent() == Some(Path::new(&dir)) {
                assert!(!crate::started_at_login(), "a login item started this one, for the person");
                eprintln!("{}", invoked.file_name().unwrap().to_string_lossy());
                let flag = std::env::var(crate::NEW_INSTANCE).unwrap_or_else(|_| "unset".into());
                std::fs::write(invoked.with_extension("flag"), flag).unwrap();
                std::fs::write(invoked.with_extension("path"), std::env::var("PATH").unwrap()).unwrap();
                return;
            }
            assert!(crate::started_at_login());
            for (name, env) in [("olo-reader", &[][..]), ("olo-copy", &[(crate::NEW_INSTANCE, "1")]), ("other", &[])] {
                let path = Path::new(&dir).join(name);
                std::os::unix::fs::symlink(&exe, &path).unwrap();
                let argv = [path.into_os_string(), "--exact".into(), TEST.into(), "--nocapture".into()];
                assert!(spawn_child(&argv, None, env).unwrap().wait().unwrap().success());
            }
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let session = std::process::id().to_string();
        let output = Command::new(exe).args(["--exact", TEST]).env(PROBE, dir.path()).env("PATH", SEARCH).env(crate::NEW_INSTANCE, "1").env(crate::LOGIN_ITEM, session).output().unwrap();
        assert!(output.status.success(), "{output:?}");
        let read = |name: &str| std::fs::read_to_string(dir.path().join(name)).unwrap();
        assert_eq!(read("olo-reader.flag"), "unset");
        assert_eq!(read("olo-copy.flag"), "1");
        assert_eq!(read("other.flag"), "unset");
        assert_eq!(read("olo-reader.path"), SEARCH);
        assert_eq!(read("olo-copy.path"), SEARCH);
        assert_eq!(read("other.path"), SEARCH);
        let log = String::from_utf8(output.stderr).unwrap();
        assert_eq!(log.lines().collect::<Vec<_>>(), ["olo-reader", "olo-copy"]);
    }

    #[test]
    fn choices_listed_and_changed() {
        let text = "# mine\n[Default Applications]\nimage/png=org.gnome.Loupe.desktop;\ntext/plain=a.desktop;b.desktop;\n[Added Associations]\nimage/png=x.desktop;\n";
        assert_eq!(listed(text, DEFAULTS, "text/plain"), ["a.desktop", "b.desktop"]);
        assert_eq!(listed(text, DEFAULTS, "image/png"), ["org.gnome.Loupe.desktop"]);
        assert!(listed(text, OFFERED, "image/png").is_empty());
        // Changed in place, the rest as it was.
        let t = with_listed(text, DEFAULTS, "image/png", &["olo.viewer.desktop".into()]);
        assert_eq!(listed(&t, DEFAULTS, "image/png"), ["olo.viewer.desktop"]);
        assert_eq!(listed(&t, "[Added Associations]", "image/png"), ["x.desktop"]);
        assert!(t.starts_with("# mine\n[Default Applications]\nimage/png=olo.viewer.desktop;\ntext/plain="));
        // A new kind goes at its section's end; a new section is made.
        let t = with_listed(&t, DEFAULTS, "video/mp4", &["mpv.desktop".into()]);
        assert_eq!(listed(&t, DEFAULTS, "video/mp4"), ["mpv.desktop"]);
        assert!(t.find("video/mp4").unwrap() < t.find("[Added Associations]").unwrap());
        let t = with_listed(&t, OFFERED, "image/png", &["a.desktop".into(), "b.desktop".into()]);
        assert_eq!(listed(&t, OFFERED, "image/png"), ["a.desktop", "b.desktop"]);
        // Taken out.
        let t = with_listed(&t, DEFAULTS, "text/plain", &[]);
        assert!(listed(&t, DEFAULTS, "text/plain").is_empty() && !t.contains("text/plain="));
        assert_eq!(with_listed("", DEFAULTS, "a/b", &["c.desktop".into()]), "[Default Applications]\na/b=c.desktop;\n");
        assert_eq!(handler_id(&Handler::Ours("olo-viewer")).as_deref(), Some("olo.viewer.desktop"));
    }

    #[test]
    fn exec_lines() {
        assert_eq!(split_exec(r#"foo --x "a b" %U"#), ["foo", "--x", "a b", "%U"]);
        assert_eq!(split_exec(r#"sh -c "echo \"hi\"""#), ["sh", "-c", "echo \"hi\""]);
        let e = DesktopEntry { name: "Foo".into(), exec: Some("foo --new %U".into()), ..Default::default() };
        let cmd = command_line(&e, &Target::Url("https://x.org".into())).unwrap();
        assert_eq!(cmd, ["foo", "--new", "https://x.org"]);
        let e = DesktopEntry { exec: Some("bar".into()), ..Default::default() };
        let cmd = command_line(&e, &Target::Path("/tmp/a b".into())).unwrap();
        assert_eq!(cmd, ["bar", "/tmp/a b"]);
        // Started with nothing to open: the codes go, the quoting stays.
        let e = DesktopEntry { exec: Some(r#""/opt/My App/run" --hidden %U"#.into()), ..Default::default() };
        assert_eq!(launch_line(&e).unwrap(), ["/opt/My App/run", "--hidden"]);
    }

    #[test]
    fn defaults_section() {
        let text = "[Added Associations]\nimage/png=no.desktop\n[Default Applications]\nimage/png=imv.desktop;other.desktop;\n";
        assert_eq!(defaults_in(text, "image/png"), ["imv.desktop", "other.desktop"]);
        assert!(defaults_in(text, "image/gif").is_empty());
    }

    /// What other programs are given keeps within a mirror's limit with
    /// the person's own lines first: the last line for a type wins, as
    /// Olo reads it, one with no app takes Olo's away, and a choice made
    /// after still goes in, also when Olo's own lines fill the mirror.
    #[test]
    fn the_persons_choices_come_first_in_a_mirror_within_its_limit() {
        crate::in_private_config(&["edit", "setup"], |case, root| {
            let choices = choices_file();
            fs::create_dir_all(choices.parent().unwrap()).unwrap();
            let mirror = config_home().join("olo-mimeapps.list");
            let viewer = Handler::Ours("olo-viewer");
            let mut wrong = Vec::new();
            if case == "setup" {
                let bin = root.join("bin");
                fs::create_dir_all(&bin).unwrap();
                fs::write(bin.join("olo-viewer"), "").unwrap();
                let mut text = String::from(
                    "[Default Applications]\nx-test/twice=first.desktop;\napplication/pdf=\nx-test/later=\nx-test/chosen=chosen.desktop;\nx-test/twice=second.desktop;\nx-test/later=later.desktop;\nx-test/long=",
                );
                while text.len() < ASSOCIATION_LIMIT as usize - 64 {
                    text.push_str("another-app.desktop;");
                }
                text.push('\n');
                fs::write(&choices, &text).unwrap();
                let defaults = for_others(&bin, &choices).1.unwrap();
                if defaults.len() as u64 > ASSOCIATION_LIMIT {
                    wrong.push(format!("{} bytes", defaults.len()));
                }
                for line in ["\nx-test/chosen=chosen.desktop;\n", "\nx-test/twice=second.desktop;\n", "\nx-test/later=later.desktop;\n", "\nx-test/long=another-app.desktop;"] {
                    if !defaults.contains(line) {
                        wrong.push(format!("the person's {line:?} left out"));
                    }
                }
                if defaults.contains("first.desktop") || defaults.contains("\napplication/pdf=") {
                    wrong.push("a choice taken back went to others".into());
                }
                if !is_chosen("x-test/later") {
                    wrong.push("Olo read another line than others are given".into());
                }
                fs::write(&mirror, &defaults).unwrap();
            } else {
                fs::write(&choices, "[Default Applications]\nx-test/chosen=chosen.desktop;\n").unwrap();
                let mut padded = String::from("[Default Applications]\nx-test/chosen=chosen.desktop;\n");
                for n in 0.. {
                    if padded.len() >= ASSOCIATION_LIMIT as usize - 16 {
                        break;
                    }
                    padded.push_str(&format!("x-gen/{n}=olo.viewer.desktop;\n"));
                }
                fs::write(&mirror, &padded).unwrap();
            }
            if let Err(e) = set_default("x-test/new", Some(&viewer)) {
                wrong.push(format!("a new choice refused: {e}"));
            }
            let after = fs::read_to_string(&mirror).unwrap();
            if after.len() as u64 > ASSOCIATION_LIMIT || !after.contains("\nx-test/new=olo.viewer.desktop;\n") || !after.contains(if case == "setup" { "\nx-test/long=" } else { "\nx-test/chosen=" }) {
                wrong.push("the mirror after the new choice".into());
            }
            assert!(wrong.is_empty(), "{case}: {wrong:?}");
        });
    }

    /// Open With follows the person's choices again once the file can be
    /// read again (a `chmod` changes no date of its).
    #[test]
    fn an_offer_follows_choices_that_can_be_read_again() {
        use std::os::unix::fs::PermissionsExt;
        crate::in_private_config(&["offer"], |_, root| {
            // SAFETY: geteuid takes no arguments.
            if unsafe { libc::geteuid() } == 0 {
                return; // (Root reads the file anyway.)
            }
            let apps = root.join("home/.local/share/applications");
            fs::create_dir_all(&apps).unwrap();
            fs::write(apps.join("olo-test-chosen.desktop"), "[Desktop Entry]\nType=Application\nName=Chosen\nExec=chosen %f\n").unwrap();
            let choices = choices_file();
            fs::create_dir_all(choices.parent().unwrap()).unwrap();
            fs::write(&choices, "[Default Applications]\nx-test/chosen=olo-test-chosen.desktop;\n").unwrap();
            fs::set_permissions(&choices, fs::Permissions::from_mode(0o000)).unwrap();
            assert_eq!(offer("x-test/chosen").default, None, "read while it can't be");
            fs::set_permissions(&choices, fs::Permissions::from_mode(0o600)).unwrap();
            assert_eq!(offer("x-test/chosen").default.as_deref(), Some("olo-test-chosen.desktop"));
        });
    }

    /// The person's choices are saved, and the save taken back, in a folder
    /// its owner can write in and pass through but not list (mode 0300).
    #[test]
    fn a_list_is_saved_and_taken_back_in_a_folder_its_owner_cannot_list() {
        use std::os::unix::fs::PermissionsExt;
        /// Gives the folder its listing back, also when a check panics, so
        /// the scratch folder can be removed.
        struct Listable<'a>(&'a Path);
        impl Drop for Listable<'_> {
            fn drop(&mut self) {
                let _ = fs::set_permissions(self.0, fs::Permissions::from_mode(0o700));
            }
        }
        crate::in_private_config(&["folder 0300"], |case, _| {
            // SAFETY: geteuid has no preconditions.
            if unsafe { libc::geteuid() } == 0 {
                eprintln!("{case}: run as root, who lists any folder, so there is nothing to check");
                return;
            }
            let choices = choices_file();
            let olo = choices.parent().unwrap().to_owned();
            fs::create_dir_all(&olo).unwrap();
            let listable = Listable(&olo);
            fs::set_permissions(&olo, fs::Permissions::from_mode(0o300)).unwrap();
            let mut edit = Choices::read().unwrap();
            edit.set_default("x-test/a", Some(&Handler::Ours("olo-viewer")));
            let done = edit.save().and_then(|saved| {
                let written = fs::read_to_string(&choices)?;
                saved.undo().map(|()| written)
            });
            let gone = fs::symlink_metadata(&choices).is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound);
            drop(listable);
            assert!(done.as_ref().is_ok_and(|written| written.contains("x-test/a=")) && gone, "{case}: {done:?}, taken back {gone}");
        });
    }

    /// What a save of the person's choices wrote, its undo puts back
    /// (Default Apps undoes it when its kinds can't be saved after): whole
    /// when nothing else wrote since, else only its own types, so a choice
    /// made in between stays.
    #[test]
    fn saved_choices_are_put_back() {
        crate::in_private_config(&["missing", "existing"], |case, _| {
            let choices = choices_file();
            fs::create_dir_all(choices.parent().unwrap()).unwrap();
            if case == "existing" {
                fs::write(&choices, "[Default Applications]\nx-test/chosen=chosen.desktop;\n[Open With]\nx-test/old=old.desktop;\n").unwrap();
                fs::write(mirror_file(), "[Default Applications]\nx-test/chosen=chosen.desktop;\n").unwrap();
            }
            let (choices_before, mirror_before) = (fs::read(&choices).ok(), fs::read(mirror_file()).ok());
            let viewer = Handler::Ours("olo-viewer");
            let edit = |t: &str| {
                let mut edit = Choices::read().unwrap();
                edit.set_default(t, Some(&viewer));
                edit.forget("x-test/old");
                edit.save().unwrap()
            };
            let mut wrong = Vec::new();
            edit("x-test/a").undo().unwrap();
            if fs::read(&choices).ok() != choices_before || fs::read(mirror_file()).ok() != mirror_before {
                wrong.push("the lists weren't put back whole");
            }
            let saved = edit("x-test/a");
            set_default("x-test/b", Some(&viewer)).unwrap();
            saved.undo().unwrap();
            let (now, mirror) = (fs::read_to_string(&choices).unwrap_or_default(), fs::read_to_string(mirror_file()).unwrap_or_default());
            if is_chosen("x-test/a") || mirror.contains("x-test/a=") {
                wrong.push("the choice undone stayed");
            }
            if !is_chosen("x-test/b") || !mirror.contains("\nx-test/b=olo.viewer.desktop;\n") {
                wrong.push("the choice made in between was lost");
            }
            if case == "existing" && !(now.contains("\nx-test/chosen=chosen.desktop;\n") && now.contains("\nx-test/old=old.desktop;\n") && mirror.contains("\nx-test/chosen=chosen.desktop;\n")) {
                wrong.push("the lists' earlier lines");
            }
            assert!(wrong.is_empty(), "{case}: {wrong:?}");
        });
    }

    /// Two edits of the person's choices read before either is saved both
    /// stay, in their list and in the copy for others. The second save
    /// wrote the lists as it had read them, and the first one's choice
    /// was gone.
    #[test]
    fn two_edits_read_together_both_stay() {
        crate::in_private_config(&["missing", "existing"], |case, _| {
            let choices = choices_file();
            if case == "existing" {
                fs::create_dir_all(choices.parent().unwrap()).unwrap();
                fs::write(&choices, "[Default Applications]\nx-test/old=old.desktop;\n").unwrap();
            }
            let viewer = Handler::Ours("olo-viewer");
            let (mut first, mut second) = (Choices::read().unwrap(), Choices::read().unwrap());
            first.set_default("x-test/a", Some(&viewer));
            second.set_default("x-test/b", Some(&viewer));
            drop(first.save().unwrap());
            drop(second.save().unwrap());
            let mirror = fs::read_to_string(mirror_file()).unwrap_or_default();
            let kept = ["x-test/a", "x-test/b"].map(|t| (is_chosen(t), mirror.contains(&format!("\n{t}=olo.viewer.desktop;\n"))));
            assert_eq!(kept, [(true, true); 2], "{case}: chosen, and in the copy for others");
            assert!(case == "missing" || is_chosen("x-test/old"), "{case}: the list's earlier line");
        });
    }

    /// A first save writes the choices only in the folder made and held
    /// for them (`olo/`): another folder renamed into that one's place
    /// meanwhile keeps its list, and the copy for others isn't made. The
    /// save wrote in that other folder, which it didn't hold.
    #[test]
    fn a_first_save_writes_only_in_the_folder_it_holds() {
        crate::in_private_config(&["first save"], |_, root| {
            let choices = choices_file();
            let olo = choices.parent().unwrap().to_owned();
            fs::create_dir_all(olo.parent().unwrap()).unwrap();
            let mut edit = Choices::read().unwrap();
            edit.set_default("x-test/a", Some(&Handler::Ours("olo-viewer")));
            let theirs = "[Default Applications]\nx-test/theirs=theirs.desktop;\n";
            let saved = edit.save_with(|| {
                fs::rename(&olo, root.join("held")).unwrap();
                fs::create_dir(&olo).unwrap();
                fs::write(&choices, theirs).unwrap();
            });
            let now = fs::read_to_string(&choices).unwrap();
            assert!(saved.is_err() && now == theirs && !mirror_file().exists(), "{:?}: {now:?}", saved.map(drop));
        });
    }

    /// An undo writes neither list when the copy for others, kept as a
    /// link, names another file once the undo holds the lists: both stay
    /// as saved, and agree. The choices were taken back, and the copy,
    /// refused only then, stayed as saved.
    #[test]
    fn an_undo_with_the_copy_moved_while_it_waited_writes_nothing() {
        crate::in_private_config(&["copy kept as a link"], |_, root| {
            let choices = choices_file();
            fs::create_dir_all(choices.parent().unwrap()).unwrap();
            let dotfiles = root.join("dotfiles");
            fs::create_dir_all(&dotfiles).unwrap();
            let old = "[Default Applications]\nx-test/a=old.desktop;\n";
            for list in [choices.clone(), dotfiles.join("copy.list"), dotfiles.join("other.list")] {
                fs::write(list, old).unwrap();
            }
            symlink(dotfiles.join("copy.list"), mirror_file()).unwrap();
            let mut edit = Choices::read().unwrap();
            edit.set_default("x-test/a", Some(&Handler::Ours("olo-viewer")));
            let saved = edit.save().unwrap();
            let lists = || [choices.clone(), dotfiles.join("copy.list"), dotfiles.join("other.list")].map(|list| fs::read_to_string(list).unwrap());
            let as_saved = lists();
            let undone = saved.undo_with(|| {
                fs::remove_file(mirror_file()).unwrap();
                symlink(dotfiles.join("other.list"), mirror_file()).unwrap();
            });
            let now = lists();
            assert!(undone.is_err() && now == as_saved && as_saved[2] == old, "{undone:?}: {now:?}");
        });
    }

    /// An undo into lists another program filled meanwhile keeps a choice
    /// it puts back in the copy for others, and never makes the person's
    /// list too long to read again (and the copy then stays as saved, so
    /// the two agree).
    #[test]
    fn an_undo_into_lists_others_filled_keeps_them_whole() {
        crate::in_private_config(&["mirror full", "choices full"], |case, _| {
            let choices = choices_file();
            fs::create_dir_all(choices.parent().unwrap()).unwrap();
            let old = "[Default Applications]\nx-test/a=old.desktop;\n";
            fs::write(&choices, old).unwrap();
            fs::write(mirror_file(), old).unwrap();
            let mut edit = Choices::read().unwrap();
            edit.forget("x-test/a");
            let saved = edit.save().unwrap();
            let mirror_saved = fs::read_to_string(mirror_file()).unwrap();
            // Another program's list, just under the limit.
            let (full, line) = if case == "mirror full" { (mirror_file(), "# ") } else { (choices.clone(), "x-test/b=") };
            let mut text = format!("[Default Applications]\n{line}");
            text.push_str(&"x".repeat(ASSOCIATION_LIMIT as usize - text.len() - ".desktop;\n".len() - 8));
            text.push_str(".desktop;\n");
            fs::write(&full, &text).unwrap();
            let undone = saved.undo().map_err(|e| e.kind());
            let mirror = fs::read_to_string(mirror_file()).unwrap();
            let mut wrong = Vec::new();
            if case == "mirror full" {
                if undone.is_err() || !is_chosen("x-test/a") || !mirror.contains("\nx-test/a=old.desktop;") || mirror.len() as u64 > ASSOCIATION_LIMIT {
                    wrong.push(format!("undone {undone:?}, the mirror ({} bytes) without x-test/a", mirror.len()));
                }
            } else {
                if undone != Err(io::ErrorKind::FileTooLarge) || fs::read_to_string(&choices).unwrap() != text {
                    wrong.push(format!("undone {undone:?}, the choices changed"));
                }
                if let Err(e) = Choices::read() {
                    wrong.push(format!("the choices can't be read again: {e}"));
                }
                if mirror != mirror_saved {
                    wrong.push("the mirror was taken back without the choices".to_owned());
                }
            }
            assert!(wrong.is_empty(), "{case}: {wrong:?}");
        });
    }

    /// An undo that has to fit the copy for others does so against the
    /// person's choices as read: choices it can't read are its error, and
    /// the copy stays as another program left it, the person's own lines
    /// in it. (Fitted against no choices, it dropped them.)
    #[test]
    fn an_undo_fits_the_copy_only_against_choices_it_could_read() {
        crate::in_private_config(&["unreadable choices"], |_, _| {
            let choices = choices_file();
            fs::create_dir_all(choices.parent().unwrap()).unwrap();
            let mine = "x-test/mine=mine.desktop;\n";
            fs::write(&choices, format!("[Default Applications]\n{mine}")).unwrap();
            let mut edit = Choices::read().unwrap();
            edit.set_default("x-test/a", Some(&Handler::Ours("olo-viewer")));
            let _ = edit.save().unwrap();
            // The copy names a longer app for x-test/a, before the
            // person's line: the save writes only the copy.
            let long = format!("x-test/a={}.desktop;\n", "l".repeat(200));
            fs::write(mirror_file(), format!("[Default Applications]\n{long}{mine}")).unwrap();
            let mut edit = Choices::read().unwrap();
            edit.set_default("x-test/a", Some(&Handler::Ours("olo-viewer")));
            let saved = edit.save().unwrap();
            assert_eq!(saved.wrote, (false, true));
            // Another program fills the copy to just under the limit, so
            // the undo's longer line makes it too long; the choices then
            // can't be read.
            let as_saved = fs::read_to_string(mirror_file()).unwrap();
            let mut filled = "# ".to_owned();
            filled.push_str(&"x".repeat(ASSOCIATION_LIMIT as usize - filled.len() - 1 - as_saved.len() - 8));
            filled.push('\n');
            filled.push_str(&as_saved);
            fs::write(mirror_file(), &filled).unwrap();
            fs::write(&choices, b"[Default Applications]\n\xff\n").unwrap();
            let undone = saved.undo().map_err(|e| e.kind());
            let mirror = fs::read_to_string(mirror_file()).unwrap();
            assert!(undone == Err(io::ErrorKind::InvalidData) && mirror == filled, "undone {undone:?}; the person's line kept: {}", mirror.contains(mine));
        });
    }

    /// A save never writes the copy for others through a link to the
    /// person's own `mimeapps.list`: it is refused, and neither list
    /// changes. It replaced that list (their browser and associations,
    /// for every desktop).
    #[test]
    fn a_save_never_writes_through_a_link_to_another_list() {
        crate::in_private_config(&["a link to mimeapps.list"], |_, root| {
            let config = root.join("config");
            fs::create_dir_all(&config).unwrap();
            let theirs = config.join("mimeapps.list");
            let text = "[Default Applications]\nx-scheme-handler/http=firefox.desktop;\n[Added Associations]\ntext/plain=gedit.desktop;\n";
            fs::write(&theirs, text).unwrap();
            std::os::unix::fs::symlink(&theirs, mirror_file()).unwrap();
            let mut edit = Choices::read().unwrap();
            edit.set_default("x-test/a", Some(&Handler::Ours("olo-viewer")));
            let saved = edit.save().map(|_| ()).map_err(|e| e.kind());
            let left = fs::read_to_string(&theirs).unwrap() == text;
            let made = choices_file().exists();
            assert!(saved.is_err() && left && !made, "saved {saved:?}; theirs as it was {left}; choices made {made}");
        });
    }

    /// A save needs no applications folder: with no home folder (only an
    /// absolute `XDG_CONFIG_HOME`), a file where the data folder would
    /// be, or an applications folder no one can look in (0000), the
    /// choices are saved. Every save failed (ENOTDIR) looking for other
    /// programs' lists there.
    #[test]
    fn a_save_needs_no_applications_folder() {
        use std::os::unix::fs::PermissionsExt as _;
        const NO_HOME: &str = "no home folder";
        const SHUT: &str = "an applications folder that can't be reached";
        crate::in_environment(
            &[NO_HOME, "a file where the data folder would be", SHUT],
            |case, root| {
                let mut env = crate::private_env(root);
                env.retain(|(key, _)| case != NO_HOME || *key != "HOME");
                env
            },
            |case, root| {
                // SAFETY: geteuid has no preconditions.
                if case == SHUT && unsafe { libc::geteuid() } == 0 {
                    eprintln!("{case}: run as root, who reaches any folder, so there is nothing to check");
                    return;
                }
                let apps = root.join("home/.local/share/applications");
                match case {
                    NO_HOME => {}
                    SHUT => {
                        fs::create_dir_all(&apps).unwrap();
                        fs::set_permissions(&apps, fs::Permissions::from_mode(0o000)).unwrap();
                    }
                    _ => {
                        fs::create_dir_all(root.join("home")).unwrap();
                        fs::write(root.join("home/.local"), "").unwrap();
                    }
                }
                let mut edit = Choices::read().unwrap();
                edit.set_default("x-test/a", Some(&Handler::Ours("olo-viewer")));
                let saved = edit.save().map(|_| ()).map_err(|e| e.to_string());
                if case == SHUT {
                    fs::set_permissions(&apps, fs::Permissions::from_mode(0o700)).unwrap();
                }
                let text = fs::read_to_string(choices_file()).unwrap_or_default();
                assert!(saved.is_ok() && text.contains("\nx-test/a=olo.viewer.desktop;\n"), "{case}: saved {saved:?}, the choices {text:?}");
            },
        );
    }

    /// Olo's browser offer, a plain file with the person's own choices
    /// in it, is neither replaced nor taken away while a list other
    /// programs read is a link to it: `mimeapps.list`, or a desktop's list
    /// unseen in a config folder that can't be listed. With Chrome there,
    /// the offer replaced that list; with Chrome gone, it took it away.
    #[test]
    fn a_browser_offer_never_replaces_another_programs_list() {
        use std::os::unix::fs::PermissionsExt as _;
        const CASES: [&str; 4] = ["Chrome there, mimeapps.list", "Chrome gone, mimeapps.list", "Chrome there, unseen", "Chrome gone, unseen"];
        crate::in_environment(
            &CASES,
            |_, root| crate::private_env(root),
            |case, root| {
                let unseen = case.ends_with("unseen");
                // SAFETY: geteuid has no preconditions.
                if unseen && unsafe { libc::geteuid() } == 0 {
                    eprintln!("{case}: run as root, who lists any folder, so there is nothing to check");
                    return;
                }
                let (config, apps) = (root.join("config"), root.join("home/.local/share/applications"));
                for folder in [&config, &apps] {
                    fs::create_dir_all(folder).unwrap();
                }
                let text = "[Default Applications]\nx-scheme-handler/http=firefox.desktop;\n[Added Associations]\ntext/plain=gedit.desktop;\n";
                fs::write(apps.join("olo-mimeapps.list"), text).unwrap();
                let theirs = config.join(if unseen { "x-test-mimeapps.list" } else { "mimeapps.list" });
                std::os::unix::fs::symlink(apps.join("olo-mimeapps.list"), &theirs).unwrap();
                if case.starts_with("Chrome there") {
                    fs::write(apps.join(CHROME_ENTRY), "[Desktop Entry]\nType=Application\nName=Google Chrome\n").unwrap();
                }
                let mode = |mode| fs::set_permissions(&config, fs::Permissions::from_mode(mode)).unwrap();
                if unseen {
                    mode(0o300);
                }
                let changed = offer_browser(&apps).map_err(|e| e.to_string());
                mode(0o700);
                let theirs = fs::read_to_string(&theirs).ok();
                assert!(changed == Ok(false) && theirs.as_deref() == Some(text), "{case}: changed {changed:?}, theirs {theirs:?}");
            },
        );
    }

    /// A copy for others kept through exactly 40 links, as many as the
    /// kernel follows, is written through them. The save failed (ELOOP).
    #[test]
    fn a_copy_kept_through_forty_links_is_written() {
        crate::in_private_config(&["forty links"], |case, root| {
            let (config, dotfiles) = (root.join("config"), root.join("dotfiles"));
            for folder in [&config, &dotfiles] {
                fs::create_dir_all(folder).unwrap();
            }
            let kept = dotfiles.join("olo-mimeapps.list");
            fs::write(&kept, "[Default Applications]\n").unwrap();
            let mut named = kept.clone();
            for n in 1..40 {
                let link = dotfiles.join(format!("link-{n}.list"));
                std::os::unix::fs::symlink(&named, &link).unwrap();
                named = link;
            }
            let mirror = mirror_file();
            symlink(&named, &mirror).unwrap();
            let mut edit = Choices::read().unwrap();
            edit.set_default("x-test/a", Some(&Handler::Ours("olo-viewer")));
            let saved = edit.save().map(|_| ()).map_err(|e| e.to_string());
            let linked = fs::symlink_metadata(mirror_file()).is_ok_and(|m| m.file_type().is_symlink());
            let text = fs::read_to_string(&kept).unwrap_or_default();
            assert!(saved.is_ok() && linked && text.contains("\nx-test/a=olo.viewer.desktop;\n"), "{case}: saved {saved:?}, still a link {linked}, the file it names {text:?}");

            assert_eq!(files_apart(&[&mirror, &kept], &[]).unwrap_err().kind(), io::ErrorKind::InvalidInput);
            let extra = dotfiles.join("extra.list");
            symlink(&mirror, &extra).unwrap();
            assert_eq!(files_apart(&[&extra, &kept], &[]).unwrap_err().raw_os_error(), Some(libc::ELOOP));
        });
    }

    #[test]
    fn a_dangling_chain_of_forty_links_prevents_a_first_save() {
        crate::in_private_config(&["dangling desktop list"], |_, root| {
            let config = root.join("config");
            let choices = choices_file();
            fs::create_dir_all(choices.parent().unwrap()).unwrap();
            let mut target = choices.clone();
            for n in 1..40 {
                let link = root.join(format!("link-{n}"));
                symlink(target, &link).unwrap();
                target = link;
            }
            let theirs = config.join("mimeapps.list");
            symlink(&target, &theirs).unwrap();
            // At the limit, stat can report ELOOP or ENOENT. Either way,
            // creating the target would give another desktop our choices.
            let err = set_default("x-test/a", Some(&Handler::Ours("olo-viewer"))).unwrap_err();
            assert!(err.kind() == io::ErrorKind::InvalidInput || err.raw_os_error() == Some(libc::ELOOP), "{err}");
            assert_eq!(fs::read_link(theirs).unwrap(), target);
            for path in [choices, mirror_file()] {
                assert_eq!(fs::symlink_metadata(path).unwrap_err().kind(), io::ErrorKind::NotFound);
            }
        });
    }

    /// Where the config folder can be searched but not listed, no save
    /// is made: a desktop's list there, unseen, may be a link to the
    /// person's choices, a plain file. It was replaced with them.
    #[test]
    fn a_save_is_refused_where_config_cant_be_listed() {
        use std::os::unix::fs::PermissionsExt as _;
        struct Listable<'a>(&'a Path);
        impl Drop for Listable<'_> {
            fn drop(&mut self) {
                let _ = fs::set_permissions(self.0, fs::Permissions::from_mode(0o700));
            }
        }
        crate::in_private_config(&["config 0300, an unseen link to the choices"], |case, root| {
            // SAFETY: geteuid has no preconditions.
            if unsafe { libc::geteuid() } == 0 {
                eprintln!("{case}: run as root, who lists any folder, so there is nothing to check");
                return;
            }
            let config = root.join("config");
            let choices = choices_file();
            fs::create_dir_all(choices.parent().unwrap()).unwrap();
            let text = "[Default Applications]\nx-scheme-handler/http=firefox.desktop;\n[Added Associations]\ntext/plain=gedit.desktop;\n";
            fs::write(&choices, text).unwrap();
            std::os::unix::fs::symlink(&choices, config.join("x-test-mimeapps.list")).unwrap();
            let listable = Listable(&config);
            fs::set_permissions(&config, fs::Permissions::from_mode(0o300)).unwrap();
            let saved = Choices::read().and_then(|mut edit| {
                edit.set_default("x-test/a", Some(&Handler::Ours("olo-viewer")));
                edit.save().map(|_| ())
            });
            drop(listable);
            let theirs = fs::read_to_string(config.join("x-test-mimeapps.list")).unwrap();
            assert!(saved.is_err() && theirs == text, "{case}: saved {saved:?}, theirs {theirs:?}");
        });
    }

    /// An undo puts back only what its save changed and no one changed
    /// since, each line as it was: an Open With list or a default set in
    /// between stays, and a type the person left with no app keeps its
    /// empty line (so others aren't given Olo's app for it).
    #[test]
    fn an_undo_puts_back_only_its_own_changes_as_they_were() {
        crate::in_private_config(&["offered", "default", "empty"], |case, root| {
            let choices = choices_file();
            fs::create_dir_all(choices.parent().unwrap()).unwrap();
            let viewer = Handler::Ours("olo-viewer");
            let mut wrong = Vec::new();
            if case == "empty" {
                fs::write(&choices, "[Default Applications]\napplication/pdf=\n").unwrap();
                let mut edit = Choices::read().unwrap();
                edit.set_default("application/pdf", Some(&viewer));
                let saved = edit.save().unwrap();
                set_default("x-test/b", Some(&viewer)).unwrap();
                saved.undo().unwrap();
                let bin = root.join("bin");
                fs::create_dir_all(&bin).unwrap();
                fs::write(bin.join("olo-viewer"), "").unwrap();
                let defaults = for_others(&bin, &choices).1.unwrap();
                let now = fs::read_to_string(&choices).unwrap();
                if !now.contains("\napplication/pdf=\n") || defaults.contains("application/pdf=olo.") || !is_chosen("x-test/b") {
                    wrong.push(format!("the empty line for PDFs: {now:?}"));
                }
            } else {
                let list = "[Default Applications]\nx-test/t=t.desktop;\n";
                fs::write(&choices, list).unwrap();
                fs::write(mirror_file(), list).unwrap();
                let mut edit = Choices::read().unwrap();
                edit.forget("x-test/t");
                let saved = edit.save().unwrap();
                if case == "offered" {
                    set_offered("x-test/t", std::slice::from_ref(&viewer)).unwrap();
                } else {
                    set_default("x-test/t", Some(&viewer)).unwrap();
                }
                saved.undo().unwrap();
                let (now, mirror) = (fs::read_to_string(&choices).unwrap(), fs::read_to_string(mirror_file()).unwrap());
                if case == "offered" && !now.contains("[Open With]\nx-test/t=olo.viewer.desktop;\n") {
                    wrong.push(format!("the Open With list set in between: {now:?}"));
                }
                let app = if case == "offered" { "t.desktop" } else { "olo.viewer.desktop" };
                if !now.contains(&format!("[Default Applications]\nx-test/t={app};\n")) || !mirror.contains(&format!("\nx-test/t={app};\n")) {
                    wrong.push(format!("the default: {now:?}, {mirror:?}"));
                }
            }
            assert!(wrong.is_empty(), "{case}: {wrong:?}");
        });
    }

    /// A choice is seen at once however the person's list changes: put in
    /// its place with the old list's time, or made readable again.
    #[test]
    fn a_changed_choice_is_seen_at_once() {
        use std::os::unix::fs::PermissionsExt as _;
        crate::in_environment(
            &["replaced", "made readable"],
            |_, root| crate::private_env(root),
            |case, root| {
                if case == "made readable" && rustix::process::geteuid().is_root() {
                    return;
                }
                let apps = root.join("home/.local/share/applications");
                fs::create_dir_all(&apps).unwrap();
                for name in ["a", "b"] {
                    fs::write(apps.join(format!("olo-fixture-{name}.desktop")), format!("[Desktop Entry]\nType=Application\nName={name}\nExec=olo-fixture-{name} %f\n")).unwrap();
                }
                let path = choices_file();
                fs::create_dir_all(path.parent().unwrap()).unwrap();
                let list = |name: &str| format!("[Default Applications]\nx-test/t=olo-fixture-{name}.desktop;\n");
                let chosen = || handler_cached("x-test/t").as_ref().and_then(handler_id);
                if case == "replaced" {
                    fs::write(&path, list("a")).unwrap();
                    assert_eq!(chosen().as_deref(), Some("olo-fixture-a.desktop"), "{case}: the first choice");
                    crate::replace_keeping_time(&path, list("b").as_bytes());
                } else {
                    fs::write(&path, list("b")).unwrap();
                    fs::set_permissions(&path, fs::Permissions::from_mode(0o000)).unwrap();
                    chosen();
                    fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
                }
                assert_eq!(chosen().as_deref(), Some("olo-fixture-b.desktop"), "{case}");
            },
        );
    }

    /// Defaults are read from the config folders `XDG_CONFIG_DIRS` names
    /// that are absolute, and from `/etc/xdg` when it is empty.
    #[test]
    fn defaults_come_from_absolute_config_folders() {
        crate::in_environment(
            &["relative", "empty"],
            |case, root| {
                let mut env = crate::private_env(root);
                env.push(("XDG_CONFIG_DIRS", if case == "relative" { "etc".into() } else { "".into() }));
                env
            },
            |case, root| {
                if case == "relative" {
                    let apps = root.join("home/.local/share/applications");
                    fs::create_dir_all(&apps).unwrap();
                    fs::write(apps.join("olo-fixture-a.desktop"), "[Desktop Entry]\nType=Application\nName=A\nExec=olo-fixture-a %f\n").unwrap();
                    fs::create_dir_all(root.join("etc")).unwrap();
                    fs::write(root.join("etc/mimeapps.list"), "[Default Applications]\nx-test/planted=olo-fixture-a.desktop;\n").unwrap();
                    assert_ne!(handler("x-test/planted").as_ref().and_then(handler_id).as_deref(), Some("olo-fixture-a.desktop"), "{case}");
                } else {
                    assert!(mimeapps_files().contains(&PathBuf::from("/etc/xdg/mimeapps.list")), "{case}");
                }
            },
        );
    }

    /// A folder linked inside itself is walked once for mimeinfo.cache.
    #[test]
    fn a_looped_applications_folder_is_walked_once() {
        let dir = crate::test_dir::new("xdg-mime-cache-");
        let apps = dir.path();
        fs::write(apps.join("x.desktop"), "[Desktop Entry]\nType=Application\nName=X\nExec=x %f\nMimeType=x-test/t;\n").unwrap();
        symlink(".", apps.join("loop")).unwrap();
        assert_eq!(mime_cache(apps).unwrap(), "[MIME Cache]\nx-test/t=x.desktop;\n");
    }

    /// The browser offer never writes or removes one of the person's lists
    /// kept as a link to it, nor is made where a list's link points.
    #[test]
    fn the_browser_offer_leaves_the_persons_lists_alone() {
        let cases = ["choices, Chrome there", "choices, Chrome gone", "copy, Chrome there", "kinds, Chrome gone", "dangling choices"];
        crate::in_environment(
            &cases,
            |_, root| crate::private_env(root),
            |case, root| {
                let apps = root.join("home/.local/share/applications");
                fs::create_dir_all(&apps).unwrap();
                let offer = apps.join("olo-mimeapps.list");
                let link = if case.starts_with("copy") {
                    mirror_file()
                } else if case.starts_with("kinds") {
                    crate::mime::own_kinds_file()
                } else {
                    choices_file()
                };
                fs::create_dir_all(link.parent().unwrap()).unwrap();
                let list = "[Default Applications]\nx-test/t=t.desktop;\n";
                let dangling = case.starts_with("dangling");
                if !dangling {
                    fs::write(&offer, list).unwrap();
                }
                symlink(&offer, &link).unwrap();
                if !case.ends_with("gone") {
                    fs::write(apps.join(CHROME_ENTRY), "[Desktop Entry]\nType=Application\nName=Google Chrome\nExec=google-chrome %U\n").unwrap();
                }
                let offered = offer_browser(&apps);
                let now = fs::read_to_string(&link).ok();
                assert!(matches!(offered, Ok(false)) && now == (!dangling).then(|| list.to_owned()), "{case}: offered {offered:?}, the list {now:?}");
            },
        );
    }

    /// A list read through a link, to its folder or to the list itself,
    /// is saved, and an edit is taken back, only in the folder it was read
    /// from. Once the link names another folder, or another folder takes
    /// that one's name, the save or the undo is refused and the folder
    /// there now stays as it was.
    #[test]
    fn a_list_is_saved_only_in_the_folder_it_was_read_from() {
        let cases = ["choices", "kinds", "choices, folder replaced", "kinds, folder replaced", "undo, folder replaced", "linked list, folder replaced", "undo, first save, folder replaced"];
        crate::in_environment(
            &cases,
            |_, root| crate::private_env(root),
            |case, root| {
                let config = root.join("config");
                fs::create_dir_all(&config).unwrap();
                let profiles = root.join("profiles");
                let (current, other, old) = (profiles.join("current"), profiles.join("other"), profiles.join("old"));
                let fill = |dir: &Path| {
                    fs::create_dir_all(dir).unwrap();
                    fs::write(dir.join("default-apps.list"), "[Default Applications]\nx-test/kept=t.desktop;\n").unwrap();
                    fs::write(dir.join("kinds.list"), "Game saves|sav|application/x-olo-kind-sav\n").unwrap();
                };
                fill(&current);
                fill(&other);
                let olo = config.join("olo");
                let first_save = case.contains("first save");
                if case.starts_with("linked list") {
                    fs::create_dir_all(&olo).unwrap();
                    symlink(current.join("default-apps.list"), olo.join("default-apps.list")).unwrap();
                } else if !first_save {
                    symlink(&current, &olo).unwrap();
                }
                let lists = |dir: &Path| ["default-apps.list", "kinds.list"].map(|f| fs::read(dir.join(f)).ok());
                // The link is moved to another folder, or a new folder
                // takes the old one's name (with copies of its lists when
                // `copied`). The folder whose lists must stay comes back.
                let elsewhere = |copied: bool| {
                    if first_save {
                        // The olo folder the save made goes, and another
                        // takes its name, with a copy of the saved list.
                        let gone = config.join("olo-old");
                        fs::rename(&olo, &gone).unwrap();
                        fs::create_dir(&olo).unwrap();
                        fs::copy(gone.join("default-apps.list"), olo.join("default-apps.list")).unwrap();
                        return olo.clone();
                    }
                    if !case.ends_with("folder replaced") {
                        fs::remove_file(&olo).unwrap();
                        symlink(&other, &olo).unwrap();
                        return other.clone();
                    }
                    fs::rename(&current, &old).unwrap();
                    fill(&current);
                    if copied {
                        for f in ["default-apps.list", "kinds.list"] {
                            fs::copy(old.join(f), current.join(f)).unwrap();
                        }
                    }
                    current.clone()
                };
                let (there, before, done) = if case.starts_with("kinds") {
                    let mut edit = crate::mime::edit_own_kinds().unwrap();
                    edit.kinds.push(crate::mime::OwnKind { name: "Maps".into(), extensions: vec!["map".into()], mime: "application/x-olo-kind-map".into() });
                    let there = elsewhere(false);
                    let before = lists(&there);
                    (there, before, edit.list().and_then(|l| l.save()))
                } else {
                    let mut choices = Choices::read().unwrap();
                    choices.set_default("x-test/t", Some(&Handler::Ours("olo-viewer")));
                    if case.starts_with("undo") {
                        let saved = choices.save().unwrap();
                        let there = elsewhere(true);
                        let before = lists(&there);
                        (there, before, saved.undo())
                    } else {
                        let there = elsewhere(false);
                        let before = lists(&there);
                        (there, before, choices.save().map(drop))
                    }
                };
                assert!(done.is_err() && lists(&there) == before, "{case}: {done:?}");
            },
        );
    }

    /// With no config folder (no home, an absolute XDG_DATA_HOME), Chrome's
    /// offer is still made, and taken away once Chrome is gone.
    #[test]
    fn the_browser_offer_is_made_without_a_config_folder() {
        crate::in_environment(
            &["no config folder"],
            |_, root| vec![("XDG_DATA_HOME", root.join("data").into())],
            |case, root| {
                let apps = root.join("data/applications");
                fs::create_dir_all(&apps).unwrap();
                let (entry, offer) = (apps.join(CHROME_ENTRY), apps.join("olo-mimeapps.list"));
                fs::write(&entry, "[Desktop Entry]\nType=Application\nName=Google Chrome\nExec=google-chrome %U\n").unwrap();
                let made = offer_browser(&apps);
                let there = offer.is_file();
                fs::remove_file(&entry).unwrap();
                let taken = offer_browser(&apps);
                assert!(matches!(made, Ok(true)) && there && matches!(taken, Ok(true)) && !offer.exists(), "{case}: made {made:?}, there {there}, taken away {taken:?}");
            },
        );
    }

    /// A lone `%%` in a command is a `%`, for one file and for many.
    #[test]
    fn a_lone_double_percent_is_a_percent() {
        let one = DesktopEntry { exec: Some("app %% %f".into()), ..Default::default() };
        assert_eq!(command_line(&one, &Target::Path("/srv/a".into())).unwrap(), ["app", "%", "/srv/a"].map(OsString::from));
        let many = DesktopEntry { exec: Some("app %% %F".into()), ..Default::default() };
        assert_eq!(command_line_for_many(&many, &[PathBuf::from("/srv/a"), PathBuf::from("/srv/b")]).unwrap(), ["app", "%", "/srv/a", "/srv/b"].map(OsString::from));
    }

    /// None of the person's lists is made where another's link points
    /// before it's there (the link would then read it), and an unrelated
    /// link to nothing stops no edit of lists that are there.
    #[test]
    fn a_list_is_never_made_where_another_links() {
        crate::in_private_config(&["kinds to the copy", "copy to the choices", "choices to the kinds", "unrelated dangling kinds"], |case, _| {
            let (choices, mirror, kinds) = (choices_file(), mirror_file(), crate::mime::own_kinds_file());
            fs::create_dir_all(choices.parent().unwrap()).unwrap();
            let viewer = Handler::Ours("olo-viewer");
            let (link, to, target) = match case {
                "kinds to the copy" => (&kinds, "../olo-mimeapps.list", &mirror),
                "copy to the choices" => (&mirror, "olo/default-apps.list", &choices),
                "choices to the kinds" => (&choices, "kinds.list", &kinds),
                _ => (&kinds, "../nowhere.list", &choices),
            };
            symlink(to, link).unwrap();
            let written = match case {
                "kinds to the copy" => set_default("x-test/t", Some(&viewer)),
                "copy to the choices" => set_offered("x-test/t", std::slice::from_ref(&viewer)),
                "choices to the kinds" => {
                    let mut edit = crate::mime::edit_own_kinds().unwrap();
                    edit.kinds.push(crate::mime::OwnKind { name: "Game saves".into(), extensions: vec!["sav".into()], mime: "application/x-olo-kind-sav".into() });
                    edit.list().and_then(|l| l.save())
                }
                _ => {
                    let list = "[Default Applications]\nx-test/old=old.desktop;\n";
                    fs::write(&choices, list).unwrap();
                    fs::write(&mirror, list).unwrap();
                    set_default("x-test/t", Some(&viewer))
                }
            };
            let made = fs::symlink_metadata(target).is_ok();
            if case == "unrelated dangling kinds" {
                assert!(written.is_ok() && is_chosen("x-test/t"), "{case}: written {written:?}");
            } else {
                assert!(written.as_ref().is_err_and(|e| e.kind() == io::ErrorKind::InvalidInput) && !made, "{case}: written {written:?}, {} made: {made}", target.display());
            }
        });
    }

    /// None of the person's lists is ever written over another kept as a
    /// link to it: Open With into the copy for others, or their own kinds
    /// over their choices or over that copy.
    #[test]
    fn lists_that_are_one_file_are_never_written() {
        crate::in_private_config(&["Open With into the copy", "kinds over the choices", "kinds over the copy"], |case, _| {
            let choices = choices_file();
            fs::create_dir_all(choices.parent().unwrap()).unwrap();
            let list = "[Default Applications]\nx-test/t=t.desktop;\n";
            let (target, link) = match case {
                "Open With into the copy" => (mirror_file(), choices.clone()),
                "kinds over the choices" => (choices.clone(), crate::mime::own_kinds_file()),
                _ => (mirror_file(), crate::mime::own_kinds_file()),
            };
            fs::write(&target, list).unwrap();
            symlink(&target, &link).unwrap();
            let written = if case == "Open With into the copy" {
                set_offered("x-test/t", &[Handler::Ours("olo-viewer")])
            } else {
                let mut edit = crate::mime::edit_own_kinds().unwrap();
                edit.kinds.push(crate::mime::OwnKind { name: "Game saves".into(), extensions: vec!["sav".into()], mime: "application/x-olo-kind-sav".into() });
                edit.list().and_then(|l| l.save())
            };
            let now = fs::read_to_string(&target).unwrap();
            assert!(written.as_ref().is_err_and(|e| e.kind() == io::ErrorKind::InvalidInput) && now == list, "{case}: written {written:?}, {now:?}");
        });
    }

    /// A save checks both lists are where they were read before it writes
    /// either, the list it leaves as it is too, and an undo checks both
    /// lists before it takes either back.
    #[test]
    fn both_lists_are_checked_before_either_is_written() {
        crate::in_private_config(&["retargeted, choices unchanged", "copy linked to the choices after the save"], |case, root| {
            let choices = choices_file();
            fs::create_dir_all(choices.parent().unwrap()).unwrap();
            let viewer = Handler::Ours("olo-viewer");
            let mut wrong = Vec::new();
            if case == "retargeted, choices unchanged" {
                let (a, b) = (root.join("profile-a"), root.join("profile-b"));
                let (in_a, in_b) = ("[Default Applications]\napplication/pdf=olo.viewer.desktop;\n", "[Default Applications]\napplication/pdf=other.desktop;\n");
                fs::write(&a, in_a).unwrap();
                fs::write(&b, in_b).unwrap();
                symlink(&a, &choices).unwrap();
                let mut edit = Choices::read().unwrap();
                edit.set_default("application/pdf", Some(&viewer));
                fs::remove_file(&choices).unwrap();
                symlink(&b, &choices).unwrap();
                let saved = edit.save().map(drop).map_err(|e| e.to_string());
                if saved.is_ok() || mirror_file().exists() || fs::read_to_string(&a).unwrap() != in_a || fs::read_to_string(&b).unwrap() != in_b {
                    wrong.push(format!("saved {saved:?}, a copy made: {}", mirror_file().exists()));
                }
            } else {
                let mut edit = Choices::read().unwrap();
                edit.set_offered("x-test/t", std::slice::from_ref(&viewer));
                let saved = edit.save().unwrap();
                symlink(&choices, mirror_file()).unwrap();
                let undone = saved.undo().map_err(|e| e.to_string());
                let kept = fs::read_to_string(&choices).is_ok_and(|t| t.contains("\nx-test/t=olo.viewer.desktop;"));
                if undone.is_ok() || !kept || Choices::read().is_err() {
                    wrong.push(format!("undone {undone:?}, the choices kept: {kept}"));
                }
            }
            assert!(wrong.is_empty(), "{case}: {wrong:?}");
        });
    }

    /// The person's choices kept as a link are saved only where they were
    /// read, and not at all when they and their copy for others are one
    /// file.
    #[test]
    fn a_list_is_written_only_where_it_was_read() {
        crate::in_private_config(&["retargeted", "aliased"], |case, root| {
            let choices = choices_file();
            fs::create_dir_all(choices.parent().unwrap()).unwrap();
            let list = "[Default Applications]\nx-test/t=t.desktop;\n[Open With]\nx-test/t=t.desktop;\n";
            let (a, b) = if case == "retargeted" { (root.join("profile-a"), root.join("profile-b")) } else { (mirror_file(), mirror_file()) };
            fs::write(&a, list).unwrap();
            fs::write(&b, list).unwrap();
            symlink(&a, &choices).unwrap();
            let mut edit = Choices::read().unwrap();
            edit.forget("x-test/t");
            if case == "retargeted" {
                fs::remove_file(&choices).unwrap();
                symlink(&b, &choices).unwrap();
            }
            let saved = edit.save().map(drop).map_err(|e| e.kind());
            let (now_a, now_b) = (fs::read_to_string(&a).unwrap(), fs::read_to_string(&b).unwrap());
            let refused = if case == "aliased" { saved == Err(io::ErrorKind::InvalidInput) } else { saved.is_err() };
            assert!(refused && now_a == list && now_b == list, "{case}: saved {saved:?}, {now_a:?}, {now_b:?}");
        });
    }

    /// A list kept as a link, or private to the person, stays so when a
    /// save is refused and put back, and when one goes through.
    #[test]
    fn a_refused_save_keeps_a_linked_or_private_list() {
        use std::os::unix::fs::PermissionsExt;
        crate::in_private_config(&["link", "private"], |case, root| {
            // SAFETY: geteuid takes no arguments.
            if unsafe { libc::geteuid() } == 0 {
                return; // (Root writes in any folder.)
            }
            let choices = choices_file();
            fs::create_dir_all(choices.parent().unwrap()).unwrap();
            let kept = if case == "link" {
                let dotfiles = root.join("dotfiles");
                fs::create_dir_all(&dotfiles).unwrap();
                symlink(dotfiles.join("default-apps.list"), &choices).unwrap();
                dotfiles.join("default-apps.list")
            } else {
                choices.clone()
            };
            let before = "[Default Applications]\nx-test/chosen=chosen.desktop;\n";
            fs::write(&kept, before).unwrap();
            fs::set_permissions(&kept, fs::Permissions::from_mode(0o600)).unwrap();
            let save = || {
                let mut edit = Choices::read()?;
                edit.set_default("x-test/new", Some(&Handler::Ours("olo-viewer")));
                edit.save().map(drop)
            };
            let as_kept = || (fs::symlink_metadata(&choices).unwrap().file_type().is_symlink() == (case == "link"), fs::metadata(&kept).unwrap().permissions().mode() & 0o777);
            let config = root.join("config");
            fs::set_permissions(&config, fs::Permissions::from_mode(0o500)).unwrap();
            let refused = save().is_err();
            fs::set_permissions(&config, fs::Permissions::from_mode(0o700)).unwrap();
            let mut wrong = Vec::new();
            if !refused || fs::read_to_string(&kept).unwrap() != before || as_kept() != (true, 0o600) {
                wrong.push(format!("refused, the list (link kept, mode) {:?}", as_kept()));
            }
            save().unwrap();
            if !fs::read_to_string(&kept).unwrap().contains("\nx-test/new=") || as_kept() != (true, 0o600) {
                wrong.push(format!("saved, the list (link kept, mode) {:?}", as_kept()));
            }
            assert!(wrong.is_empty(), "{case}: {wrong:?}");
        });
    }

    /// A list of choices at its limit reaches other programs whole, its
    /// last line as written (no `;`, no line break).
    #[test]
    fn a_full_choices_list_reaches_others_whole() {
        let scratch = crate::test_dir::new("for-others-full-");
        let bin = scratch.path().join("bin");
        fs::create_dir_all(&bin).unwrap();
        fs::write(bin.join("olo-viewer"), "").unwrap();
        let last = "image/png=chosen.desktop";
        let mut text = String::from("[Default Applications]\nx-test/long=");
        text.push_str(&"x".repeat(ASSOCIATION_LIMIT as usize - text.len() - ".desktop;\n".len() - last.len()));
        text.push_str(".desktop;\n");
        text.push_str(last);
        assert_eq!(text.len() as u64, ASSOCIATION_LIMIT);
        let choices = scratch.path().join("default-apps.list");
        fs::write(&choices, &text).unwrap();
        let defaults = for_others(&bin, &choices).1.unwrap();
        let end = &defaults[defaults.len().saturating_sub(40)..];
        assert!(defaults.len() as u64 <= ASSOCIATION_LIMIT && defaults.contains(&format!("\n{last}")) && !defaults.contains("image/png=olo."), "{} bytes, ending {end:?}", defaults.len());
    }

    #[test]
    fn olo_opens_for_others() {
        let scratch = crate::test_dir::new("for-others-");
        let dir = scratch.path();
        let bin = dir.join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        for b in ["olo-viewer", "olo-styled-edit"] {
            std::fs::write(bin.join(b), "").unwrap();
        }
        let (entries, defaults) = for_others(&bin, &dir.join("no-choices"));
        let defaults = defaults.unwrap();
        // Tracker isn't there: no entry for it.
        let names: Vec<&str> = entries.iter().map(|(n, _)| n.as_str()).collect();
        assert_eq!(names, ["olo.viewer.desktop", "olo.styled-edit.desktop"]);
        let viewer = &entries[0].1;
        assert!(viewer.contains(&format!("Exec=\"{}\" %F", bin.join("olo-viewer").display())));
        assert!(viewer.contains("NoDisplay=true") && viewer.contains(WRITTEN));
        if !mime::known().is_empty() {
            assert!(viewer.contains("image/png;") && viewer.contains("application/pdf;"));
            assert!(defaults.contains("\ntext/x-csrc=olo.styled-edit.desktop;\n"));
            // Web pages and links aren't Olo's to take.
            assert!(!defaults.contains("text/html=") && !defaults.contains("x-scheme-handler/https"));
        }
        // The cache lists them, and entries in folders by their ids.
        let apps = dir.join("applications");
        std::fs::create_dir_all(apps.join("kde")).unwrap();
        for (n, t) in &entries {
            std::fs::write(apps.join(n), t).unwrap();
        }
        std::fs::write(apps.join("kde/okular.desktop"), "[Desktop Entry]\nType=Application\nName=Okular\nMimeType=application/pdf;\n").unwrap();
        std::fs::write(apps.join("gone.desktop"), "[Desktop Entry]\nType=Application\nName=Gone\nHidden=true\nMimeType=application/pdf;\n").unwrap();
        let cache = mime_cache(&apps).unwrap();
        assert!(cache.starts_with("[MIME Cache]\n"));
        if !mime::known().is_empty() {
            assert!(cache.contains("\napplication/pdf=kde-okular.desktop;olo.viewer.desktop;\n"), "{cache}");
        }
    }

    #[test]
    fn targets() {
        assert!(matches!(Target::parse("file:///tmp/a%20b"), Target::Path(p) if p == Path::new("/tmp/a b")));
        assert!(matches!(Target::parse("file:/tmp/a%20b"), Target::Path(p) if p == Path::new("/tmp/a b")));
        assert!(matches!(Target::parse("FILE://localhost/var/tmp/a%20b.png#L10"), Target::Path(p) if p == Path::new("/var/tmp/a b.png")));
        assert!(matches!(Target::parse("file://localhost./var/tmp/a.png"), Target::Path(p) if p == Path::new("/var/tmp/a.png")));
        assert!(matches!(Target::parse("file:///var/tmp/a%23b%3Fc.png?v=1"), Target::Path(p) if p == Path::new("/var/tmp/a#b?c.png")));
        assert!(matches!(Target::parse("https://x"), Target::Url(_)));
        assert!(matches!(Target::parse("/etc/hosts"), Target::Path(_)));

        // Non-local, malformed, dot-only, invalid-%-escape, and NUL file URIs
        // must never parse as local paths, must never classify as local files,
        // and must fail with InvalidInput at the open dispatch boundary.
        for bad in [
            "file://other-host/var/tmp/x.png",
            "FILE://other-host/var/tmp/x.png",
            "file://",
            "file:relative.png",
            "file://./var/tmp/x.png",
            "file://../var/tmp/x.png",
            "file://localhost../var/tmp/x.png",
            "file:///tmp/bad%00name.png",
            "file:///tmp/bad%2G.png",
            "file:///tmp/delta%+0.png",
            "file:///tmp/gain%+1.png",
            "file:///tmp/trunc%",
        ] {
            let t = Target::parse(bad);
            assert!(matches!(t, Target::Url(_)), "expected Url for rejected {bad}, got {t:?}");
            assert_eq!(t.mime(), "x-scheme-handler/file", "rejected {bad} must not sniff as a local file");
            let mut looked_up = false;
            let err = resolve_open_plan_with(&t, |_| {
                looked_up = true;
                Some(Handler::Ours("olo-viewer"))
            })
            .err()
            .expect("rejected file URI must not resolve a handler");
            assert!(!looked_up, "rejected {bad} must fail before handler lookup");
            assert_eq!(err.kind(), io::ErrorKind::InvalidInput, "expected InvalidInput for {bad}");
            let open_err = open(&t).unwrap_err();
            assert_eq!(open_err.kind(), io::ErrorKind::InvalidInput, "open() must reject {bad}");
        }

        // Valid file: URL passed directly as Target::Url resolves as Target::Path,
        // using a built-in Olo MIME rule so it never depends on host shared-mime-info.
        let direct = Target::Url("file:///var/tmp/olo-test-nonexistent.olo-backup".into());
        assert_eq!(direct.mime(), mime::SETTINGS_BACKUP);
        let plan = resolve_open_plan_with(&direct, |m| (m == mime::SETTINGS_BACKUP).then_some(Handler::Ours("olo-preferences"))).unwrap();
        assert!(matches!(plan, OpenPlan::Direct(ref argv) if argv.last().is_some_and(|a| a == "/var/tmp/olo-test-nonexistent.olo-backup")));

        // This computer's own hostname is accepted in local file: URIs (matching GNU `ls --hyperlink`).
        if let Some(host) = local_hostname() {
            let own = format!("file://{host}/var/tmp/shot.png");
            assert!(matches!(Target::parse(&own), Target::Path(p) if p == Path::new("/var/tmp/shot.png")));
        }

        // `%u` desktop-entry formatting percent-encodes `#`, `?`, `%`, spaces, and resolves relative paths.
        let entry = DesktopEntry {
            id: "test-viewer".into(),
            path: PathBuf::from("/usr/share/applications/test-viewer.desktop"),
            name: "Test Viewer".into(),
            generic_name: None,
            comment: None,
            exec: Some("test-viewer %u".into()),
            icon: None,
            categories: Vec::new(),
            mime_types: Vec::new(),
            no_display: false,
            terminal: false,
            startup_wm_class: None,
            ..Default::default()
        };
        let parsed = Target::parse("file://localhost/var/tmp/a%23b%3Fc%20d.pdf");
        let argv = command_line(&entry, &parsed).unwrap();
        assert_eq!(argv[1], OsString::from("file:///var/tmp/a%23b%3Fc%20d.pdf"));
        assert!(matches!(Target::parse(argv[1].to_str().unwrap()), Target::Path(p) if p == Path::new("/var/tmp/a#b?c d.pdf")));

        let rel_argv = command_line(&entry, &Target::Path(PathBuf::from("reports/a b.pdf"))).unwrap();
        let rel_url = rel_argv[1].to_str().unwrap();
        assert!(rel_url.starts_with("file:///"), "relative path must resolve to absolute file:/// URI: {rel_url}");
        assert!(rel_url.ends_with("/reports/a%20b.pdf"), "unexpected relative URL: {rel_url}");

        // Multi-file batch expansion expands at the actual `%U`/`%F` placeholder token,
        // unaffected by matching literal arguments or escaped `%%U`.
        let batch_u = DesktopEntry { exec: Some("app --caption /srv/a %U".into()), ..entry.clone() };
        let batch_argv = command_line_for_many(&batch_u, &[PathBuf::from("/srv/a"), PathBuf::from("/srv/b")]).unwrap();
        assert_eq!(batch_argv, vec![OsString::from("app"), "--caption".into(), "/srv/a".into(), "file:///srv/a".into(), "file:///srv/b".into()]);
        let batch_f = DesktopEntry { exec: Some("app --fmt %%U %F".into()), ..entry.clone() };
        let batch_f_argv = command_line_for_many(&batch_f, &[PathBuf::from("/srv/a"), PathBuf::from("/srv/b")]).unwrap();
        assert_eq!(batch_f_argv, vec![OsString::from("app"), "--fmt".into(), "%U".into(), "/srv/a".into(), "/srv/b".into()]);

        // Non-UTF-8 Unix path is rejected cleanly before launching an Olo handler —
        // including via `Handler::Entry` with `Terminal=true` (`olo-terminal`) or `olo-viewer`.
        #[cfg(unix)]
        {
            use std::os::unix::ffi::OsStringExt;
            let raw = PathBuf::from(OsString::from_vec(b"/var/tmp/\xff.png".to_vec()));
            let err = resolve_open_plan_with(&Target::Path(raw.clone()), |_| Some(Handler::Ours("olo-viewer"))).err().expect("non-UTF-8 path must not spawn Olo handler");
            assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
            let err2 = open_with(&Handler::Ours("olo-viewer"), std::slice::from_ref(&raw)).unwrap_err();
            assert_eq!(err2.kind(), io::ErrorKind::InvalidInput);
            let term_entry = DesktopEntry { exec: Some("vim %f".into()), terminal: true, ..entry.clone() };
            let err3 = resolve_open_plan_with(&Target::Path(raw.clone()), |_| Some(Handler::Entry(Box::new(term_entry.clone()))))
                .err()
                .expect("Terminal=true entry must reject non-UTF-8 before spawning olo-terminal");
            assert_eq!(err3.kind(), io::ErrorKind::InvalidInput);
            let err4 = open_with(&Handler::Entry(Box::new(term_entry)), std::slice::from_ref(&raw)).unwrap_err();
            assert_eq!(err4.kind(), io::ErrorKind::InvalidInput);
            let olo_entry = DesktopEntry { exec: Some("olo-viewer %F".into()), terminal: false, ..entry };
            let err5 = open_with(&Handler::Entry(Box::new(olo_entry)), &[raw]).unwrap_err();
            assert_eq!(err5.kind(), io::ErrorKind::InvalidInput);
        }
    }
}

#[cfg(test)]
mod opens {
    use super::*;

    /// What each of Olo's apps opens is said once (`OPENS`): the one a
    /// kind opens in first, then the others offered for it.
    #[test]
    fn what_olos_apps_open() {
        mime::with_test_database(check_app_associations);
    }

    fn check_app_associations() {
        const DOCX: &str = "application/vnd.openxmlformats-officedocument.wordprocessingml.document";
        // A second office program claims the same suffix with a lower weight.
        let word = kind_of("Compare A.B and A.B - edits CLEAN (1) (1).docx", false);
        assert_eq!(word, DOCX);
        assert_eq!(ours_among(&word, |_| true), Some("olo-viewer"));
        assert_eq!(ours_for(&word), ["olo-viewer", "olo-styled-edit"]);
        assert_eq!(ours_for("application/vnd.oasis.opendocument.text"), ["olo-viewer", "olo-styled-edit"]);
        assert_eq!(ours_for("text/plain"), ["olo-styled-edit", "olo-viewer"]);
        assert_eq!(ours_for("text/markdown"), ["olo-styled-edit", "olo-viewer"]);
        assert_eq!(ours_for("application/rtf"), ["olo-styled-edit", "olo-viewer"]);
        assert_eq!(ours_for("text/html"), ["olo-chrome", "olo-styled-edit", "olo-browser", "olo-viewer"]);
        assert_eq!(ours_for("image/png"), ["olo-viewer"]);
        assert_eq!(ours_for("application/epub+zip"), ["olo-viewer"]);
        assert_eq!(ours_for("application/x-7z-compressed"), ["olo-viewer"]);
        assert_eq!(ours_for("application/vnd.openxmlformats-officedocument.spreadsheetml.sheet"), ["olo-viewer"]);
        assert_eq!(ours_for("inode/directory"), ["olo-tracker"]);
        assert_eq!(ours_for("x-scheme-handler/https"), ["olo-chrome", "olo-browser"]);
        for mime in WEB {
            assert_eq!(ours_among(mime, |_| true), Some("olo-chrome"));
            assert_eq!(ours_among(mime, |bin| bin == "olo-browser"), None);
        }
        assert_eq!(ours_for("x-scheme-handler/tel"), ["olo-phone"]);
        assert_eq!(crate::mime::for_url("tel:+16505550100"), "x-scheme-handler/tel");
        assert!(ours_for("application/x-nothing-olo-opens").is_empty());
        // Broader kinds: a kind of text or of XML is StyledEdit's, after
        // the app for the kind itself; a picture that is XML stays the
        // Viewer's, and can be edited.
        assert_eq!(ours_ranked("application/x-desktop"), [(1, "olo-styled-edit"), (2, "olo-viewer")]);
        assert_eq!(ours_for("image/svg+xml"), ["olo-viewer", "olo-styled-edit"]);
        assert_eq!(ours_among("application/x-desktop", |_| true), None);
        // Every app named is one of Olo's programs, and every kind is a
        // type or a family.
        for app in OPENS {
            assert!(app.bin.starts_with("olo-"), "{}", app.bin);
            for k in app.opens.iter().chain(app.narrower).chain(app.also) {
                assert!(k.split_once('/').is_some_and(|(a, b)| !a.is_empty() && !b.is_empty()), "{}: {k}", app.bin);
            }
        }
        // Keep a glob in tests/fixtures/mime/globs2 for each extension
        // the Viewer and StyledEdit can open.
        let viewer = "svg svgz pdf pptx ppsx potx md markdown docx odt rtf odp xlsx xlsm xlsb xls ods csv tsv ttf otf ttc opus aiff wma mka mp3 flac ogg wav m4a mp4 mkv webm mov avi \
                      jar apk epub zip tar gz tgz bz2 xz zst 7z rar tar.gz tar.bz2 tar.xz tar.zst cpio iso png jpg jpeg gif webp avif heic tiff bmp ico jxl txt log json toml yaml xml html rs py sh c";
        let edit = "md markdown docx odt rtf txt log json toml yaml yml xml html rs py sh c h cpp js css csv sql";
        let mut missing = Vec::new();
        for (bin, exts) in [("olo-viewer", viewer), ("olo-styled-edit", edit)] {
            for ext in exts.split_whitespace() {
                let kind = kind_of(&format!("a.{ext}"), false);
                if !ours_for(&kind).contains(&bin) {
                    missing.push(format!("{bin} .{ext} ({kind})"));
                }
            }
        }
        assert!(missing.is_empty(), "not offered for what they open: {missing:#?}");
        assert_eq!(kind_of("a.json", false), "application/json", "not the schema, which claims the name alike");
        assert_eq!(kind_of("a.otf", false), "font/otf");
    }

    /// How long a name's kind takes (`cargo test --release -p olo-xdg
    /// kind_cost -- --ignored --nocapture`).
    #[test]
    #[ignore]
    fn kind_cost() {
        for name in ["notes.txt", "a.json", "a.py", "report.docx", "a.ogg", "archive.tar.gz", "README"] {
            let t = std::time::Instant::now();
            let mut n = 0;
            for _ in 0..100_000 {
                n += kind_of(std::hint::black_box(name), false).len();
            }
            println!("{name}: {:.0} ns a name ({})", t.elapsed().as_secs_f64() * 1e9 / 100_000.0, n / 100_000);
        }
    }

    /// How long working out one kind's Open With takes, cold (`cargo test
    /// --release -p olo-xdg open_with_cost -- --ignored --nocapture`).
    #[test]
    #[ignore]
    fn open_with_cost() {
        for kind in ["application/vnd.openxmlformats-officedocument.wordprocessingml.document", "text/plain", "image/png", "application/x-nothing"] {
            let t = std::time::Instant::now();
            let n = handlers_for(kind).len();
            let d = handler(kind).is_some();
            println!("{kind}: {n} offered, a default {d}, in {:.2} ms", t.elapsed().as_secs_f64() * 1e3);
        }
    }
}

#[cfg(test)]
mod live {
    /// Prints who opens a few types here. `cargo test -p olo-xdg -- --ignored --nocapture`
    #[test]
    #[ignore]
    fn handlers() {
        for m in ["x-scheme-handler/https", "image/png", "text/x-rust", "inode/directory", "application/pdf", "application/x-iso9660-image"] {
            println!("{m}: {:?}", super::handler(m).map(|h| h.name()));
        }
    }

    /// What `for_others` makes of the installed programs, and how long it takes.
    #[test]
    #[ignore]
    fn for_others() {
        let bin = std::path::PathBuf::from(std::env::var_os("HOME").unwrap()).join(".local/bin");
        let t = std::time::Instant::now();
        let (entries, defaults) = super::for_others(&bin, &super::choices_file());
        let defaults = defaults.unwrap();
        println!("{:?} for {} types", t.elapsed(), defaults.lines().count());
        for (n, e) in &entries {
            println!("{n}: {} bytes, {} types", e.len(), e.matches(';').count());
        }
        // OLO_CACHE_OF=DIR prints the cache that folder would get.
        if let Some(dir) = std::env::var_os("OLO_CACHE_OF") {
            print!("{}", super::mime_cache(std::path::Path::new(&dir)).unwrap());
        }
        // OLO_FOR_OTHERS=HOME writes them there, to try with GIO.
        if let Some(home) = std::env::var_os("OLO_FOR_OTHERS").map(std::path::PathBuf::from) {
            let apps = home.join(".local/share/applications");
            std::fs::create_dir_all(&apps).unwrap();
            std::fs::create_dir_all(home.join(".config")).unwrap();
            for (n, e) in &entries {
                std::fs::write(apps.join(n), e).unwrap();
            }
            std::fs::write(apps.join("mimeinfo.cache"), super::mime_cache(&apps).unwrap()).unwrap();
            std::fs::write(home.join(".config/olo-mimeapps.list"), defaults).unwrap();
        }
    }
}
