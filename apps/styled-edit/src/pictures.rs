//! Pictures in documents (`doc::Picture`, a style of their character):
//! each file decoded on a worker (`olo_images`: what the image crate
//! reads, and JPEG XL, AVIF and HEIC), made no bigger than 2048 pixels a
//! side and kept as a `RenderImage`; one still loading shows as a frame. The
//! bytes a picture goes into other formats as (its file's own when PNG or
//! JPEG, else made a PNG); its natural size; and where pictures with no
//! file of their own (pasted, or from an imported document) are kept
//! until their document is saved, then beside it. A picture on the web
//! (a Markdown document's `![](https://…)`) is fetched once, on the
//! worker that decodes it, into the cache (`web`), and read from there.

use std::{
    collections::HashMap,
    io::{BufRead, BufReader, Read, Seek},
    path::{Path, PathBuf},
    sync::{Arc, Mutex, OnceLock},
};

use olo_kit::RenderImage;
use olo_xdg::file;

/// Natural dimensions in points, before fitting to a page.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ImageSize(f32, f32);

impl ImageSize {
    fn new(pixels: (u32, u32), per_metre: Option<(u32, u32)>) -> Self {
        let dpi = |ppm: u32| {
            // PNG rounds to a whole pixel per metre. Recover whole DPI when
            // the rounding error could otherwise change a half-point tie.
            let n = ppm as f64 * 0.0254;
            if (n - n.round()).abs() <= 0.0254 / 2.0 { n.round() as f32 } else { n as f32 }
        };
        let (x, y) = per_metre.map_or((96.0, 96.0), |(x, y)| (dpi(x), dpi(y)));
        Self(pixels.0.max(1) as f32 * 72.0 / x, pixels.1.max(1) as f32 * 72.0 / y)
    }
}

impl From<(u32, u32)> for ImageSize {
    fn from(pixels: (u32, u32)) -> Self {
        Self::new(pixels, None)
    }
}

#[cfg(test)]
#[path = "../../../tools/dev/test_invocation.rs"]
mod test_invocation;

/// A picture decoded on a worker (sent to the app).
pub struct Loaded(pub PathBuf, pub Result<(Arc<RenderImage>, ImageSize), String>);

enum Slot {
    Loading,
    Ready(Arc<RenderImage>, ImageSize),
    Failed,
}

/// The pictures, by file.
#[derive(Default)]
pub struct Pictures {
    slots: HashMap<PathBuf, Slot>,
    /// Where decoded pictures are sent (the document's window).
    send: Option<Arc<dyn Fn(Loaded) + Send + Sync>>,
    /// Pictures on the web: the file each is kept in, and its address.
    web: HashMap<PathBuf, String>,
    /// Pictures pasted, decoded once (`Pictures::pasted`).
    pasted: Pasted,
}

/// A decoded picture and its natural size on paper.
pub type Decoded = Option<(Arc<RenderImage>, ImageSize)>;

/// The pictures pasted in a window, each decoded once, on the worker of
/// the paste that first asks for it. A paste of the same picture while it
/// decodes waits for that decode; one after it is given it. A held
/// picture's name is its bytes' hash, so a path is one picture. Only a
/// picture that decoded and could be stored stays in this window's cache.
#[derive(Clone, Default)]
pub struct Pasted(Arc<Mutex<HashMap<PathBuf, Arc<OnceLock<Decoded>>>>>);

impl Pasted {
    /// Decode the offered bytes on the paste worker before writing them.
    /// A second paste can reuse the pixels but still has to check the file.
    pub fn hold(&self, data: &[u8]) -> std::io::Result<(PathBuf, Decoded)> {
        let path = held_path(data);
        let once = self.0.lock().unwrap_or_else(|e| e.into_inner()).entry(path.clone()).or_default().clone();
        let decoded = once
            .get_or_init(|| {
                let (img, format) = olo_images::open_bytes(data, &path).ok()?;
                let header = if format == "PNG" { olo_xdg::png_size(std::io::Cursor::new(data)) } else { None };
                Some(render_picture(img, header))
            })
            .clone();
        let stored = if decoded.is_some() { write_held(&path, data) } else { Ok(()) };
        if decoded.is_none() || stored.is_err() {
            // (Its decode, and no later one: a paste that waited on it
            // takes out only what it waited on.)
            let mut pasted = self.0.lock().unwrap_or_else(|e| e.into_inner());
            if pasted.get(&path).is_some_and(|now| Arc::ptr_eq(now, &once)) {
                pasted.remove(&path);
            }
        }
        stored.map(|_| (path, decoded))
    }
}

/// The largest picture fetched from the web.
const MOST_FETCHED: u64 = 40 << 20;
/// The largest local picture read into memory for dimensions or export.
const MOST_LOCAL_BYTES: u64 = 128 << 20;
/// Pictures fetched are kept this long after they were last fetched.
const KEEP_FETCHED: std::time::Duration = std::time::Duration::from_secs(30 * 24 * 3600);

/// The extensions used for web cache files, including an empty extension
/// when the URL ends in a dot.
fn web_extension(ext: &str) -> bool {
    ext.len() <= 5 && ext.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
}

/// Web cache files are named by their URL's SHA-256, with an optional extension.
fn web_cache_name(path: &Path) -> bool {
    let stem = path.file_stem().and_then(|s| s.to_str());
    let url_hash = stem.is_some_and(|s| s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase()));
    url_hash && path.extension().is_none_or(|ext| ext.to_str().is_some_and(web_extension))
}

/// The longest side a picture's texture has.
const MOST: u32 = 2048;

impl Pictures {
    /// Where decoded pictures are sent (`Loaded`, to the document's
    /// window).
    pub fn set_sender(&mut self, send: impl Fn(Loaded) + Send + Sync + 'static) {
        self.send = Some(Arc::new(send));
    }

    /// The file a picture at `url` (http or https) is kept in once
    /// fetched: asked for as any other ([`Pictures::image`]), it's
    /// fetched first.
    pub fn web(&mut self, url: &str) -> PathBuf {
        let name = sha256_hex(url.as_bytes());
        // (Its kind as its address says it, for the decoder.)
        let file = url.split(['?', '#']).next().and_then(|p| p.rsplit('/').next());
        let ext = file.and_then(|f| f.rsplit_once('.')).map(|(_, e)| e.to_ascii_lowercase()).filter(|e| web_extension(e));
        let path = holding().join(match ext {
            Some(e) => format!("{name}.{e}"),
            None => name,
        });
        self.web.insert(path.clone(), url.to_owned());
        path
    }

    /// `path`'s picture once it's loaded (its loading started the first
    /// time it's asked for; one on the web fetched first).
    pub fn image(&mut self, path: &Path) -> Option<Arc<RenderImage>> {
        self.image_sized(path).map(|(image, _)| image)
    }

