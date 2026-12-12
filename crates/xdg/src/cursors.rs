//! Cursor themes: freedesktop's Xcursor themes (a `cursors` folder in an
//! icon theme's, GNOME's Adwaita and KDE's Breeze among them), which a
//! person can choose for the pointer instead of Olo's own (Preferences ▸
//! Appearance ▸ Pointer; app_server's `cursor.rs` draws the one chosen).
//! Which themes are installed, where a theme's cursor of a name is
//! (through the themes it inherits from, as libXcursor looks), and a
//! cursor file's pictures. It reads the table of contents once and can
//! decode the first frame of each size without reading the other frames.

use std::{
    fs::{File, OpenOptions},
    io::{self, Read as _},
    os::unix::fs::{FileExt as _, OpenOptionsExt as _},
    path::{Path, PathBuf},
    sync::Arc,
};

/// Olo's own pointer as other programs read it (`CURSOR_THEME`, written
/// by app_server): never a theme to choose.
const OWN: &str = crate::CURSOR_THEME;
const INDEX_BYTES: u64 = 64 * 1024;
const CURSOR_BYTES: u64 = 64 * 1024 * 1024;
const MAX_TOC: u32 = 4096;
const MAX_PARENTS: usize = 16;

/// The size a cursor theme is drawn at on a screen of scale 1: GNOME's
/// and KDE's (`cursor-size`), what themes are made for (Adwaita has 24,
/// 30, 36, 48, 72 and 96: 24 at 1×, 1.25×, 1.5×, 2×, 3× and 4×).
pub const SIZE: u32 = 24;

/// The pointer's size at 1× as other programs are told it (GSettings'
/// `cursor-size`) for `Appearance::pointer` `pointer`: Olo's own, or a
/// theme's.
pub fn size_of(pointer: &str) -> u32 {
    if pointer.is_empty() { crate::CURSOR_SIZE } else { SIZE }
}

/// A cursor theme installed: its folder's name (what the setting holds)
/// and its own name for itself (`index.theme`'s `Name`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Theme {
    pub id: String,
    pub name: String,
}

/// Where icon themes are, the person's own first: `XDG_DATA_HOME`'s
/// icons, `~/.icons`, each of `XDG_DATA_DIRS`' icons, and
/// `/usr/share/pixmaps` (libXcursor's places).
pub fn icon_dirs() -> Vec<PathBuf> {
    let home = std::env::var_os("HOME").map(PathBuf::from);
    let data_home = std::env::var_os("XDG_DATA_HOME").map(PathBuf::from).filter(|p| p.is_absolute()).or_else(|| home.as_ref().map(|h| h.join(".local/share")));
    let data = std::env::var("XDG_DATA_DIRS").ok().filter(|d| !d.is_empty()).unwrap_or_else(|| "/usr/local/share:/usr/share".into());
    let mut dirs: Vec<PathBuf> = data_home.map(|d| d.join("icons")).into_iter().chain(home.map(|h| h.join(".icons"))).collect();
    dirs.extend(data.split(':').filter(|d| d.starts_with('/')).map(|d| Path::new(d).join("icons")));
    dirs.push("/usr/share/pixmaps".into());
    let mut once: Vec<PathBuf> = Vec::new();
    for d in dirs {
        if !once.contains(&d) {
            once.push(d);
        }
    }
    once
}

/// Every cursor theme in `dirs` ([`icon_dirs`]), by name: a folder with
/// a `cursors` folder in it, the first of a name found (the person's
/// own before the system's). Olo's own pointer, written as a theme for
/// other programs, is left out.
pub fn themes_in(dirs: &[PathBuf]) -> Vec<Theme> {
    let mut found: Vec<Theme> = Vec::new();
    let generated = generated_dirs(dirs);
    for dir in dirs {
        let Ok(entries) = std::fs::read_dir(dir) else { continue };
        for entry in entries.flatten() {
            let Ok(id) = entry.file_name().into_string() else { continue };
            if !valid_id(&id) || found.iter().any(|t| t.id == id) {
                continue;
            }
            let Some(at) = outside_generated(&entry.path(), &generated) else { continue };
            if outside_generated(&at.join("cursors"), &generated).is_none_or(|p| !p.is_dir()) {
                continue;
            }
            let name = index_value(&at, "Name", &generated).filter(|n| !n.is_empty()).unwrap_or_else(|| id.clone());
            found.push(Theme { id, name });
        }
    }
    found.sort_by_cached_key(|t| (t.name.to_lowercase(), t.id.clone()));
    found
}

