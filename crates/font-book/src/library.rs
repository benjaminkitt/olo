//! One catalog entry per face. A family can span several files, and one
//! collection file can hold faces from several families.

use std::{
    collections::{HashMap, HashSet},
    fs::{self, File, Metadata},
    io::{self, Read},
    os::unix::{
        ffi::{OsStrExt, OsStringExt},
        fs::MetadataExt,
    },
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

use rustix::fs::{Mode, OFlags, open};
use serde_json::{Value, json};
use skrifa::MetadataProvider;
use ttf_parser::{Face, Tag, name_id};

pub const EXTENSIONS: &[&str] = &["ttf", "otf", "ttc", "otc"];
const MAX_BYTES: u64 = 64 << 20;
const MAX_FACES: usize = 16_384;
pub const ACTIVE: &str = "fonts/Font Book";
pub const REMOVED: &str = "olo/Removed Fonts";

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Source {
    Opened,
    Managed,
    Personal,
    Bundled,
    System,
    Removed,
}

impl Source {
    pub fn title(self) -> &'static str {
        olo_kit::words::tr(match self {
            Self::Opened => "Opened file",
            Self::Managed => "Font Book",
            Self::Personal => "User",
            Self::Bundled => "Olo",
            Self::System => "System",
            Self::Removed => "Removed",
        })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Stamp {
    dev: u64,
    ino: u64,
    change: (i64, i64),
    modified: (i64, i64),
    pub bytes: u64,
}

impl From<&Metadata> for Stamp {
    fn from(meta: &Metadata) -> Self {
        Self { dev: meta.dev(), ino: meta.ino(), change: (meta.ctime(), meta.ctime_nsec()), modified: (meta.mtime(), meta.mtime_nsec()), bytes: meta.len() }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Entry {
    pub path: PathBuf,
    pub stamp: Stamp,
    pub index: u32,
    pub faces: u32,
    pub source: Source,
    pub family: String,
    pub style: String,
    pub weight: u16,
    pub weights: Vec<u16>,
    pub variable: bool,
    pub mono: bool,
    pub glyphs: u16,
    search: String,
}

pub type Font = Arc<Entry>;

/// A file picked for preview can share its family and style with an
/// installed font. Only the original file can resume this preview.
#[derive(Clone)]
pub struct Opened {
    path: PathBuf,
    stamp: Stamp,
    index: u32,
}

impl Opened {
    pub fn snapshot(font: &Font) -> Option<Value> {
        if font.source != Source::Opened {
            return None;
        }
        let s = font.stamp;
        Some(json!({
            "path": font.path.as_os_str().as_bytes(),
            "stamp": [s.dev, s.ino, s.change, s.modified, s.bytes],
            "index": font.index
        }))
    }

    pub fn restore(value: &Value) -> Option<Self> {
        let raw = value["path"].as_array().filter(|b| b.len() <= 4096)?;
        let bytes = raw.iter().map(|b| u8::try_from(b.as_u64()?).ok()).collect::<Option<Vec<_>>>()?;
        if bytes.contains(&0) {
            return None;
        }
        let path = PathBuf::from(std::ffi::OsString::from_vec(bytes));
        let (dev, ino, change, modified, bytes) = serde_json::from_value(value["stamp"].clone()).ok()?;
        let index = u32::try_from(value["index"].as_u64()?).ok()?;
        if !path.is_absolute() || !accepts(&path) || index >= 128 || bytes > MAX_BYTES {
            return None;
        }
        Some(Self { path, stamp: Stamp { dev, ino, change, modified, bytes }, index })
    }

    pub fn read(&self) -> io::Result<Vec<Font>> {
        let (stamp, bytes) = read(&self.path, Some(self.stamp))?;
        let fonts = inspect(&self.path, stamp, &bytes, Source::Opened)?;
        if self.index as usize >= fonts.len() {
            return Err(io::Error::other(olo_kit::tr!("This font can’t be read.")));
        }
        Ok(fonts)
    }

    pub fn matches(&self, font: &Font) -> bool {
        font.source == Source::Opened && font.path == self.path && font.stamp == self.stamp && font.index == self.index
    }
}

pub struct Family {
    pub name: String,
    pub styles: Vec<Font>,
}

pub const FILTERS: &[&str] = &["All Fonts", "My Fonts", "Fixed Width", "Variable", "Removed"];

pub fn families(entries: &[Font], filter: usize, search: &str) -> Vec<Family> {
    let search = search.to_lowercase();
    let words: Vec<_> = search.split_whitespace().collect();
    let mut groups = HashMap::<&str, Vec<Font>>::new();
    for face in entries {
        let show = match filter {
            1 => matches!(face.source, Source::Managed | Source::Personal),
            2 => face.mono && face.source != Source::Removed,
            3 => face.variable && face.source != Source::Removed,
            4 => face.source == Source::Removed,
            _ => face.source != Source::Removed,
        };
        if show && words.iter().all(|word| face.search.contains(word)) {
            groups.entry(&face.family).or_default().push(face.clone());
        }
    }
    let mut families: Vec<_> = groups
        .into_iter()
        .map(|(name, mut styles)| {
            styles.sort_by(|a, b| {
                let key = |f: &Entry| (f.style != "Regular", f.weight.abs_diff(400), f.source);
                key(a).cmp(&key(b)).then_with(|| a.style.cmp(&b.style)).then_with(|| a.path.cmp(&b.path))
            });
            Family { name: name.to_owned(), styles }
        })
        .collect();
    families.sort_by_cached_key(|family| family.name.to_lowercase());
    families
}

pub fn safe_name(text: &str) -> String {
    text.chars().filter(|&c| !c.is_control() && !matches!(c, '\u{2028}'..='\u{202e}' | '\u{2066}'..='\u{2069}')).take(160).collect::<String>().trim().to_owned()
}

pub fn name(face: &Face<'_>, id: u16) -> Option<String> {
    face.names()
        .into_iter()
        .filter(|n| n.name_id == id && n.is_unicode() && !n.name.is_empty() && n.name.len() <= 4096)
        .min_by_key(|n| n.language_id != 0x409)
        .and_then(|n| n.to_string())
        .map(|text| safe_name(&text))
        .filter(|text| !text.is_empty())
}

pub fn accepts(path: &Path) -> bool {
    path.extension().and_then(|s| s.to_str()).is_some_and(|s| EXTENSIONS.iter().any(|ext| ext.eq_ignore_ascii_case(s)))
}

pub fn read(path: &Path, expected: Option<Stamp>) -> io::Result<(Stamp, Vec<u8>)> {
    let mut file = File::from(open(path, OFlags::RDONLY | OFlags::NONBLOCK | OFlags::CLOEXEC | OFlags::NOFOLLOW, Mode::empty())?);
    let meta = file.metadata()?;
    let stamp = Stamp::from(&meta);
    if !meta.is_file() || stamp.bytes > MAX_BYTES {
        return Err(io::Error::other(olo_kit::tr!("Choose a regular font file up to 64 MiB.")));
    }
    let changed = || io::Error::other(olo_kit::tr!("The font file changed. Refresh the list and try again."));
    if expected.is_some_and(|old| old != stamp) {
        return Err(changed());
    }
    let mut bytes = Vec::with_capacity(stamp.bytes as usize);
    (&mut file).take(stamp.bytes + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 != stamp.bytes || Stamp::from(&file.metadata()?) != stamp {
        return Err(changed());
    }
    Ok((stamp, bytes))
}

pub fn inspect(path: &Path, stamp: Stamp, bytes: &[u8], source: Source) -> io::Result<Vec<Font>> {
    let invalid = || io::Error::other(olo_kit::tr!("This file doesn’t contain a readable TrueType or OpenType font."));
    let faces = ttf_parser::fonts_in_collection(bytes).unwrap_or(1);
    if !(1..=128).contains(&faces) || !accepts(path) {
        return Err(invalid());
    }
    (0..faces)
        .map(|index| {
            let face = Face::parse(bytes, index).map_err(|_| invalid())?;
            let font = skrifa::FontRef::from_index(bytes, index).map_err(|_| invalid())?;
            let t = face.tables();
            if !font.charmap().mappings().take(4096).any(|(code, glyph)| char::from_u32(code).is_some() && glyph.to_u32() < u32::from(face.number_of_glyphs()))
                || t.hmtx.is_none()
                || (t.glyf.is_none() && t.cff.is_none() && t.cff2.is_none() && t.sbix.is_none() && t.cbdt.is_none() && t.ebdt.is_none())
            {
                return Err(invalid());
            }
            let family = name(&face, name_id::TYPOGRAPHIC_FAMILY).or_else(|| name(&face, name_id::FAMILY)).ok_or_else(invalid)?;
            let style = name(&face, name_id::TYPOGRAPHIC_SUBFAMILY).or_else(|| name(&face, name_id::SUBFAMILY)).unwrap_or_else(|| "Regular".into());
            let mut weight = face.weight().to_number();
            let mut weights = Vec::new();
            if let Some(axis) = face.variation_axes().into_iter().find(|a| a.tag == Tag::from_bytes(b"wght")) {
                weight = axis.def_value.round() as u16;
                let low = axis.min_value.ceil() as u16;
                let high = axis.max_value.floor() as u16;
                weights.extend([low, weight, high]);
                weights.extend((100..=900).step_by(100).filter(|w| (low..=high).contains(w)));
                weights.sort_unstable();
                weights.dedup();
            }
            let search = format!("{family} {style} {}", path.file_name().unwrap_or_default().to_string_lossy()).to_lowercase();
            Ok(Arc::new(Entry {
                path: path.to_owned(),
                stamp,
                index,
                faces,
                source,
                family,
                style,
                weight,
                weights,
                variable: face.is_variable(),
                mono: face.is_monospaced(),
                glyphs: face.number_of_glyphs(),
                search,
            }))
        })
        .collect()
}

pub struct Batch {
    pub entries: Vec<Font>,
    pub folders: Vec<PathBuf>,
    pub skipped: usize,
    pub complete: bool,
}

pub fn roots() -> Vec<(PathBuf, Source)> {
    let mut roots = Vec::new();
    let user = olo_xdg::user_data_home();
    if let Some(home) = &user {
        roots.push((home.join(ACTIVE), Source::Managed));
        roots.push((home.join(REMOVED), Source::Removed));
        roots.push((home.join("fonts"), Source::Personal));
    }
    if let Some(home) = olo_xdg::home_dir() {
        roots.push((home.join(".fonts"), Source::Personal));
    }
    if let Some(dir) = olo_xdg::fonts_dir() {
        roots.push((dir, Source::Bundled));
    }
    for base in olo_xdg::xdg_data_dirs().into_iter().chain(["/usr/local/share".into(), "/usr/share".into()]) {
        roots.push((base.join("fonts"), Source::System));
    }
    roots
}

pub fn scan(roots: Vec<(PathBuf, Source)>, previous: Vec<Font>, cancel: &AtomicBool, mut send: impl FnMut(Batch)) {
    // Rebuild the list from the directory entries that still exist.
    // A collection's faces can all reuse the same file identity check.
    let mut known = HashMap::<PathBuf, Vec<Font>>::new();
    for face in previous {
        known.entry(face.path.clone()).or_default().push(face);
    }
    let mut folders = HashSet::new();
    let mut entries = Vec::new();
    let mut skipped = 0;
    let mut total = 0;
    let mut last = Instant::now();
    for (root, source) in roots {
        let mut stack = vec![(root, 0)];
        while let Some((folder, depth)) = stack.pop() {
            if cancel.load(Ordering::Relaxed) {
                return;
            }
            if !folders.insert(folder.clone()) || folder.is_symlink() {
                continue;
            }
            let files = match fs::read_dir(&folder) {
                Ok(files) => files,
                Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
                Err(_) => {
                    skipped += 1;
                    continue;
                }
            };
            for item in files {
                if cancel.load(Ordering::Relaxed) {
                    return;
                }
                let Ok(item) = item else {
                    skipped += 1;
                    continue;
                };
                let Ok(kind) = item.file_type() else {
                    skipped += 1;
                    continue;
                };
                if kind.is_dir() && depth < 16 && !matches!(source, Source::Removed | Source::Managed) {
                    stack.push((item.path(), depth + 1));
                } else if kind.is_file() && accepts(&item.path()) {
                    let path = item.path();
                    let found = match known.remove(&path) {
                        Some(faces) if faces[0].source == source && item.metadata().is_ok_and(|m| m.is_file() && Stamp::from(&m) == faces[0].stamp) => Ok(faces),
                        _ => read(&path, None).and_then(|(stamp, data)| inspect(&path, stamp, &data, source)),
                    };
                    match found {
                        Ok(found) if total + found.len() <= MAX_FACES => {
                            total += found.len();
                            entries.extend(found);
                        }
                        _ => skipped += 1,
                    }
                }
                if last.elapsed() >= Duration::from_millis(120) && !entries.is_empty() {
                    send(Batch { entries: std::mem::take(&mut entries), skipped, folders: Vec::new(), complete: false });
                    last = Instant::now();
                }
            }
        }
    }
    send(Batch { entries, skipped, folders: folders.into_iter().collect(), complete: true });
}