    /// Layout uses the original dimensions even when the drawing is a thumbnail.
    pub fn image_sized(&mut self, path: &Path) -> Decoded {
        match self.slots.get(path) {
            Some(Slot::Ready(t, size)) => Some((t.clone(), *size)),
            Some(_) => None,
            None => {
                self.slots.insert(path.to_owned(), Slot::Loading);
                if let Some(send) = self.send.clone() {
                    let path = path.to_owned();
                    let url = self.web.get(&path).cloned();
                    std::thread::spawn(move || {
                        let r = match url {
                            Some(url) if !path.exists() => fetch(&url, &path).and_then(|_| decode_sized(&path)),
                            _ => decode_sized(&path),
                        };
                        send(Loaded(path, r));
                    });
                }
                None
            }
        }
    }

    /// The pictures pasted in this window, for a paste's worker to decode
    /// each once.
    pub fn pasted(&self) -> Pasted {
        self.pasted.clone()
    }

    /// A worker's picture, kept.
    pub fn loaded(&mut self, l: Loaded) {
        let slot = match l.1 {
            Ok((image, size)) => Slot::Ready(image, size),
            Err(_) => Slot::Failed,
        };
        self.slots.insert(l.0, slot);
    }
}

/// The picture at `url` into `to` (through a sibling, renamed into
/// place), at most `MOST_FETCHED`; pictures fetched long ago go.
fn fetch(url: &str, to: &Path) -> Result<(), String> {
    use std::io::Read as _;
    olo_pqc::tls::install_default();
    let tls = ureq::tls::TlsConfig::builder().root_certs(ureq::tls::RootCerts::PlatformVerifier).build();
    let agent: ureq::Agent = ureq::Agent::config_builder()
        .tls_config(tls)
        .max_redirects(10)
        .user_agent("Olo")
        .timeout_connect(Some(std::time::Duration::from_secs(20)))
        .timeout_per_read(Some(std::time::Duration::from_secs(30)))
        .build()
        .into();
    // (Across a network change, on where it broke off: `olo_net`.)
    // This background fetch runs only once for each picture.
    if !olo_net::http::is_loopback(url) {
        olo_net::http::wait_for_network();
    }
    let body = olo_net::http::Download::start(&agent, url, Some("image/*"), None).map_err(|e| format!("{url}: {e}"))?;
    let mut bytes = Vec::new();
    body.take(MOST_FETCHED + 1).read_to_end(&mut bytes).map_err(|e| format!("{url}: {e}"))?;
    if bytes.len() as u64 > MOST_FETCHED {
        return Err(olo_kit::tr!("{} is too big a picture", url));
    }
    let dir = to.parent().ok_or("no folder")?;
    olo_xdg::replace_file(to, &bytes).map_err(|e| e.to_string())?;
    // The directory also holds pictures that open documents need to save.
    for e in std::fs::read_dir(dir).into_iter().flatten().flatten() {
        let path = e.path();
        if web_cache_name(&path)
            && let Ok(metadata) = std::fs::symlink_metadata(&path)
            && metadata.is_file()
            && metadata.modified().is_ok_and(|t| t.elapsed().is_ok_and(|age| age > KEEP_FETCHED))
        {
            let _ = std::fs::remove_file(path);
        }
    }
    Ok(())
}

/// Decode the picture and read its density from the same file on a worker.
pub fn decode_sized(path: &Path) -> Result<(Arc<RenderImage>, ImageSize), String> {
    let mut file = olo_images::open_regular(path).map_err(|e| e.to_string())?;
    let (img, format) = olo_images::open_file(&file, path)?;
    let header = if format == "PNG" && file.rewind().is_ok() { olo_xdg::png_size(BufReader::new(file.take(MOST_LOCAL_BYTES))) } else { None };
    Ok(render_picture(img, header))
}

fn render_picture(img: image::DynamicImage, header: Option<olo_xdg::PngSize>) -> (Arc<RenderImage>, ImageSize) {
    #[cfg(test)]
    tests::DECODED.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let pixels = (img.width(), img.height());
    let mut size = ImageSize::from(pixels);
    if let Some(header) = header {
        // The decoder may have turned the picture to match its orientation.
        size = ImageSize::new(pixels, header.per_metre.map(|(x, y)| if header.pixels == pixels { (x, y) } else { (y, x) }));
    }
    let img = if img.width().max(img.height()) > MOST { img.thumbnail(MOST, MOST) } else { img };
    // (The kit's pictures are BGRA, alpha straight.)
    let mut bgra = img.to_rgba8();
    for p in bgra.pixels_mut() {
        p.0.swap(0, 2);
    }
    (Arc::new(RenderImage::new([image::Frame::new(bgra)])), size)
}

/// Fit the picture's size on paper into the available points. Use 96
/// pixels per inch for pictures that give no physical dimensions.
pub fn fit(size: ImageSize, room: f32, tall: f32) -> (f32, f32) {
    let ImageSize(w, h) = size;
    let k = (room / w).min(tall / h).min(1.0);
    ((w * k).round().max(1.0), (h * k).round().max(1.0))
}

/// A picture file's size in points (from its header when the image crate
/// knows the format, else decoded), when it is a plain file: opened
/// without waiting, so a pipe or a device put there in a picture's place
/// holds up no worker (the Save panel's note, a save's, a read's). On a
/// worker.
pub fn natural_size(path: &Path) -> Option<ImageSize> {
    let mut file = file::open_regular(path).ok()?;
    let len = file.metadata().ok()?.len().min(MOST_LOCAL_BYTES);
    let header = header_size(BufReader::new((&mut file).take(len)));
    #[cfg(test)]
    tests::after_dimension_probe(path);
    header.or_else(|| {
        let data = file::read_bounded(file, MOST_LOCAL_BYTES).ok()?;
        olo_images::open_bytes(&data, path).ok().map(|(i, _)| (i.width(), i.height()).into())
    })
}

/// The bytes of a picture a Markdown save can put in its folder: a plain
/// file, whole (a held one still holds the bytes its name says), of a
/// kind StyledEdit knows by its first bytes. The Save panel's note and
/// the save itself ask the same. None: it can't be read. On a worker.
pub fn readable(path: &Path) -> Option<Vec<u8>> {
    plain_bytes(path).filter(|data| held_whole(path, data) && kind(data).is_some())
}

/// A picture a Markdown save can put in its folder, with its size in
/// points: its bytes as `readable` gives them, of a size StyledEdit can
/// read. The Save panel's note and the save ask this one question of
/// each picture, in the folder or not. On a worker.
pub fn usable(path: &Path) -> Option<(Vec<u8>, ImageSize)> {
    let data = readable(path)?;
    let size = size_of(&data, path)?;
    Some((data, size))
}

/// The size in points of the picture `data`, read from `path`: from its
/// header when the image crate knows the format, else decoded.
pub fn size_of(data: &[u8], path: &Path) -> Option<ImageSize> {
    header_size(std::io::Cursor::new(data)).or_else(|| olo_images::open_bytes(data, path).ok().map(|(i, _)| (i.width(), i.height()).into()))
}