/// Every cursor theme installed ([`themes_in`] the [`icon_dirs`]).
pub fn themes() -> Vec<Theme> {
    themes_in(&icon_dirs())
}

/// A key of `[Icon Theme]` in the theme at `dir`'s `index.theme`.
fn index_value(dir: &Path, key: &str, generated: &[PathBuf]) -> Option<String> {
    let path = outside_generated(&dir.join("index.theme"), generated)?;
    let file = bounded_file(&path, INDEX_BYTES).ok()?;
    let mut text = String::new();
    file.take(INDEX_BYTES + 1).read_to_string(&mut text).ok()?;
    if text.len() as u64 > INDEX_BYTES {
        return None;
    }
    let mut section = "";
    for line in text.lines().map(str::trim) {
        if let Some(name) = line.strip_prefix('[').and_then(|l| l.strip_suffix(']')) {
            section = name;
        } else if section == "Icon Theme"
            && let Some((k, v)) = line.split_once('=')
            && k.trim() == key
        {
            return Some(v.trim().to_owned());
        }
    }
    None
}

/// A theme ID names one ordinary directory. Olo's generated theme is
/// only an output of the cursor writer.
pub fn valid_id(id: &str) -> bool {
    !matches!(id, "" | "." | ".." | OWN) && !id.contains('/') && !id.chars().any(char::is_control)
}

fn generated_dirs(dirs: &[PathBuf]) -> Vec<PathBuf> {
    dirs.iter().filter_map(|dir| dir.join(OWN).canonicalize().ok()).collect()
}

fn outside_generated(path: &Path, generated: &[PathBuf]) -> Option<PathBuf> {
    let path = path.canonicalize().ok()?;
    generated.iter().all(|own| !path.starts_with(own)).then_some(path)
}

/// Resolve inheritance once before looking up individual cursor names.
pub struct ThemeFiles {
    folders: Vec<PathBuf>,
    generated: Vec<PathBuf>,
}

impl ThemeFiles {
    pub fn new(dirs: &[PathBuf], id: &str) -> Self {
        let generated = generated_dirs(dirs);
        let mut folders = Vec::new();
        if valid_id(id) {
            let mut themes = vec![id.to_owned()];
            let mut visited = Vec::new();
            let mut i = 0;
            while let Some(theme) = themes.get(i).cloned() {
                i += 1;
                for dir in dirs {
                    let Some(at) = outside_generated(&dir.join(&theme), &generated) else { continue };
                    if visited.contains(&at) || !at.is_dir() {
                        continue;
                    }
                    if let Some(cursors) = outside_generated(&at.join("cursors"), &generated).filter(|p| p.is_dir()) {
                        folders.push(cursors);
                    }
                    for parent in index_value(&at, "Inherits", &generated).unwrap_or_default().split(',').map(str::trim).filter(|p| valid_id(p)) {
                        if themes.len() == MAX_PARENTS {
                            break;
                        }
                        if !themes.iter().any(|t| t == parent) {
                            themes.push(parent.to_owned());
                        }
                    }
                    visited.push(at);
                }
            }
        }
        Self { folders, generated }
    }

    /// The theme's own files precede inherited files, regardless of
    /// which alias supplies a name.
    pub fn find(&self, names: &[&str]) -> Option<PathBuf> {
        self.folders.iter().find_map(|folder| {
            names.iter().filter(|n| valid_id(n)).find_map(|n| outside_generated(&folder.join(n), &self.generated).filter(|p| p.is_file()))
        })
    }
}

const MAGIC: &[u8; 4] = b"Xcur";
const IMAGE: u32 = 0xfffd_0002;
/// A picture's side at most (the format allows 32,767; no pointer is
/// larger, and a broken file asks for no more than this).
const MOST: u32 = 1024;

