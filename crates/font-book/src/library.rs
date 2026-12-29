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
use serde::Serialize;
use serde_json::{Value, json};
use skrifa::MetadataProvider;
use ttf_parser::{Face, Tag, name_id};

pub const EXTENSIONS: &[&str] = &["ttf", "otf", "ttc", "otc"];
const MAX_BYTES: u64 = 64 << 20;
const MAX_FACES: usize = 16_384;
pub const ACTIVE: &str = "fonts/Font Book";
pub const REMOVED: &str = "olo/Removed Fonts";
pub const TEMPORARY: &str = "olo-active-fonts";

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Source {
    Opened,
    Session,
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
            Self::Session => "Active for this session",
            Self::Managed => "Font Book",
            Self::Personal => "User",
            Self::Bundled => "Olo",
            Self::System => "System",
            Self::Removed => "Removed",
        })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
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

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Axis {
    pub tag: String,
    pub name: String,
    pub min: f32,
    pub default: f32,
    pub max: f32,
}

#[derive(Clone, Debug)]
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
    pub symbolic: bool,
    pub sloped: bool,
    pub glyphs: u16,
    pub class: &'static str,
    pub axes: Vec<Axis>,
    pub features: Vec<String>,
    pub key: String,
    pub issues: Vec<String>,
    coverage: Vec<(u32, u32)>,
    search: String,
}

pub type Font = Arc<Entry>;

// The stamp and content ID include everything used to build a face.
// Comparing previews should never walk both Unicode coverage tables.
impl PartialEq for Entry {
    fn eq(&self, other: &Self) -> bool {
        self.stamp == other.stamp && self.source == other.source && self.key == other.key && self.path == other.path
    }
}
impl Eq for Entry {}

impl Entry {
    pub fn covers(&self, ch: char) -> bool {
        let code = ch as u32;
        self.coverage.get(self.coverage.partition_point(|&(_, end)| end < code)).is_some_and(|&(start, _)| start <= code)
    }

    pub fn samples(&self) -> String {
        for (script, sample) in [
            ("arabic", "أب"),
            ("naskh", "أب"),
            ("armenian", "Աա"),
            ("bengali", "অআ"),
            ("cherokee", "ᎠᎡ"),
            ("cjk jp", "あい"),
            ("cjk kr", "한글"),
            ("cjk", "文字"),
            ("devanagari", "अआ"),
            ("ethiopic", "ሀለ"),
            ("georgian", "აბ"),
            ("greek", "Αα"),
            ("gujarati", "અઆ"),
            ("hebrew", "אב"),
            ("kannada", "ಅಆ"),
            ("malayalam", "അആ"),
            ("tamil", "அஆ"),
            ("telugu", "అఆ"),
            ("thai", "กข"),
            ("emoji", "🙂"),
        ] {
            if self.search.contains(script) && sample.chars().all(|ch| self.covers(ch)) {
                return sample.into();
            }
        }
        if self.covers('A') && self.covers('a') {
            return "Aa".into();
        }
        let mapped = self.coverage.iter().flat_map(|&(start, end)| start..=end).filter_map(char::from_u32).filter(|c| !c.is_control() && !c.is_whitespace());
        let letters: String = mapped.clone().filter(|c| c.is_alphabetic()).take(2).collect();
        if letters.is_empty() { mapped.take(2).collect() } else { letters }
    }

    pub fn supports_weight(&self, value: u16) -> bool {
        value == self.weight || self.axes.iter().any(|a| a.tag == "wght" && (a.min..=a.max).contains(&f32::from(value)))
    }
}

// Noto Sans Mono leaves post.isFixedPitch unset. Its OS/2 PANOSE
// proportion names the fixed pitch even though some symbols span two cells.
fn fixed_pitch(face: &Face<'_>, os2: &[u8]) -> bool {
    face.is_monospaced() || (os2.get(32) == Some(&2) && os2.get(35) == Some(&9))
}