fn header_size(input: impl BufRead + Seek) -> Option<ImageSize> {
    let reader = image::ImageReader::new(input).with_guessed_format().ok()?;
    match reader.format() {
        Some(image::ImageFormat::Png) => olo_xdg::png_size(reader.into_inner()).map(|size| ImageSize::new(size.pixels, size.per_metre)),
        _ => reader.into_dimensions().ok().map(Into::into),
    }
}

/// The bytes `path` goes into a Word, OpenDocument or RTF file or a web
/// page as: its own if it's a PNG or JPEG (or, `any`, a GIF or WebP too),
/// else made a PNG from the bytes read (`plain_bytes`). None when it isn't
/// a picture in a plain file. On a worker.
pub fn export_bytes(path: &Path, any: bool) -> Option<Vec<u8>> {
    let data = plain_bytes(path)?;
    if !held_whole(path, &data) {
        return None;
    }
    match olo_richtext::kind_of_image(&data) {
        Some(("png" | "jpeg", _)) => return Some(data),
        Some(("gif" | "webp", _)) if any => return Some(data),
        _ => {}
    }
    let (img, _) = olo_images::open_bytes(&data, path).ok()?;
    let mut out = std::io::Cursor::new(Vec::new());
    img.write_to(&mut out, image::ImageFormat::Png).ok()?;
    Some(out.into_inner())
}

/// The bytes of the file at `path`, when it is a plain file: read through
/// the one handle, opened without waiting, so a pipe or a device put
/// there in a picture's place holds up no worker (a save's, which Close
/// and Quit wait for). On a worker.
fn plain_bytes(path: &Path) -> Option<Vec<u8>> {
    file::read_bounded(file::open_regular(path).ok()?, MOST_LOCAL_BYTES).ok()
}

/// `bytes`' SHA-256, in hex.
fn sha256_hex(bytes: &[u8]) -> String {
    use sha2::Digest as _;
    sha2::Sha256::digest(bytes).iter().map(|b| format!("{b:02x}")).collect()
}

/// A held picture's name before its extension: `held-` and its bytes'
/// SHA-256. (A picture fetched from the web, in the same folder, is
/// named by its address's.)
const HELD: &str = "held-";

/// Whether `data`, read from `path`, is the picture held there, when
/// `path` is a held picture's (`hold`): its name is its bytes' SHA-256,
/// so one another program changed since is no longer the document's.
/// Any other file, and one an older build held (16 hex digits, by a
/// hash that may differ from one build to the next), is taken as it is.
fn held_whole(path: &Path, data: &[u8]) -> bool {
    let named = path.file_stem().and_then(|s| s.to_str()).and_then(|s| s.strip_prefix(HELD));
    match named {
        Some(sum) if path.parent().is_some_and(is_holding_dir) => sum == sha256_hex(data),
        _ => true,
    }
}

/// Whether the file at `path` is a plain file holding exactly `data`:
/// its length first, then read a piece at a time and never past
/// `data`'s length, so a file swapped for a large one (or a sparse one)
/// is never read whole to say it isn't. On a worker.
fn holds(path: &Path, data: &[u8]) -> bool {
    use std::io::Read as _;
    use std::os::unix::fs::OpenOptionsExt as _;
    let Ok(mut file) = std::fs::File::options().read(true).custom_flags(libc::O_NONBLOCK).open(path) else {
        return false;
    };
    if !file.metadata().is_ok_and(|m| m.is_file() && m.len() == data.len() as u64) {
        return false;
    }
    let mut piece = vec![0u8; (64 << 10).min(data.len()).max(1)];
    let mut at = 0;
    loop {
        // (One byte more at the end: there must be none.)
        let want = piece.len().min(data.len() - at).max(1);
        match file.read(&mut piece[..want]) {
            Ok(0) => return at == data.len(),
            Ok(n) if at + n <= data.len() && piece[..n] == data[at..at + n] => at += n,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
            _ => return false,
        }
    }
}

/// Whether `data` (a PNG or JPEG, from `export_bytes`) is a whole
/// picture: its chunks or segments run to their end (PNG's IEND,
/// JPEG's end of image) and it decodes. A file cut short can still
/// decode, its last rows missing, so both are checked. On a worker.
pub fn whole(data: &[u8]) -> bool {
    let ends = match olo_richtext::kind_of_image(data) {
        Some(("png", _)) => png_ends(data),
        Some(("jpeg", _)) => jpeg_ends(data),
        _ => true,
    };
    ends && image::load_from_memory(data).is_ok()
}

/// Whether a PNG's chunks, each its length, type, data and check, run
/// whole to its IEND.
fn png_ends(data: &[u8]) -> bool {
    let mut at = 8;
    while let Some(head) = data.get(at..at + 8) {
        let len = u32::from_be_bytes([head[0], head[1], head[2], head[3]]) as usize;
        let Some(next) = at.checked_add(12).and_then(|n| n.checked_add(len)).filter(|&n| n <= data.len()) else { return false };
        if &head[4..8] == b"IEND" {
            return true;
        }
        at = next;
    }
    false
}

/// Whether a JPEG's segments run whole to its end of image: each marker
/// with a length is passed over by it (a thumbnail inside one too), and
/// a scan's data, where a 0xFF byte is followed by 0 or a restart
/// marker, runs to the next marker.
fn jpeg_ends(data: &[u8]) -> bool {
    let mut at = 2;
    loop {
        // (Fill bytes before a marker.)
        while data.get(at) == Some(&0xFF) && data.get(at + 1) == Some(&0xFF) {
            at += 1;
        }
        let (Some(0xFF), Some(&marker)) = (data.get(at), data.get(at + 1)) else { return false };
        at += 2;
        match marker {
            0xD9 => return true,
            0x01 | 0xD0..=0xD7 => continue,
            _ => {}
        }
        let Some(len) = data.get(at..at + 2).map(|l| u16::from_be_bytes([l[0], l[1]]) as usize) else { return false };
        if len < 2 || at + len > data.len() {
            return false;
        }
        at += len;
        if marker == 0xDA {
            // The scan's data, to the next marker.
            loop {
                let Some(ff) = data[at..].iter().position(|&b| b == 0xFF) else { return false };
                at += ff;
                match data.get(at + 1) {
                    Some(0x00 | 0xD0..=0xD7) => at += 2,
                    Some(_) => break,
                    None => return false,
                }
            }
        }
    }
}

const CACHE_PICTURES: &str = "styled-edit/pictures";

/// Olo's picture cache. Pictures with no file of their own wait here
/// for their document to be saved.
pub fn holding() -> PathBuf {
    if let Some(cache) = olo_xdg::user_cache_home() {
        return cache.join("olo").join(CACHE_PICTURES);
    }
    // A document resolves relative picture paths from its own folder.
    let temp = std::path::absolute(std::env::temp_dir()).unwrap_or_else(|_| PathBuf::from("/tmp"));
    temp.join("olo").join(CACHE_PICTURES)
}