/// A cursor file's pictures: the first of each size (the rest are an
/// animation's frames), by nominal size, smallest first, and where each
/// is in the file.
#[derive(Debug, Clone)]
pub struct Sizes {
    file: Arc<File>,
    sizes: Vec<(u32, u64)>,
}

/// A cursor's picture: `width` × `height` premultiplied RGBA pixels (as
/// the file has them, premultiplied ARGB, in bytes R, G, B, A), its hot
/// pixel at `hotspot`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Picture {
    pub width: u32,
    pub height: u32,
    pub hotspot: (u32, u32),
    pub rgba: Vec<u8>,
}

fn bad(what: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, format!("not a cursor file: {what}"))
}

fn words<const N: usize>(bytes: &[u8]) -> [u32; N] {
    std::array::from_fn(|i| u32::from_le_bytes([bytes[i * 4], bytes[i * 4 + 1], bytes[i * 4 + 2], bytes[i * 4 + 3]]))
}

fn bounded_file(path: &Path, limit: u64) -> io::Result<File> {
    let file = OpenOptions::new().read(true).custom_flags(libc::O_NONBLOCK).open(path)?;
    let meta = file.metadata()?;
    if !meta.is_file() || meta.len() > limit {
        return Err(bad("expected a bounded regular file"));
    }
    Ok(file)
}