fn category(os2: &[u8], family: &str) -> &'static str {
    let family = family.to_lowercase();
    match (os2.get(32), os2.get(33), os2.get(30)) {
        (Some(3), _, _) | (_, _, Some(10)) => "Script",
        (Some(2), Some(11..=15), _) | (_, _, Some(8)) => "Sans serif",
        (Some(2), Some(2..=10), _) | (_, _, Some(1..=5 | 7)) => "Serif",
        _ if family.contains("sans") => "Sans serif",
        _ if family.contains("serif") => "Serif",
        _ if ["script", "hand", "cursive"].iter().any(|word| family.contains(word)) => "Script",
        _ => "Other",
    }
}

// A head table's checksum is calculated with checkSumAdjustment set to zero.
// Collections often share tables across faces, so check each byte range once.
fn validate(face: &Face<'_>, cache: &mut HashMap<(u32, u32, bool), u32>) -> Vec<String> {
    let raw = face.raw_face();
    let mut issues = Vec::new();
    let mut seen = HashSet::new();
    let mut budget = raw.data.len();
    for record in raw.table_records {
        if !seen.insert(record.tag) || record.length as usize > budget {
            issues.push(record.tag.to_string());
            break;
        }
        budget -= record.length as usize;
        let start = record.offset as usize;
        let Some(bytes) = raw.data.get(start..start.saturating_add(record.length as usize)) else {
            issues.push(record.tag.to_string());
            continue;
        };
        let head = record.tag == Tag::from_bytes(b"head");
        let sum = cache.entry((record.offset, record.length, head)).or_insert_with(|| {
            bytes.chunks(4).enumerate().fold(0_u32, |sum, (index, chunk)| {
                if head && index == 2 {
                    return sum;
                }
                let mut word = [0; 4];
                word[..chunk.len()].copy_from_slice(chunk);
                sum.wrapping_add(u32::from_be_bytes(word))
            })
        });
        if *sum != record.check_sum {
            issues.push(record.tag.to_string());
        }
        if issues.len() == 8 {
            break;
        }
    }
    issues
}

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
        Some(Self { path: font.path.clone(), stamp: font.stamp, index: font.index }.saved())
    }

    pub fn saved(&self) -> Value {
        let s = self.stamp;
        json!({
            "path": self.path.as_os_str().as_bytes(),
            "stamp": [s.dev, s.ino, s.change, s.modified, s.bytes],
            "index": self.index
        })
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

    /// After an explicit Open, accept a new stamp only for the original
    /// path, file contents and face index in a collection.
    pub fn reopen_same_face(&mut self, fonts: &[Font], key: &str) -> bool {
        let Some(font) = fonts.get(self.index as usize) else { return false };
        if font.source != Source::Opened || font.path != self.path || font.index != self.index || font.key != key {
            return false;
        }
        self.stamp = font.stamp;
        true
    }

    pub fn matches(&self, font: &Font) -> bool {
        font.source == Source::Opened && font.path == self.path && font.stamp == self.stamp && font.index == self.index
    }
}

pub struct Family {
    pub name: String,
    pub styles: Vec<Font>,
}