fn is_holding_dir(dir: &Path) -> bool {
    dir == holding() || dir == legacy_holding()
}

/// Where older builds held pictures that a restored document can still reference.
fn legacy_holding() -> PathBuf {
    std::env::var_os("XDG_CACHE_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".cache")))
        .unwrap_or_else(std::env::temp_dir)
        .join("olo")
        .join(CACHE_PICTURES)
}

/// The kind of picture `data` is, as a file's extension, when it's one
/// StyledEdit reads, by its first bytes. None for anything else: nothing,
/// a drawing in SVG, text.
pub fn kind(data: &[u8]) -> Option<&'static str> {
    if let Some((ext, _)) = olo_richtext::kind_of_image(data) {
        return Some(ext);
    }
    if data.starts_with(b"II*\0") || data.starts_with(b"MM\0*") {
        return Some("tiff");
    }
    if olo_images::is_jxl(data) {
        return Some("jxl");
    }
    olo_images::heif_brand(data).map(|brand| match brand {
        olo_images::Heif::Avif => "avif",
        olo_images::Heif::Hevc => "heic",
    })
}

/// Keep picture bytes `data` as a file (in `holding`), named by their
/// SHA-256: its path. Each writer writes a file of its own and renames it
/// into place, so the same picture held twice at once is whole for both.
/// One there already is kept only when it holds these bytes (`holds`):
/// another program may have changed it or cut it short since, and the
/// document would show and save that.
pub fn hold(data: &[u8]) -> std::io::Result<PathBuf> {
    let path = held_path(data);
    write_held(&path, data)?;
    Ok(path)
}

fn held_path(data: &[u8]) -> PathBuf {
    let ext = kind(data).unwrap_or("png");
    holding().join(format!("{HELD}{}.{ext}", sha256_hex(data)))
}

fn write_held(path: &Path, data: &[u8]) -> std::io::Result<()> {
    if holds(path, data) {
        return Ok(());
    }
    olo_xdg::replace_file(path, data).inspect_err(|e| tracing::warn!("holding a picture: {e}"))
}

/// A document read in whose pictures couldn't be kept in `holding`
/// (a full disk, a folder that can't be written): it isn't opened,
/// since a save would leave them out with nothing said.
#[derive(Debug)]
pub struct NotStored(pub std::io::Error);

impl std::fmt::Display for NotStored {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "its pictures couldn't be stored: {}", self.0)
    }
}

impl std::error::Error for NotStored {}

/// A picture of a document read in, kept in `holding`, or the error
/// that it couldn't be (`NotStored`; of no kind of its own, so a read
/// never takes it for a file that isn't there).
pub fn hold_read(data: &[u8]) -> std::io::Result<PathBuf> {
    hold(data).map_err(|e| std::io::Error::other(NotStored(e)))
}

/// Keep the file stem byte for byte. A translation must still produce
/// one name in the document's folder.
fn picture_name(template: &str, value: &std::ffi::OsStr, fallback: (&str, &str)) -> std::ffi::OsString {
    let (before, after) =
        template.split_once("{}").filter(|(_, after)| template != "{}" && !template.contains('/') && !template.contains(char::is_control) && !after.contains("{}")).unwrap_or(fallback);
    let mut name = std::ffi::OsString::from(before);
    name.push(value);
    name.push(after);
    name
}

fn folder_for(doc: &Path, template: &str) -> PathBuf {
    let stem = doc.file_stem().unwrap_or_else(|| std::ffi::OsStr::new(olo_kit::words::tr("Document")));
    doc.with_file_name(picture_name(template, stem, ("", " pictures")))
}

/// Whether a picture's file is one StyledEdit holds for a document,
/// with no file of its own: in `holding`, or named as a held picture is
/// (`held-` and 64 hex digits, or 16 hex digits as older builds named
/// them, which a picture folder of theirs may hold).
pub fn held(path: &Path) -> bool {
    let hex = |s: &str, n: usize| s.len() == n && s.bytes().all(|b| b.is_ascii_hexdigit());
    let stem = path.file_stem().and_then(|s| s.to_str()).unwrap_or_default();
    path.starts_with(holding()) || stem.strip_prefix(HELD).is_some_and(|sum| hex(sum, 64)) || hex(stem, 16)
}

/// The pictures of `runs` whose characters are in `text`.
fn in_text<'a>(text: &'a str, runs: &'a [crate::doc::Run]) -> impl Iterator<Item = &'a crate::doc::Picture> {
    let mut at = 0;
    runs.iter().filter_map(move |r| {
        let part = text.get(at..(at + r.len).min(text.len())).unwrap_or_default();
        at += r.len;
        r.style.picture.as_ref().filter(|_| part.contains(olo_kit::editor::PICTURE))
    })
}

/// A Markdown file's pictures, put in the folder beside it (“NAME
/// pictures”) as files a person can see: each picture's link,
/// by its path in the document, relative to the document's folder, or
/// None for one whose file can't be read (lost, as the Save panel's note
/// said). In the order they are in `runs`, the top of the document down:
///
/// - One whose file is in the folder already is linked where it is.
/// - Else the name it wants is its file's, or for one with no file of
///   its own (`held`) “Picture 1” with its kind's extension. The names
///   are tried in turn (“beach.jpg”, “beach 2.jpg” and on): the first
///   that holds these bytes is used, the first that is free is taken.
/// - A file is only ever added there, by a move that refuses a taken
///   name: none is removed, renamed or written over, and one added stays
///   if the save goes no further.
///
/// The folder is made when a picture needs it; one that is a link is
/// followed. On a worker.
///
/// Only the pictures whose characters are in `text` go there: a run an
/// older build left with a picture's style and text alone holds none.
pub fn into_folder(doc: &Path, text: &str, runs: &[crate::doc::Run]) -> std::io::Result<HashMap<PathBuf, Option<PathBuf>>> {
    let (_, [folder_name, numbered]) = olo_kit::words::tr_together(["{} pictures", "Picture {}"]);
    let folder = &folder_for(doc, folder_name);
    let mut links = HashMap::new();
    let real = std::fs::canonicalize(folder).ok();
    let shown = Path::new(folder.file_name().unwrap_or_default());
    for pic in in_text(text, runs) {
        if links.contains_key(&pic.path) {
            continue;
        }
        let path = &pic.path;
        // Keep the existing copy rule for a link whose target has a
        // different, non-UTF-8 name. A direct name can use %XX in Markdown.
        if let (Some(real), Ok(there)) = (&real, std::fs::canonicalize(path))
            && there.parent() == Some(real.as_path())
            && let Some(name) = there.file_name()
            && (name.to_str().is_some() || path.file_name() == Some(name))
        {
            // (The bytes read by its own name: a held picture's are those
            // its name holds the hash of, not another picture's a link
            // there leads to.)
            let link = usable(path).map(|_| shown.join(name));
            links.insert(pic.path.clone(), link);
            continue;
        }
        let Some((data, _)) = usable(path) else {
            links.insert(pic.path.clone(), None);
            continue;
        };
        let stem = path.file_stem().filter(|_| !held(path));
        let ext = match stem {
            Some(_) => path.extension(),
            None => Some(std::ffi::OsStr::new(kind(&data).map_or("png", |k| if k == "jpeg" { "jpg" } else { k }))),
        };
        let name = |n: u32| {
            let mut name = match stem {
                Some(stem) => {
                    let mut name = stem.to_owned();
                    if n != 1 {
                        name.push(format!(" {n}"));
                    }
                    name
                }
                None => picture_name(numbered, std::ffi::OsStr::new(&n.to_string()), ("Picture ", "")),
            };
            if let Some(ext) = ext {
                name.push(".");
                name.push(ext);
            }
            name
        };
        std::fs::create_dir_all(folder)?;
        let mut put = None;
        for n in 1..10_000 {
            let candidate = folder.join(name(n));
            // (Another save may add the same bytes there at the same time:
            // a name taken meanwhile is looked at again.)
            if holds(&candidate, &data) || add(&candidate, &data)? || holds(&candidate, &data) {
                put = Some(name(n));
                break;
            }
        }
        let Some(put) = put else { return Err(std::io::ErrorKind::AlreadyExists.into()) };
        links.insert(pic.path.clone(), Some(shown.join(put)));
    }
    Ok(links)
}