#[cfg(test)]
thread_local! {
    static TOC_LOOKUPS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

impl Sizes {
    /// The sizes of the cursor file at `path`, from its table of contents
    /// (a few hundred bytes read, not its pictures).
    pub fn read(path: &Path) -> io::Result<Sizes> {
        let file = bounded_file(path, CURSOR_BYTES)?;
        let mut head = [0u8; 16];
        file.read_exact_at(&mut head, 0)?;
        let [_, header, _, count] = words::<4>(&head);
        if &head[..4] != MAGIC || header < 16 || count == 0 || count > MAX_TOC {
            return Err(bad("its header"));
        }
        let mut toc = vec![0u8; count as usize * 12];
        file.read_exact_at(&mut toc, header as u64)?;
        let mut first = vec![None; MOST as usize + 1];
        for entry in toc.as_chunks::<12>().0 {
            let [kind, nominal, at] = words::<3>(entry);
            if kind == IMAGE && nominal != 0 && let Some(slot) = first.get_mut(nominal as usize) {
                #[cfg(test)]
                TOC_LOOKUPS.with(|n| n.set(n.get() + 1));
                slot.get_or_insert(u64::from(at));
            }
        }
        let sizes: Vec<_> = first.into_iter().enumerate().filter_map(|(n, at)| Some((n as u32, at?))).collect();
        if sizes.is_empty() {
            return Err(bad("no pictures"));
        }
        Ok(Sizes { file: Arc::new(file), sizes })
    }

    /// Its nominal sizes, smallest first.
    pub fn nominal(&self) -> impl Iterator<Item = u32> + '_ {
        self.sizes.iter().map(|(n, _)| *n)
    }

    /// The size nearest `want` pixels (the larger of two as near).
    pub fn nearest(&self, want: f64) -> u32 {
        self.nominal().min_by(|a, b| (*a as f64 - want).abs().total_cmp(&(*b as f64 - want).abs()).then(b.cmp(a))).unwrap_or(SIZE)
    }

    /// The picture of nominal size `nominal` (the first frame, for an
    /// animated cursor), read from the file now.
    pub fn picture(&self, nominal: u32) -> io::Result<Picture> {
        let index = self.sizes.binary_search_by_key(&nominal, |&(n, _)| n).map_err(|_| bad("no picture of that size"))?;
        self.read_picture(nominal, self.sizes[index].1)
    }

    /// The first picture of each nominal size, in order.
    pub fn pictures(&self) -> impl Iterator<Item = (u32, io::Result<Picture>)> + '_ {
        self.sizes.iter().map(|&(nominal, at)| (nominal, self.read_picture(nominal, at)))
    }

    fn read_picture(&self, nominal: u32, at: u64) -> io::Result<Picture> {
        let file = &self.file;
        let mut head = [0u8; 36];
        file.read_exact_at(&mut head, at)?;
        let [header, kind, size, _version, width, height, x, y, _delay] = words::<9>(&head);
        if header != 36 || kind != IMAGE || size != nominal || width == 0 || height == 0 || width > MOST || height > MOST {
            return Err(bad("a picture's header"));
        }
        let mut argb = vec![0u8; (width * height * 4) as usize];
        file.read_exact_at(&mut argb, at + 36)?;
        // (Little-endian ARGB words: B, G, R, A in memory.)
        for p in argb.as_chunks_mut::<4>().0 {
            p.swap(0, 2);
        }
        Ok(Picture { width, height, hotspot: (x.min(width - 1), y.min(height - 1)), rgba: argb })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A cursor file as a theme ships it: `sizes` (nominal, side, hot
    /// spot), each with a second frame after the first, in that order.
    fn file(sizes: &[(u32, u32, (u32, u32))]) -> Vec<u8> {
        let images: Vec<(u32, u32, (u32, u32), u8)> = sizes.iter().flat_map(|&(n, side, hot)| [(n, side, hot, 1u8), (n, side, hot, 2u8)]).collect();
        let mut out = Vec::new();
        let put = |out: &mut Vec<u8>, v: u32| out.extend_from_slice(&v.to_le_bytes());
        out.extend_from_slice(MAGIC);
        for v in [16, 0x1_0000, images.len() as u32] {
            put(&mut out, v);
        }
        let mut at = 16 + 12 * images.len() as u32;
        for &(n, side, _, _) in &images {
            for v in [IMAGE, n, at] {
                put(&mut out, v);
            }
            at += 36 + side * side * 4;
        }
        for &(n, side, hot, frame) in &images {
            for v in [36, IMAGE, n, 1, side, side, hot.0, hot.1, 50] {
                put(&mut out, v);
            }
            // Each pixel: blue, green, red and alpha in the file's order;
            // red the frame's number.
            for _ in 0..side * side {
                out.extend_from_slice(&[10, 20, frame, 200]);
            }
        }
        out
    }

    #[test]
    fn installed_themes_cannot_resolve_to_olos_generated_files() {
        let scratch = crate::test_dir::new("cursors-");
        let dir = scratch.path();
        let own = dir.join(OWN).join("cursors");
        let theirs = dir.join("Pretty/cursors");
        std::fs::create_dir_all(&own).unwrap();
        std::fs::create_dir_all(&theirs).unwrap();
        std::fs::write(own.join("help"), file(&[(24, 1, (0, 0))])).unwrap();
        std::fs::write(dir.join("Pretty/index.theme"), "[Icon Theme]\nInherits=Olo,Old\n").unwrap();
        std::os::unix::fs::symlink(dir.join(OWN), dir.join("Old")).unwrap();
        std::os::unix::fs::symlink(own.join("help"), theirs.join("help")).unwrap();
        let dirs = [dir.to_owned()];
        assert_eq!(themes_in(&dirs).iter().map(|t| t.id.as_str()).collect::<Vec<_>>(), ["Pretty"]);
        for id in [OWN, "Old", "Pretty", "..", "../Olo"] {
            assert!(ThemeFiles::new(&dirs, id).find(&["help"]).is_none(), "{id}");
        }
    }

    #[test]
    fn a_large_cursor_table_looks_up_each_slot_once() {
        let scratch = crate::test_dir::new("cursors-");
        let path = scratch.path().join("many-sizes");
        let sizes: Vec<_> = (1..=768).map(|nominal| (nominal, 1, (0, 0))).collect();
        std::fs::write(&path, file(&sizes)).unwrap();
        TOC_LOOKUPS.with(|n| n.set(0));
        let parsed = Sizes::read(&path).unwrap();
        assert_eq!(TOC_LOOKUPS.with(|n| n.get()), 2 * sizes.len());
        assert_eq!(parsed.nominal().count(), sizes.len());
        assert_eq!(parsed.picture(768).unwrap().rgba[0], 1, "the duplicate frame did not replace the first one");
    }

    /// A theme is found by its folder, with its name; another's cursors
    /// are found through `Inherits`; a picture is read at the size asked
    /// for, its first frame, in RGBA.
    #[test]
    fn a_theme_its_cursors_and_their_pictures() {
        let scratch = crate::test_dir::new("cursors-");
        let root = scratch.path();
        let (mine, system) = (root.join("home/icons"), root.join("usr/icons"));
        for (dir, theme, index, names) in [
            (&system, "Adwaita", "[Icon Theme]\nName=Adwaita\nInherits=Legacy,hicolor\n", &["default", "text"][..]),
            (&system, "Legacy", "[Icon Theme]\nName=Legacy\nInherits=Adwaita\n", &["help", "left_ptr"][..]),
            (&mine, "Pretty", "[Icon Theme]\nName=Pretty Cursors\n", &["left_ptr"][..]),
            // Olo's own, and an icon theme with no cursors: no choices.
            (&mine, OWN, "[Icon Theme]\nName=Olo\n", &["default"][..]),
            (&system, "hicolor", "[Icon Theme]\nName=Hicolor\n", &[][..]),
        ] {
            let at = dir.join(theme);
            std::fs::create_dir_all(at.join(if names.is_empty() { "48x48" } else { "cursors" })).unwrap();
            std::fs::write(at.join("index.theme"), index).unwrap();
            for name in names {
                std::fs::write(at.join("cursors").join(name), file(&[(24, 24, (3, 1)), (48, 48, (6, 2))])).unwrap();
            }
        }
        let dirs = [mine.clone(), system.clone()];
        let names: Vec<(String, String)> = themes_in(&dirs).into_iter().map(|t| (t.id, t.name)).collect();
        assert_eq!(names, [("Adwaita".into(), "Adwaita".into()), ("Legacy".into(), "Legacy".into()), ("Pretty".into(), "Pretty Cursors".into())]);

        // The theme's own first, any of the names; then what it inherits
        // (a loop of Inherits ends).
        let adwaita = ThemeFiles::new(&dirs, "Adwaita");
        let pretty = ThemeFiles::new(&dirs, "Pretty");
        assert_eq!(adwaita.find(&["help", "question_arrow"]), Some(system.join("Legacy/cursors/help")));
        assert_eq!(adwaita.find(&["left_ptr", "default"]), Some(system.join("Adwaita/cursors/default")));
        assert_eq!(pretty.find(&["default", "left_ptr"]), Some(mine.join("Pretty/cursors/left_ptr")));
        assert_eq!(pretty.find(&["text"]), None);
        assert_eq!(ThemeFiles::new(&dirs, "../usr/icons/Adwaita").find(&["default"]), None);

        let sizes = Sizes::read(&system.join("Adwaita/cursors/default")).unwrap();
        assert_eq!(sizes.nominal().collect::<Vec<_>>(), [24, 48]);
        // 24 at 1×, 48 at 2×; 36 (1.5×) as near to either: the larger.
        assert_eq!((sizes.nearest(24.0), sizes.nearest(48.0), sizes.nearest(36.0), sizes.nearest(30.0)), (24, 48, 48, 24));
        let p = sizes.picture(48).unwrap();
        assert_eq!((p.width, p.height, p.hotspot, p.rgba.len()), (48, 48, (6, 2), 48 * 48 * 4));
        assert_eq!(&p.rgba[..4], &[1, 20, 10, 200], "the first frame, in R, G, B, A");
        assert!(sizes.picture(30).is_err());

        // A file that isn't one, or cut short, is an error.
        let broken = root.join("broken");
        std::fs::write(&broken, b"Xcur\x10\0\0\0").unwrap();
        assert!(Sizes::read(&broken).is_err());
        let mut short = file(&[(24, 24, (3, 1))]);
        short.truncate(16 + 24 + 36 + 100);
        std::fs::write(&broken, &short).unwrap();
        assert!(Sizes::read(&broken).unwrap().picture(24).is_err());
    }
}