pub const FILTERS: &[&str] = &["All Fonts", "My Fonts", "Fixed Width", "Variable", "Removed", "Favorites", "Duplicates", "Needs Review", "Temporary"];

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
            8 => face.source == Source::Session,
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
                let key = |f: &Entry| (f.style != "Regular", f.sloped, f.weight.abs_diff(400), f.source);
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
    let digest = blake3::hash(bytes).to_hex();
    let mut sums = HashMap::new();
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
            let mut coverage: Vec<(u32, u32)> = Vec::new();
            for (code, glyph) in font.charmap().mappings().take(0x110000) {
                if glyph.to_u32() == 0 || glyph.to_u32() >= u32::from(face.number_of_glyphs()) || char::from_u32(code).is_none() {
                    continue;
                }
                if let Some((_, last)) = coverage.last_mut()
                    && code == *last + 1
                {
                    *last = code;
                } else {
                    coverage.push((code, code));
                }
            }
            if coverage.is_empty() {
                return Err(invalid());
            }
            let os2 = face.raw_face().table(Tag::from_bytes(b"OS/2")).unwrap_or_default();
            let class = category(os2, &family);
            let axes = face
                .variation_axes()
                .into_iter()
                .filter(|a| a.min_value < a.max_value && (a.min_value..=a.max_value).contains(&a.def_value))
                .take(32)
                .map(|a| Axis { tag: a.tag.to_string(), name: name(&face, a.name_id).unwrap_or_else(|| a.tag.to_string()), min: a.min_value, default: a.def_value, max: a.max_value })
                .collect();
            let mut features = Vec::new();
            if let Some(table) = t.gsub {
                for feature in table.features.into_iter().take(1024) {
                    let tag = feature.tag.to_string();
                    if !features.contains(&tag) && features.len() < 128 {
                        features.push(tag);
                    }
                }
                features.sort_unstable();
            }
            let issues = validate(&face, &mut sums);
            let search = format!("{family} {style} {}", path.file_name().unwrap_or_default().to_string_lossy()).to_lowercase();
            Ok(Arc::new(Entry {
                key: format!("{digest}-{index}"),
                axes,
                class,
                coverage,
                features,
                issues,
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
                mono: fixed_pitch(&face, os2),
                // OS/2 family class 12 and PANOSE family kind 5 identify symbol faces.
                symbolic: os2.get(30) == Some(&12) || os2.get(32) == Some(&5),
                sloped: face.is_italic() || face.is_oblique(),
                glyphs: face.number_of_glyphs(),
                search,
            }))
        })
        .collect()
}

pub struct Batch {
    pub entries: Vec<Font>,
    pub skipped: usize,
    pub complete: bool,
}

/// Keep one subscription across scans, including while a previous list
/// is still on screen. An absent root is watched for its creation.
pub struct Monitor {
    watch: olo_kit::watch::Watch,
    paths: HashSet<PathBuf>,
}

impl Monitor {
    pub fn new(changed: impl Fn() + Send + Sync + 'static) -> Option<Self> {
        let watch = olo_kit::watch::watch([], move |_| changed())?;
        Some(Self { watch, paths: HashSet::new() })
    }

    fn follow<'a>(&mut self, folders: impl Iterator<Item = &'a PathBuf>) {
        let mut added = Vec::new();
        for path in folders {
            if !self.paths.contains(path) {
                self.paths.insert(path.clone());
                added.push(path.clone());
            }
        }
        if !added.is_empty() {
            self.watch.add(added);
        }
    }

    fn finish(&mut self, visited: &HashSet<PathBuf>) {
        if self.paths.len() != visited.len() {
            self.watch.remove(self.paths.difference(visited).cloned());
            self.paths.retain(|p| visited.contains(p));
        }
    }
}

pub fn session_root() -> Option<PathBuf> {
    let runtime = olo_xdg::runtime_dir();
    let meta = runtime.symlink_metadata().ok()?;
    (meta.is_dir() && meta.uid() == rustix::process::geteuid().as_raw() && meta.mode() & 0o077 == 0).then_some(runtime)
}

pub fn roots() -> Vec<(PathBuf, Source)> {
    let mut roots = Vec::new();
    if let Some(runtime) = session_root() {
        roots.push((runtime.join(TEMPORARY), Source::Session));
    }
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

pub fn scan(roots: Vec<(PathBuf, Source)>, previous: Vec<Font>, cancel: &AtomicBool, mut monitor: Option<&mut Monitor>, mut send: impl FnMut(Batch)) {
    // Subscribe before reading. Another window can activate a font
    // while the rest of the installed faces are still being inspected.
    if let Some(monitor) = monitor.as_deref_mut() {
        monitor.follow(roots.iter().map(|(p, _)| p));
    }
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
            let first_child = stack.len();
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
                if kind.is_dir() && depth < 16 && !matches!(source, Source::Removed | Source::Managed | Source::Session) {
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
                    send(Batch { entries: std::mem::take(&mut entries), skipped, complete: false });
                    last = Instant::now();
                }
            }
            if let Some(monitor) = monitor.as_deref_mut() {
                monitor.follow(stack[first_child..].iter().map(|(p, _)| p));
            }
        }
    }
    if let Some(monitor) = monitor {
        monitor.finish(&folders);
    }
    send(Batch { entries, skipped, complete: true });
}