/// `data` added as a new file at `path`, by a move that never replaces:
/// whether it was (not: the name is taken).
fn add(path: &Path, data: &[u8]) -> std::io::Result<bool> {
    let Some(entry) = crate::entry::Entry::open(path)? else { return Ok(false) };
    if entry.look()? != crate::entry::Held::Nothing {
        return Ok(false);
    }
    let mut draft = entry.draft(0o666)?;
    draft.write(data)?;
    draft.seal(None)?;
    match entry.put_new(draft, &crate::entry::System) {
        Ok(_) => Ok(true),
        Err(crate::entry::Refused::Taken) => Ok(false),
        Err(e) => Err(crate::doc::refused(e)),
    }
}

/// `runs` as older builds saved them with the document at `doc`, in its
/// attributes: each picture's path from the document's folder when it's
/// in it (absolute, else); one with no file of its own (`holding`) copied
/// into the folder beside it (`folder_for`) first. For the tests, which
/// make the files older builds left.
#[cfg(test)]
pub fn settle(runs: &[crate::doc::Run], doc: &Path) -> Vec<crate::doc::Run> {
    let dir = doc.parent();
    let held = holding();
    let mut runs = runs.to_vec();
    for r in &mut runs {
        let Some(pic) = &mut r.style.picture else { continue };
        let mut abs = pic.path.clone();
        if abs.starts_with(&held)
            && let Some(name) = abs.file_name()
        {
            let folder = folder_for(doc, "{} pictures");
            let to = folder.join(name);
            if to.exists() || std::fs::create_dir_all(folder).and_then(|_| std::fs::copy(&abs, &to)).is_ok() {
                abs = to;
            }
        }
        pic.path = dir.and_then(|d| abs.strip_prefix(d).ok()).map(Path::to_path_buf).unwrap_or(abs);
    }
    runs
}

/// `runs` as read from the document at `doc`: each picture's path made
/// absolute.
pub fn absolute(runs: &mut [crate::doc::Run], doc: &Path) {
    for r in runs {
        if let Some(pic) = &mut r.style.picture {
            pic.path = pic.resolve(doc.parent());
        }
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    thread_local! {
        static DIMENSION_SWAP: std::cell::RefCell<Option<PathBuf>> = const { std::cell::RefCell::new(None) };
    }

    pub(super) fn after_dimension_probe(path: &Path) {
        if let Some(replacement) = DIMENSION_SWAP.take() {
            std::fs::rename(replacement, path).unwrap();
        }
    }

    #[test]
    fn fallback_dimensions_are_from_the_picture_already_opened() {
        let dir = crate::test_dir::new("se-picture-dimensions-");
        let original = dir.path().join("original.tgs");
        let alias = dir.path().join("picture.tgs");
        let replacement = dir.path().join("replacement.tgs");
        let drawing = olo_images::lottie::HEART;
        std::fs::write(&original, drawing).unwrap();
        std::os::unix::fs::symlink(&original, &alias).unwrap();
        std::fs::write(&replacement, drawing.replace("\"w\":512,\"h\":512", "\"w\":128,\"h\":96")).unwrap();
        DIMENSION_SWAP.replace(Some(replacement));
        assert_eq!(natural_size(&alias), Some((512, 512).into()));
        assert_eq!(natural_size(&alias), Some((128, 96).into()));
    }

    #[test]
    fn exporting_an_oversized_local_picture_refuses_it() {
        let dir = crate::test_dir::new("se-picture-limit-");
        let path = dir.path().join("large.png");
        let mut file = std::fs::File::create(&path).unwrap();
        std::io::Write::write_all(&mut file, include_bytes!("../../../crates/richtext/testdata/printer.png")).unwrap();
        drop(file);
        assert!(export_bytes(&path, false).is_some());
        std::fs::File::options().write(true).open(&path).unwrap().set_len((128 << 20) + 1).unwrap();
        assert!(export_bytes(&path, false).is_none());
    }

    #[test]
    fn fitting() {
        // 96 to the inch, and kept within the room, its shape kept.
        assert_eq!(fit((96, 48).into(), 468.0, 600.0), (72.0, 36.0));
        assert_eq!(fit((1248, 624).into(), 468.0, 600.0), (468.0, 234.0));
        assert_eq!(fit((100, 2000).into(), 468.0, 600.0), (30.0, 600.0));
    }

    /// `hold` keeps pictures in `holding()`, which is the account's cache unless
    /// XDG_CACHE_HOME names another folder, and a running test must not change the
    /// environment of the tests beside it. So this runs test `test` (its name in this
    /// program) again in a child process whose cache, home and TMPDIR are a private test
    /// folder. In that child it returns None, and the test goes on. In the parent it
    /// returns the folder once the child has passed, with what the child held still in it.
    /// The folder is removed when it is dropped.
    pub(crate) fn own_cache(test: &str) -> Option<tempfile::TempDir> {
        own_cache_with(test, |_, _| {})
    }

    pub(crate) fn own_cache_with(test: &str, configure: impl FnOnce(&mut std::process::Command, &Path)) -> Option<tempfile::TempDir> {
        let invocation = test_invocation::Invocation { marker: "OLO_TEST_OWN_CACHE", test, args: &["--exact", test, "--test-threads=1"] };
        if invocation.is_child() {
            return None;
        }
        let dir = crate::test_dir::new("se-cache-");
        let mut command = std::process::Command::new(std::env::current_exe().unwrap());
        command.env_clear().env("PATH", "/usr/bin:/bin").env("HOME", dir.path()).env("XDG_CACHE_HOME", dir.path().join("cache")).env("TMPDIR", dir.path());
        command.env("XDG_RUNTIME_DIR", dir.path()).env("OLO_DATA", concat!(env!("CARGO_MANIFEST_DIR"), "/../../data"));
        if let Some(language) = std::env::var_os("OLO_LANGUAGE") {
            command.env("OLO_LANGUAGE", language);
        }
        configure(&mut command, dir.path());
        invocation.prepare(&mut command);
        let (ran, log, errors) = finish_child(command, test);
        assert!(ran.success() && log.contains("1 passed"), "{test} in its own cache: {log}\n{errors}");
        Some(dir)
    }

    /// Runs `command`, this program running test `test` again, to its
    /// end: how it ended, and its output and errors. Its output, read to
    /// the end on threads of their own, and then its exit are waited for
    /// within the one hang guard; past it, the child is ended and reaped
    /// by its own handle, and the test fails. (Its exit is waited for
    /// without reaping it, `WNOWAIT`, so its PID stays its own until
    /// `child.wait()`.)
    pub(crate) fn finish_child(mut command: std::process::Command, test: &str) -> (std::process::ExitStatus, String, String) {
        use std::io::Read as _;
        const CHILD_HANG_GUARD: std::time::Duration = std::time::Duration::from_secs(75);
        let mut child = command.stdout(std::process::Stdio::piped()).stderr(std::process::Stdio::piped()).spawn().unwrap();
        let (mut out, mut err) = (child.stdout.take().unwrap(), child.stderr.take().unwrap());
        let pid = child.id();
        let (done, ended) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let errors = std::thread::spawn(move || {
                let mut said = String::new();
                let _ = err.read_to_string(&mut said);
                said
            });
            let mut said = String::new();
            let _ = out.read_to_string(&mut said);
            let errors = errors.join().unwrap_or_default();
            // SAFETY: siginfo_t is plain data, all zeros a valid value.
            let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
            let exited = loop {
                // SAFETY: the child's PID, not reaped yet, and a valid siginfo_t.
                if unsafe { libc::waitid(libc::P_PID, pid as libc::id_t, &mut info, libc::WEXITED | libc::WNOWAIT) } == 0 {
                    break Ok(());
                }
                let e = std::io::Error::last_os_error();
                if e.kind() != std::io::ErrorKind::Interrupted {
                    break Err(e);
                }
            };
            let _ = done.send((said, errors, exited));
        });
        let ended = ended.recv_timeout(CHILD_HANG_GUARD);
        if !matches!(ended, Ok((_, _, Ok(())))) {
            let _ = child.kill();
        }
        let ran = child.wait().unwrap();
        match ended {
            Ok((out, err, Ok(()))) => (ran, out, err),
            Ok((_, _, Err(e))) => panic!("{test} as a child: its end couldn’t be waited for: {e}"),
            Err(_) => panic!("the hang guard expired: {test} ran past {} s as a child", CHILD_HANG_GUARD.as_secs()),
        }
    }

    #[test]
    fn a_web_download_keeps_aged_document_pictures() {
        use std::{
            ffi::CString,
            os::unix::ffi::OsStrExt as _,
            time::{Duration, SystemTime},
        };
        if own_cache("pictures::tests::a_web_download_keeps_aged_document_pictures").is_some() {
            return;
        }
        let png = include_bytes!("../../../crates/richtext/testdata/printer.png");
        let held = hold(png).unwrap();
        let legacy = holding().join("0123456789abcdef.png");
        let mut pictures = Pictures::default();
        let expired = pictures.web("https://example.org/expired.png");
        let link = pictures.web("https://example.org/link.png");
        for path in [&legacy, &expired] {
            std::fs::write(path, png).unwrap();
        }
        let old = SystemTime::now() - Duration::from_secs(31 * 24 * 3600);
        for path in [&held, &legacy, &expired] {
            std::fs::File::open(path).unwrap().set_modified(old).unwrap();
        }
        std::os::unix::fs::symlink(&held, &link).unwrap();
        let link_name = CString::new(link.as_os_str().as_bytes()).unwrap();
        let time = libc::timespec { tv_sec: old.duration_since(SystemTime::UNIX_EPOCH).unwrap().as_secs().try_into().unwrap(), tv_nsec: 0 };
        // SAFETY: The path is NUL terminated and the two timestamps remain valid for the call.
        let aged = unsafe { libc::utimensat(libc::AT_FDCWD, link_name.as_ptr(), [time, time].as_ptr(), libc::AT_SYMLINK_NOFOLLOW) };
        assert_eq!(aged, 0, "could not age the symlink: {}", std::io::Error::last_os_error());

        let (url, served) = serve_png(png);
        let new = pictures.web(&url);
        let (send, loaded) = std::sync::mpsc::channel();
        pictures.set_sender(move |image| {
            let _ = send.send(image);
        });
        assert!(pictures.image(&new).is_none());
        let Loaded(path, image) = loaded.recv_timeout(LOAD_GUARD).expect("the new web picture did not load");
        assert_eq!(path, new);
        image.expect("the downloaded picture did not decode");
        served.join().unwrap();

        assert!(!expired.exists(), "an expired web picture survived the sweep");
        for path in [&held, &legacy] {
            assert_eq!(export_bytes(path, false).as_deref(), Some(png.as_slice()), "an aged held picture could no longer be exported: {}", path.display());
        }
        assert_eq!(std::fs::read_link(link).expect("the sweep removed an aged symlink"), held);
    }

    const LOAD_GUARD: std::time::Duration = std::time::Duration::from_secs(10);

    fn serve_png(png: &'static [u8]) -> (String, std::thread::JoinHandle<()>) {
        use std::{
            io::{BufRead as _, Write as _},
            net::{Ipv4Addr, TcpListener},
        };
        let server = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let url = format!("http://{}/new.png", server.local_addr().unwrap());
        let served = std::thread::spawn(move || {
            let (mut stream, _) = server.accept().unwrap();
            stream.set_read_timeout(Some(LOAD_GUARD)).unwrap();
            stream.set_write_timeout(Some(LOAD_GUARD)).unwrap();
            let mut request = std::io::BufReader::new((&mut stream).take(8192));
            let mut line = String::new();
            while line != "\r\n" {
                line.clear();
                assert_ne!(request.read_line(&mut line).unwrap(), 0, "incomplete HTTP request");
            }
            write!(stream, "HTTP/1.1 200 OK\r\nContent-Type: image/png\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", png.len()).unwrap();
            stream.write_all(png).unwrap();
        });
        (url, served)
    }

    #[test]
    fn a_web_download_leaves_another_writers_file_alone() {
        use std::io::Write as _;

        let dir = crate::test_dir::new("se-download-");
        let png = include_bytes!("../../../crates/richtext/testdata/printer.png");
        let (url, served) = serve_png(png);
        let path = dir.path().join(format!("{}.png", sha256_hex(url.as_bytes())));
        // A window using the old shared name pauses halfway through its write.
        let part = path.with_extension("part");
        let mut other = std::fs::File::create_new(&part).unwrap();
        other.write_all(b"first").unwrap();
        fetch(&url, &path).unwrap();
        served.join().unwrap();
        other.write_all(b"last").unwrap();
        assert!(std::fs::read(&path).unwrap() == png.as_slice(), "the other window wrote into the published picture");
        assert_eq!(std::fs::read(&part).unwrap().as_slice(), b"firstlast");

        // A failed rename must leave only the two files and the folder.
        let refused = dir.path().join("folder");
        std::fs::create_dir(&refused).unwrap();
        let (url, served) = serve_png(png);
        assert!(fetch(&url, &refused).is_err());
        served.join().unwrap();
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 3);
    }

    #[test]
    fn a_relative_cache_home_keeps_holding_pictures_in_the_home_cache() {
        const OLD_CACHE: &str = "relative-cache";
        if own_cache_with("pictures::tests::a_relative_cache_home_keeps_holding_pictures_in_the_home_cache", |child, dir| {
            child.current_dir(dir).env("XDG_CACHE_HOME", OLD_CACHE);
        })
        .is_some()
        {
            return;
        }
        let png = include_bytes!("../../../crates/richtext/testdata/printer.png");
        let held = hold(png).unwrap();
        let home_cache = PathBuf::from(std::env::var_os("HOME").unwrap()).join(".cache/olo/styled-edit/pictures");
        assert_eq!(held.parent(), Some(home_cache.as_path()), "a new picture was held under relative XDG_CACHE_HOME");
        assert_eq!(Pictures::default().web("https://example.org/cat.png").parent(), Some(home_cache.as_path()));

        let old_dir = Path::new(OLD_CACHE).join("olo/styled-edit/pictures");
        std::fs::create_dir_all(&old_dir).unwrap();
        let old = old_dir.join(held.file_name().unwrap());
        std::fs::write(&old, png).unwrap();
        for path in [held, old] {
            assert_eq!(export_bytes(&path, false).as_deref(), Some(png.as_slice()));
            std::fs::write(&path, &png[..40]).unwrap();
            assert!(export_bytes(&path, false).is_none(), "a held picture that was cut short could be exported: {}", path.display());
        }
    }

    #[test]
    fn without_a_home_held_pictures_use_the_temporary_cache() {
        temporary_cache("pictures::tests::without_a_home_held_pictures_use_the_temporary_cache", None);
    }

    #[test]
    fn a_picture_held_with_an_empty_home_is_still_verified() {
        temporary_cache("pictures::tests::a_picture_held_with_an_empty_home_is_still_verified", Some(""));
    }

    fn temporary_cache(test: &str, home: Option<&str>) {
        if own_cache_with(test, |child, dir| {
            let cwd = dir.join("cwd");
            let temp = dir.join("temp");
            std::fs::create_dir(&cwd).unwrap();
            std::fs::create_dir(&temp).unwrap();
            child.current_dir(cwd).env_remove("XDG_CACHE_HOME").env("TMPDIR", temp);
            if let Some(home) = home {
                child.env("HOME", home);
            } else {
                child.env_remove("HOME");
            }
        })
        .is_some()
        {
            return;
        }
        let png = include_bytes!("../../../crates/richtext/testdata/printer.png");
        let held = hold(png).unwrap();
        let temp_cache = std::env::temp_dir().join("olo/styled-edit/pictures");
        let old_cache = home.map(|home| Path::new(home).join(".cache/olo/styled-edit/pictures")).unwrap_or_else(|| temp_cache.clone());
        std::fs::create_dir_all(&old_cache).unwrap();
        let old = old_cache.join(held.file_name().unwrap());
        std::fs::write(&old, png).unwrap();
        assert_eq!(export_bytes(&old, false).as_deref(), Some(png.as_slice()));
        let mut other = std::io::Cursor::new(Vec::new());
        image::DynamicImage::ImageRgb8(image::RgbImage::new(2, 2)).write_to(&mut other, image::ImageFormat::Png).unwrap();
        std::fs::write(&old, other.into_inner()).unwrap();
        assert_eq!(
            (held.parent(), export_bytes(&old, false).is_some()),
            (Some(temp_cache.as_path()), false),
            "a new hold must use the temporary cache and export must refuse a substituted picture at the old path"
        );
    }

    #[test]
    fn a_failed_picture_paste_cleans_up_and_keeps_permissions_on_retry() {
        use std::{fs, os::unix::fs::PermissionsExt as _};

        if own_cache(std::thread::current().name().unwrap()).is_some() {
            return;
        }
        let mut png = std::io::Cursor::new(Vec::new());
        image::DynamicImage::ImageRgb8(image::RgbImage::new(3, 2)).write_to(&mut png, image::ImageFormat::Png).unwrap();
        let bytes = png.into_inner();
        let path = hold_read(&bytes).unwrap();

        // The paste cannot put a file where a folder now stands.
        fs::remove_file(&path).unwrap();
        fs::create_dir(&path).unwrap();
        let pasted = Pasted::default();
        assert!(pasted.hold(&bytes).is_err());
        assert_eq!(fs::read_dir(holding()).unwrap().count(), 1, "the failed paste left a temporary file");
        fs::remove_dir(&path).unwrap();

        // Repair a read-only copy that was cut short.
        fs::write(&path, &bytes[..8]).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o400)).unwrap();
        let (saved, decoded) = pasted.hold(&bytes).unwrap();
        assert!(decoded.is_some());
        assert_eq!(saved, path);
        assert_eq!(export_bytes(&saved, false), Some(bytes));
        assert_eq!(fs::metadata(saved).unwrap().permissions().mode() & 0o777, 0o400);
    }

    /// A document's picture held already, changed in the cache since
    /// (another picture put there, or the file cut short), is held again
    /// from the document's own bytes when the document is read in again,
    /// and a save as Rich Text writes those. Before, the document took
    /// whatever the cache had under that name. One swapped for a large
    /// sparse file is held again without reading it.
    #[test]
    fn a_held_picture_changed_since_is_held_again() {
        if own_cache("pictures::tests::a_held_picture_changed_since_is_held_again").is_some() {
            return;
        }
        let printer = std::fs::read(concat!(env!("CARGO_MANIFEST_DIR"), "/../../crates/richtext/testdata/printer.png")).unwrap();
        let picture = olo_richtext::Picture { data: printer.clone(), width: 48.0, height: 48.0, alt: "A printer".into() };
        let doc = olo_richtext::Document { paragraphs: vec![olo_richtext::Paragraph { picture: Some(picture), ..Default::default() }], ..Default::default() };
        let docx = olo_richtext::write_docx(&doc).unwrap();
        let read_in = || crate::convert::from_rich(olo_richtext::read_docx(&docx).unwrap()).unwrap();
        let held = |runs: &[crate::doc::Run]| runs.iter().find_map(|r| r.style.picture.as_ref()).map(|p| PathBuf::from(&p.path)).expect("a picture");
        let file = held(&read_in().1);
        let mut other = std::io::Cursor::new(Vec::new());
        image::DynamicImage::ImageRgb8(image::RgbImage::new(2, 2)).write_to(&mut other, image::ImageFormat::Png).unwrap();
        for (changed, how) in [(other.into_inner(), "another picture"), (printer[..40].to_vec(), "cut short")] {
            std::fs::write(&file, &changed).unwrap();
            let (text, runs, paras) = read_in();
            assert_eq!(std::fs::read(held(&runs)).unwrap(), printer, "{how} in the cache was shown");
            let saved = crate::convert::to_rich_whole(&text, &runs, &paras, crate::doc::Align::Left).expect("every picture read");
            let written = saved.paragraphs.iter().find_map(|p| p.picture.as_ref()).expect("its picture written");
            assert!(written.data == printer, "{how} in the cache was saved");
        }
        // (What this program has read so far, in bytes: the kernel's count.)
        let read_so_far = || {
            let io = std::fs::read_to_string("/proc/self/io").unwrap();
            io.lines().find_map(|l| l.strip_prefix("rchar: ")).unwrap().parse::<u64>().unwrap()
        };
        std::fs::File::create(&file).and_then(|f| f.set_len(256 << 20)).unwrap();
        let before = read_so_far();
        assert_eq!(hold(&printer).unwrap(), file);
        let read = read_so_far() - before;
        assert!(read < 64 << 10, "{read} bytes read of a sparse file in the picture’s place");
        assert_eq!(std::fs::read(&file).unwrap(), printer, "a sparse file in the cache wasn’t held again");
    }

    /// The pictures a test's child held in its own cache (`own_cache`).
    pub(crate) fn held_in(dir: &tempfile::TempDir) -> usize {
        std::fs::read_dir(dir.path().join("cache/olo/styled-edit/pictures")).map_or(0, |d| d.count())
    }

    /// How many times the workers decoded a picture for display.
    pub(crate) static DECODED: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

    /// The same picture pasted twice at once (two windows, or a paste
    /// pressed again) is held whole for both. Before, both wrote the one
    /// `.saving` file: one rename could land while the other was still
    /// writing, its worker decoding half a picture, and the other's rename
    /// failed, its paste lost with no word.
    #[test]
    fn a_picture_held_twice_at_once_is_whole_for_both() {
        if let Some(dir) = own_cache("pictures::tests::a_picture_held_twice_at_once_is_whole_for_both") {
            assert_eq!(held_in(&dir), 1, "one picture kept, and nothing half written left beside it");
            return;
        }
        const AT_ONCE: usize = 8;
        let mut data = b"\x89PNG\r\n\x1a\n".to_vec();
        data.extend((0..8u32 << 20).map(|i| (i.wrapping_mul(2_654_435_761) >> 24) as u8));
        let data = Arc::new(data);
        let start = Arc::new(std::sync::Barrier::new(AT_ONCE));
        let holders: Vec<_> = (0..AT_ONCE)
            .map(|_| {
                let (data, start) = (data.clone(), start.clone());
                std::thread::spawn(move || {
                    start.wait();
                    let path = hold(&data).ok()?;
                    // (Read as soon as it's held, as the paste's worker does.)
                    Some((std::fs::read(&path).ok()? == *data, path))
                })
            })
            .collect();
        let held: Vec<_> = holders.into_iter().map(|h| h.join().unwrap()).collect();
        assert!(
            held.iter().all(|h| h.as_ref().is_some_and(|(whole, _)| *whole)),
            "a picture held at once with another was lost or read half written: {:?}",
            held.iter().map(|h| h.as_ref().map(|(whole, _)| whole)).collect::<Vec<_>>()
        );
    }

    #[test]
    fn saved_paths_are_relative_and_held_ones_copied() {
        if let Some(dir) = own_cache("pictures::tests::saved_paths_are_relative_and_held_ones_copied") {
            assert_eq!(held_in(&dir), 1, "its held picture kept in its own cache");
            return;
        }
        use crate::doc::{Picture, Run, Style};
        let dir = std::env::temp_dir().join(format!("se-pictures-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let near = dir.join("a.png");
        std::fs::write(&near, b"\x89PNG").unwrap();
        let held = hold(b"\x89PNG held picture").unwrap();
        let pic = |p: &Path| Style { picture: Some(Picture { path: p.to_owned(), width: 1.0, height: 1.0, alt: String::new() }), ..Style::default() };
        let runs = vec![Run { len: 3, style: pic(&near) }, Run { len: 3, style: pic(&held) }, Run { len: 3, style: pic(Path::new("/elsewhere/b.png")) }];
        let doc = dir.join("Report.txt");
        let mut saved = settle(&runs, &doc);
        let paths: Vec<_> = saved.iter().map(|r| r.style.picture.as_ref().unwrap().path.clone()).collect();
        let name = held.file_name().unwrap();
        assert_eq!(paths, [PathBuf::from("a.png"), Path::new("Report pictures").join(name), PathBuf::from("/elsewhere/b.png")]);
        assert!(dir.join("Report pictures").join(name).exists());
        absolute(&mut saved, &doc);
        assert_eq!(saved[0].style.picture.as_ref().unwrap().path, near);
        std::fs::remove_dir_all(&dir).unwrap();
    }

}

#[cfg(test)]
mod web_tests {
    use super::*;

    /// A picture on the web is kept under its address's SHA-256, with its
    /// kind as the address says it (none for an odd one), the same each
    /// time; and loading it is asked of that file.
    #[test]
    fn a_picture_on_the_web_has_a_file_of_its_own() {
        let mut p = Pictures::default();
        let a = p.web("https://example.org/a/cat.JPG?size=2#top");
        assert_eq!(a.extension().and_then(|e| e.to_str()), Some("jpg"));
        assert_eq!(a.file_stem().and_then(|s| s.to_str()).map(str::len), Some(64));
        assert_eq!(a, p.web("https://example.org/a/cat.JPG?size=2#top"));
        assert_ne!(a, p.web("https://example.org/a/dog.jpg"));
        assert!(a.starts_with(holding()));
        let odd = p.web("https://example.org/picture?id=7");
        assert_eq!(odd.extension(), None);
        assert_eq!(p.web.get(&odd).map(String::as_str), Some("https://example.org/picture?id=7"));
    }
}
