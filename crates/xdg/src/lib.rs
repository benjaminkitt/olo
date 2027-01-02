//! Freedesktop plumbing shared by app_server and the kit (which re-exports
//! it): Olo's data directories, `.desktop` entries, and icon lookup
//! (Olo's own set in the current [`themes`] theme first: an icon's
//! drawing, `svg/NAME.svg`, rendered for the size asked ([`svg`]), else
//! its pre-scaled pictures; then freedesktop icon themes) and decoding.

use std::{
    io::{self, Read, Seek, SeekFrom},
    path::{Path, PathBuf},
    sync::OnceLock,
};

#[cfg(test)]
mod open_tests;

#[cfg(test)]
#[path = "../../../tools/dev/test_dir.rs"]
mod test_dir;

pub mod apps;
pub mod chrome;
pub mod cursors;
pub mod dbus_service;
pub mod desktop_entry;
pub mod electron;
pub mod experimental;
pub mod gvdb;
pub mod launcher;
/// The rename that never replaces and the Trash: `olo-files`' (the file
/// rules Tracker, the Armada daemon and the rest share, with nothing of a
/// desktop's), here where they always were.
pub use olo_files::{file, trash};
pub mod legacy;
pub mod locale;
pub mod mime;
pub mod open;
pub mod quirks;
pub mod realtime;
pub mod reference;
pub mod scope;
pub mod session;
pub mod svg;
pub mod themes;
pub mod wallpapers;

/// The device-pixel sizes Olo's icons are given to other programs at
/// (the icon theme app_server writes: a drawing is rendered at any size,
/// a freedesktop theme holds a few).
pub const ICON_SIZES: &[u32] = &[16, 24, 32, 48, 64, 96, 128, 256];

/// Olo's own drawing of icon `name` for theme `theme` (the theme's own,
/// else the classic set's, which the theme shows in its colours), if
/// Olo has one.
pub fn own_icon(theme: &str, name: &str) -> Option<PathBuf> {
    themes::icon_dirs(theme).map(|d| d.join("svg").join(format!("{name}.svg"))).find(|p| p.is_file())
}

/// Olo's own icon `name` rendered at `px` device pixels in theme
/// `theme`, as Olo shows it, and not kept: for what's written somewhere
/// of its own (the icon theme other programs read, a web page).
pub fn render_own_icon(theme: &str, name: &str, px: u32) -> Option<Image> {
    let path = own_icon(theme, name)?;
    let drawing = icon_bytes(&path, ICON_LIMIT)?;
    match themes::recolour(theme).filter(|_| !themes::is_its_own(theme, &path)) {
        Some(rules) => svg::render(rules.apply(name, std::str::from_utf8(&drawing).ok()?).as_bytes(), px, true),
        None => svg::render(&drawing, px, true),
    }
}

/// What changes when any of Olo's icons `names` would be drawn
/// differently in theme `theme`: the drawings' files (which, changed
/// when, how long) and the theme's rules for them.
pub fn own_icons_stamp<'a>(theme: &str, names: impl Iterator<Item = &'a str>) -> u64 {
    use std::hash::{Hash as _, Hasher as _};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    themes::recolour(theme).map(svg::Recolour::key).hash(&mut h);
    for name in names {
        let path = own_icon(theme, name);
        let stamp = path.as_deref().and_then(file_stamp);
        (path, stamp).hash(&mut h);
    }
    h.finish()
}

/// What tells a file changed: when its text and its permissions last
/// changed, its mode, which file it is and how long it is (none: it can't
/// be looked at). A file put in place with the old one's time, or made
/// readable again, has another.
pub(crate) type FileStamp = (std::time::SystemTime, i64, i64, u32, u64, u64, u64);

/// [`FileStamp`] of the file at `path`, through links.
pub(crate) fn file_stamp(path: &Path) -> Option<FileStamp> {
    use std::os::unix::fs::MetadataExt;
    let m = std::fs::metadata(path).ok()?;
    Some((m.modified().ok()?, m.ctime(), m.ctime_nsec(), m.mode(), m.dev(), m.ino(), m.len()))
}

/// Directories holding Olo's data (icons/, backgrounds/, ...).
pub fn data_dirs() -> &'static [PathBuf] {
    const BUILD_DIR_LIMIT: u64 = 16 * 1024;
    static DIRS: OnceLock<Vec<PathBuf>> = OnceLock::new();
    DIRS.get_or_init(|| {
        let mut v = Vec::new();
        if let Some(d) = std::env::var_os("OLO_DATA") {
            v.push(PathBuf::from(d));
        }
        // Development: target/<profile>/<bin> → <repo>/data; a test's
        // binary can be deeper (target/debug/build/<crate>/<hash>/out/,
        // as kache lays them out): looking only four up, tests read the
        // installed data instead, stale or missing (the veil's tests
        // passed on the old logo's installed files).
        if let Ok(exe) = std::env::current_exe() {
            for up in exe.ancestors().skip(1).take(7) {
                let d = up.join("data");
                if d.join("icons").is_dir() {
                    v.push(d);
                    break;
                }
            }
        }
        // Run by cargo (`cargo test`, `cargo run`) with its builds kept
        // somewhere else (`CARGO_TARGET_DIR`: an agent's own folder, a
        // scratch one): the tree of the package being run, which cargo
        // names. Without it such a test read the installed data, stale
        // or missing; with the catalogs data too, the wrong words.
        if let Some(package) = std::env::var_os("CARGO_MANIFEST_DIR") {
            for up in Path::new(&package).ancestors().take(5) {
                let d = up.join("data");
                if d.join("icons").is_dir() {
                    if !v.contains(&d) {
                        v.push(d);
                    }
                    break;
                }
            }
        }
        // An Olo installed in a place of its own (PREFIX/bin/x beside
        // PREFIX/share/olo): its own data, before the home folder's. A
        // Rex host's, for its agents' screens, is one
        // (~/.local/share/olo/desktop: `olo screen install`), on a host
        // whose home has none of Olo's data. (For ~/.local it is the
        // home folder's own, below.)
        if let Ok(exe) = std::env::current_exe()
            && let Some(prefix) = exe.parent().and_then(Path::parent)
        {
            let d = prefix.join("share/olo");
            if d.join("icons").is_dir() && !v.contains(&d) {
                v.push(d);
            }
        }
        if let Some(home) = home_dir() {
            let installed = home.join(".local/share/olo");
            // The tree it was built from (recorded by the installer): new
            // data shows up there before an upgrade copies it over.
            let tree = reference::read_text(&installed.join("build-dir"), BUILD_DIR_LIMIT).and_then(|t| Path::new(t.trim()).ancestors().nth(2).map(|r| r.join("data")));
            if !v.contains(&installed) {
                v.push(installed);
            }
            v.extend(tree);
        }
        v.push("/usr/local/share/olo".into());
        v.push("/usr/share/olo".into());
        v.retain(|d| d.is_dir());
        v
    })
}

/// Embedded font bytes registered by standalone single-binary builds (e.g. `olo-armada`)
/// so Noto Sans & Noto Sans Mono load with zero external files on disk.
static EMBEDDED_FONTS: std::sync::OnceLock<&'static [&'static [u8]]> = std::sync::OnceLock::new();

/// Embedded SVG icon table `(name, svg_bytes)` registered by standalone single-binary builds.
static EMBEDDED_ICONS: std::sync::OnceLock<&'static [(&'static str, &'static [u8])]> = std::sync::OnceLock::new();

/// Register embedded font files for standalone builds without `/usr/share/olo/fonts`.
pub fn register_embedded_fonts(fonts: &'static [&'static [u8]]) {
    let _ = EMBEDDED_FONTS.set(fonts);
}

/// Embedded font files registered for standalone single-binary builds.
pub fn embedded_fonts() -> &'static [&'static [u8]] {
    EMBEDDED_FONTS.get().copied().unwrap_or(&[])
}

/// Register embedded SVG icons `(stem_name, svg_bytes)` for standalone builds.
pub fn register_embedded_icons(icons: &'static [(&'static str, &'static [u8])]) {
    let _ = EMBEDDED_ICONS.set(icons);
}

fn find_embedded_icon(name: &str) -> Option<&'static [u8]> {
    EMBEDDED_ICONS.get()?.iter().find(|&&(n, _)| n == name).map(|&(_, b)| b)
}

/// How far the kit and app_server thicken small text, in points.
/// OLO_TEXT_DARKEN sets the amount at 12 pt. It tapers to zero at 24 pt.
pub fn text_darkening(points: f32) -> f32 {
    static AT_12: OnceLock<f32> = OnceLock::new();
    let at_12 = *AT_12.get_or_init(|| std::env::var("OLO_TEXT_DARKEN").ok().and_then(|v| v.parse::<f32>().ok()).filter(|v| v.is_finite()).unwrap_or(0.1).max(0.));
    at_12 * ((24. - points) / 12.).clamp(0., 1.)
}

/// Olo's own fonts (`data/fonts`: Noto Sans and the faces that fill in
/// its symbols), from the first data directory that has them.
pub fn fonts_dir() -> Option<PathBuf> {
    data_dirs().iter().map(|d| d.join("fonts")).find(|d| d.is_dir())
}

/// The freedesktop data directories, most important first
/// ([`xdg_data_dirs_from`]), then Flatpak's exports.
pub fn xdg_data_dirs() -> Vec<PathBuf> {
    let mut v = xdg_data_dirs_from(|key| std::env::var_os(key));
    let flatpak = PathBuf::from("/var/lib/flatpak/exports/share");
    if !v.contains(&flatpak) {
        v.push(flatpak);
    }
    v
}

/// The freedesktop data directories in the environment `var` gives, most
/// important first: the person's ([`user_data_home`]), then the absolute
/// ones `XDG_DATA_DIRS` names (the spec's two when it's unset or empty),
/// each once. A relative entry is left out, as the spec says.
pub(crate) fn xdg_data_dirs_from(var: impl Fn(&str) -> Option<std::ffi::OsString>) -> Vec<PathBuf> {
    let mut v: Vec<PathBuf> = user_home_from(&var, "XDG_DATA_HOME", ".local/share").into_iter().collect();
    let system = var("XDG_DATA_DIRS").filter(|d| !d.is_empty()).unwrap_or_else(|| "/usr/local/share:/usr/share".into());
    for dir in std::env::split_paths(&system).filter(|d| d.is_absolute()) {
        if !v.contains(&dir) {
            v.push(dir);
        }
    }
    v
}

/// The system's config directories, most important first: the absolute
/// ones `XDG_CONFIG_DIRS` names, or `/etc/xdg` when it's unset or empty.
pub fn system_config_dirs() -> Vec<PathBuf> {
    let dirs = std::env::var_os("XDG_CONFIG_DIRS").filter(|d| !d.is_empty()).unwrap_or_else(|| "/etc/xdg".into());
    std::env::split_paths(&dirs).filter(|d| d.is_absolute()).collect()
}

/// Find the best source file for `name` at `px` device pixels, in the
/// current theme.
pub fn find_icon(name: &str, px: u32) -> Option<PathBuf> {
    find_icon_in(themes::current().id, name, px)
}

/// As [`find_icon`], in theme `theme` (e.g. to show it before it is
/// chosen).
pub fn find_icon_in(theme: &str, name: &str, px: u32) -> Option<PathBuf> {
    if name.starts_with('/') {
        let p = PathBuf::from(name);
        return p.is_file().then_some(p);
    }
    // Ours: its drawing, rendered for the size: the theme's own, else the
    // classic set's (which `load_icon_in` shows in the theme's colours).
    if let Some(drawn) = own_icon(theme, name) {
        return Some(drawn);
    }
    // Freedesktop themes.
    for base in xdg_data_dirs() {
        for theme in ["hicolor", "Adwaita", "breeze"] {
            let root = base.join("icons").join(theme);
            if !root.is_dir() {
                continue;
            }
            let mut best: Option<(u32, PathBuf)> = None;
            for sub in ["apps", "mimetypes", "places", "devices", "categories", "actions", "status"] {
                let svg = root.join("scalable").join(sub).join(format!("{name}.svg"));
                if svg.is_file() {
                    return Some(svg);
                }
                for s in [16u32, 22, 24, 32, 48, 64, 96, 128, 256, 512] {
                    let p = root.join(format!("{s}x{s}")).join(sub).join(format!("{name}.png"));
                    if p.is_file() {
                        let better = match &best {
                            None => true,
                            Some((b, _)) => (s >= px && (*b < px || s < *b)) || (*b < px && s > *b),
                        };
                        if better {
                            best = Some((s, p));
                        }
                    }
                }
            }
            if let Some((_, p)) = best {
                return Some(p);
            }
        }
        for ext in ["svg", "png"] {
            let p = base.join("pixmaps").join(format!("{name}.{ext}"));
            if p.is_file() {
                return Some(p);
            }
        }
    }
    None
}

/// A decoded icon: RGBA8, `premultiplied` or straight alpha as decoded.
#[derive(Debug, Clone)]
pub struct Image {
    pub width: u32,
    pub height: u32,
    pub rgba: Vec<u8>,
    pub premultiplied: bool,
}

/// A screenshot has one device pixel per sample. Record the display's
/// density so documents can place the same region at the same size.
pub fn write_screenshot_png(out: impl io::Write, (width, height): (u32, u32), rgba: &[u8], scale: f64) -> io::Result<()> {
    let mut encoder = png::Encoder::new(out, width, height);
    encoder.set_color(png::ColorType::Rgba);
    encoder.set_depth(png::BitDepth::Eight);
    encoder.set_compression(png::Compression::Fast);
    encoder.set_filter(png::Filter::Adaptive);
    let ppm = (96.0 * scale / 0.0254).round() as u32;
    if ppm > 0 {
        encoder.set_pixel_dims(Some(png::PixelDimensions { xppu: ppm, yppu: ppm, unit: png::Unit::Meter }));
    }
    let mut writer = encoder.write_header()?;
    writer.write_image_data(rgba)?;
    writer.finish()?;
    Ok(())
}

pub struct PngSize {
    pub pixels: (u32, u32),
    pub per_metre: Option<(u32, u32)>,
}

/// Read up to the image data. A unitless pHYs gives only the pixel
/// aspect ratio, so it cannot tell us the size on paper.
pub fn png_size(input: impl io::BufRead + Seek) -> Option<PngSize> {
    let mut decoder = png::Decoder::new(input);
    decoder.set_ignore_text_chunk(true);
    decoder.set_ignore_iccp_chunk(true);
    let reader = decoder.read_info().ok()?;
    let info = reader.info();
    let per_metre = info.pixel_dims.filter(|d| d.unit == png::Unit::Meter && d.xppu > 0 && d.yppu > 0).map(|d| (d.xppu, d.yppu));
    Some(PngSize { pixels: info.size(), per_metre })
}

impl Image {
    /// Convert to premultiplied alpha (what compositors and tiny-skia want).
    pub fn into_premultiplied(mut self) -> Image {
        if !self.premultiplied {
            for p in self.rgba.as_chunks_mut::<4>().0 {
                let a = p[3] as u32;
                for c in &mut p[..3] {
                    *c = ((*c as u32 * a + 127) / 255) as u8;
                }
            }
            self.premultiplied = true;
        }
        self
    }
}

/// Icon `name` (ours, a theme name, or an absolute path) for `px` device
/// pixels: Olo's own drawing rendered at `px` (any SVG is), or another
/// program's best pre-scaled PNG.
pub fn load_icon(name: &str, px: u32) -> Option<Image> {
    load_icon_in(themes::current().id, name, px)
}

/// As [`load_icon`], in theme `theme`.
pub fn load_icon_in(theme: &str, name: &str, px: u32) -> Option<Image> {
    let Some(path) = find_icon_in(theme, name, px) else {
        let bytes = find_embedded_icon(name)?;
        return svg::render(bytes, px, true);
    };
    if path.extension().is_some_and(|e| e == "svg") {
        // (Olo's own drawings are drawn for the size, once: `svg::own`;
        // the classic set's, filling in for a theme, in the theme's
        // colours.)
        if !svg::is_own(&path) {
            svg::render(&icon_bytes(&path, ICON_LIMIT)?, px, false)
        } else if let Some(rules) = themes::recolour(theme).filter(|_| !themes::is_its_own(theme, &path)) {
            svg::own_recoloured(&path, px, themes::resolve(theme).id, rules)
        } else {
            svg::own(&path, px)
        }
    } else {
        decode_pixels(std::io::Cursor::new(icon_bytes(&path, ICON_LIMIT)?), 4096 * 4096)
    }
}

impl Image {
    /// The picture as a PNG file's bytes (straight alpha, as PNG has it).
    pub fn to_png(&self) -> Option<Vec<u8>> {
        let mut rgba = self.rgba.clone();
        if self.premultiplied {
            for p in rgba.as_chunks_mut::<4>().0 {
                let a = u32::from(p[3]);
                if a > 0 && a < 255 {
                    for c in &mut p[..3] {
                        *c = ((u32::from(*c) * 255 + a / 2) / a).min(255) as u8;
                    }
                }
            }
        }
        let mut out = Vec::new();
        let mut encoder = png::Encoder::new(&mut out, self.width, self.height);
        encoder.set_color(png::ColorType::Rgba);
        encoder.set_depth(png::BitDepth::Eight);
        let mut writer = encoder.write_header().ok()?;
        writer.write_image_data(&rgba).ok()?;
        writer.finish().ok()?;
        Some(out)
    }
}

/// The largest icon file that is drawn, in bytes.
// A launcher can name a file directly. Check the opened file too, and
// cap the read even if it grows between the metadata check and EOF.
pub const ICON_LIMIT: usize = 4 * 1024 * 1024;

fn icon_bytes(path: &Path, limit: usize) -> Option<Vec<u8>> {
    #[cfg(test)]
    open_tests::before_read(path);
    reference::read_bytes(path, limit as u64)
}

pub fn decode_png(path: &Path) -> Option<Image> {
    let (file, length) = reference::open_regular(path)?;
    decode_pixels(io::BufReader::new(PngInput { file, length, position: 0 }), usize::MAX)
}

// Stream the PNG with a fixed end even if the opened file keeps growing.
struct PngInput {
    file: std::fs::File,
    length: u64,
    position: u64,
}

impl Read for PngInput {
    fn read(&mut self, bytes: &mut [u8]) -> io::Result<usize> {
        let available = self.length.saturating_sub(self.position).min(bytes.len() as u64) as usize;
        let read = self.file.read(&mut bytes[..available])?;
        self.position += read as u64;
        Ok(read)
    }
}

impl Seek for PngInput {
    fn seek(&mut self, position: SeekFrom) -> io::Result<u64> {
        let position = match position {
            SeekFrom::End(offset) => SeekFrom::Start(self.length.checked_add_signed(offset).ok_or(io::ErrorKind::InvalidInput)?),
            other => other,
        };
        self.position = self.file.seek(position)?;
        Ok(self.position)
    }
}

fn decode_pixels(input: impl std::io::BufRead + std::io::Seek, max_pixels: usize) -> Option<Image> {
    let mut decoder = png::Decoder::new(input);
    // Any PNG as 8 bits a channel: a palette's (an AppImage's icon), 16
    // bits' and a transparent colour's too.
    decoder.set_transformations(png::Transformations::normalize_to_color8());
    let mut reader = decoder.read_info().ok()?;
    let (w, h) = reader.info().size();
    if (w as usize).checked_mul(h as usize)? > max_pixels {
        return None;
    }
    let mut buf = vec![0; reader.output_buffer_size()?];
    let info = reader.next_frame(&mut buf).ok()?;
    let (w, h) = (info.width as usize, info.height as usize);
    let rgba: Vec<u8> = match (info.color_type, info.bit_depth) {
        (png::ColorType::Rgba, png::BitDepth::Eight) => buf[..w * h * 4].to_vec(),
        (png::ColorType::Rgb, png::BitDepth::Eight) => buf[..w * h * 3].as_chunks::<3>().0.iter().flat_map(|p| [p[0], p[1], p[2], 255]).collect(),
        (png::ColorType::GrayscaleAlpha, png::BitDepth::Eight) => buf[..w * h * 2].as_chunks::<2>().0.iter().flat_map(|p| [p[0], p[0], p[0], p[1]]).collect(),
        (png::ColorType::Grayscale, png::BitDepth::Eight) => buf[..w * h].iter().flat_map(|&g| [g, g, g, 255]).collect(),
        _ => return None,
    };
    Some(Image { width: w as u32, height: h as u32, rgba, premultiplied: false })
}

/// Whether Olo's own set (the Classic one, which every theme draws in
/// full) has an icon named `name`: our own take on another program's
/// (`google-chrome`, `slack`). Read once.
pub fn has_own_icon(name: &str) -> bool {
    if find_embedded_icon(name).is_some() {
        return true;
    }
    static NAMES: std::sync::OnceLock<std::collections::HashSet<String>> = std::sync::OnceLock::new();
    NAMES
        .get_or_init(|| {
            let mut names = std::collections::HashSet::new();
            for dir in data_dirs() {
                if let Ok(rd) = std::fs::read_dir(dir.join("icons/svg")) {
                    names.extend(rd.flatten().filter_map(|f| Some(f.path().file_stem()?.to_string_lossy().into_owned())));
                }
            }
            names
        })
        .contains(name)
}

/// The icon name a desktop app declares (`Icon=` in its .desktop file),
/// looked up by app id / desktop file name.
pub fn icon_for_app(app_id: &str) -> Option<String> {
    desktop_entry::find(app_id)?.icon
}

/// Where program `name` is installed: beside the running executable (so a
/// dev build finds its sibling dev builds), then on PATH.
pub fn find_program(name: &str) -> Option<PathBuf> {
    program_places(name).find(|p| p.is_file())
}

/// Where program `name` may be, in the order [`find_program`] looks.
pub(crate) fn program_places(name: &str) -> impl Iterator<Item = PathBuf> {
    let beside = std::env::current_exe().ok().and_then(|e| Some(e.parent()?.join(name)));
    let path = std::env::var_os("PATH").unwrap_or_default();
    let dirs: Vec<PathBuf> = std::env::split_paths(&path).collect();
    let name = name.to_owned();
    beside.into_iter().chain(dirs.into_iter().map(move |d| d.join(&name)))
}

/// Olo's pointer as an XCursor theme, for programs that draw their own
/// (app_server's `xcursor.rs` writes it; olo-session names it in
/// `XCURSOR_THEME` and `XCURSOR_SIZE`): its name, and its size at 1×.
pub const CURSOR_THEME: &str = "Olo";
pub const CURSOR_SIZE: u32 = 22;

/// What an Olo session tells programs it is (`XDG_CURRENT_DESKTOP`): Olo,
/// then GNOME, whose settings it serves (`org.gnome.desktop.interface` in
/// dconf, the GTK portals, GTK themes in Olo's colours). Programs that
/// only know the big desktops follow Olo's look by it: Qt takes its GTK
/// theme for GNOME (Olo's palette and fonts, light or dark, live), but
/// its plain one for a name it doesn't know.
pub const CURRENT_DESKTOP: &str = "Olo:GNOME";

/// GIO (GLib's files, in GTK and GNOME programs, Chrome) without GNOME's
/// gvfs: its own local files and the system's mounts (`unix`), so no
/// gvfsd, gvfsd-fuse, gvfsd-metadata or volume monitors start for the
/// programs Olo starts. (Trash and recent files are GIO's own on local
/// files; Olo's Tracker is the file manager.) Set for what olo-session
/// starts, never exported to systemd, so a GNOME login after has gvfs.
pub const GIO_LOCAL: [(&str, &str); 2] = [("GIO_USE_VFS", "local"), ("GIO_USE_VOLUME_MONITOR", "unix")];

/// Replace this process with its next build. Only the program, arguments
/// and individual environment changes (including removals) are used.
/// A working directory is refused. Do not set stdio, credentials, arg0,
/// env_clear or pre_exec. Command does not expose those settings here.
/// Pass the executable's path. On Linux the session falls back to looking
/// up its own name on the running process's PATH.
///
/// Command::exec resets SIGPIPE across the process before it tries to exec.
/// A write to a closed pipe on another thread can then kill the app, even
/// if the upgrade fails. Our new build ignores SIGPIPE too. The calling
/// thread keeps its signal mask, as with Command::exec. In particular,
/// the session needs SIGIO blocked from exec through startup.
pub fn exec_self(cmd: &std::process::Command) -> std::io::Error {
    use std::{collections::BTreeMap, ffi::CString, os::unix::ffi::OsStrExt as _};

    fn strings(cmd: &std::process::Command) -> std::io::Result<(Vec<CString>, Vec<CString>)> {
        let argv = std::iter::once(cmd.get_program()).chain(cmd.get_args()).map(|s| CString::new(s.as_bytes())).collect::<Result<Vec<_>, _>>()?;
        let mut env = std::env::vars_os().collect::<BTreeMap<_, _>>();
        for (key, value) in cmd.get_envs() {
            if let Some(value) = value {
                env.insert(key.to_owned(), value.to_owned());
            } else {
                env.remove(key);
            }
        }
        let mut envp = Vec::with_capacity(env.len());
        for (mut key, value) in env {
            key.push("=");
            key.push(value);
            envp.push(CString::new(key.as_bytes())?);
        }
        Ok((argv, envp))
    }

    if cmd.get_current_dir().is_some() {
        return std::io::Error::new(std::io::ErrorKind::InvalidInput, "a self-exec must keep the working directory");
    }
    let (argv, envp) = match strings(cmd) {
        Ok(pair) => pair,
        Err(e) => return e,
    };
    let pointers = |strings: &[CString]| strings.iter().map(|s| s.as_ptr()).chain(std::iter::once(std::ptr::null())).collect::<Vec<_>>();
    let args = pointers(&argv);
    let vars = pointers(&envp);
    // SAFETY: both arrays end in a null pointer and their C strings
    // stay alive until exec returns or replaces this process.
    unsafe {
        #[cfg(target_os = "linux")]
        libc::execvpe(args[0], args.as_ptr(), vars.as_ptr());
        #[cfg(not(target_os = "linux"))]
        libc::execve(args[0], args.as_ptr(), vars.as_ptr());
    }
    std::io::Error::last_os_error()
}

/// Check the installed replacement before passing it a reader at exec.
/// The reader still has to authenticate every packet.
pub fn supports_reader(program: &Path, marker: &[u8]) -> bool {
    if marker.is_empty() || marker.len() > 32768 {
        return false;
    }
    let Some((file, length)) = reference::open_regular(program) else { return false };
    let mut file = file.take(length);
    let mut buf = [0u8; 32768];
    let mut kept = 0;
    while let Ok(n) = file.read(&mut buf[kept..]) {
        if n == 0 {
            break;
        }
        let end = kept + n;
        // SAFETY: both slices are readable for the lengths given.
        if !unsafe { libc::memmem(buf.as_ptr().cast(), end, marker.as_ptr().cast(), marker.len()) }.is_null() {
            return true;
        }
        kept = end.min(marker.len() - 1);
        buf.copy_within(end - kept..end, 0);
    }
    false
}

/// Give this process's replacement a single private reader. Only its
/// descriptor number goes in the environment. Claim it before starting
/// any threads or children and immediately restore close-on-exec.
pub fn exec_private(cmd: &mut std::process::Command, reader: std::os::fd::BorrowedFd<'_>) -> std::io::Error {
    // A child launched on another thread must never see the reader.
    // Use a short-lived thread so even a failed exec leaves every
    // existing thread using the same descriptor table.
    use std::os::fd::AsRawFd;
    let fd = reader.as_raw_fd();
    cmd.env("OLO_UPGRADE_FD", fd.to_string());
    std::thread::scope(|scope| {
        let attempt = std::thread::Builder::new().name("private exec".into()).spawn_scoped(scope, move || {
            // SAFETY: the calling thread owns its copy of the table
            // after unshare and the caller keeps the reader alive.
            unsafe {
                if libc::unshare(libc::CLONE_FILES) < 0 || libc::fcntl(fd, libc::F_SETFD, 0) < 0 {
                    return std::io::Error::last_os_error();
                }
            }
            exec_self(cmd)
        });
        match attempt {
            Ok(thread) => thread.join().unwrap_or_else(|_| std::io::Error::other("upgrade thread stopped")),
            Err(e) => e,
        }
    })
}

/// For an Olo program re-executing in place after an upgrade: bring up to
/// date what the environment kept from a session started on an older build
/// (`XDG_CURRENT_DESKTOP` said only "Olo"; no [`GIO_LOCAL`]), so the
/// programs it starts from then on have them without a new session.
pub fn upgrade_env(cmd: &mut std::process::Command) {
    if std::env::var("XDG_CURRENT_DESKTOP").is_ok_and(|d| d == "Olo") {
        cmd.env("XDG_CURRENT_DESKTOP", CURRENT_DESKTOP);
    }
    if std::env::var_os("OLO_SESSION").is_some() {
        for (k, v) in GIO_LOCAL {
            if std::env::var_os(k).is_none() {
                cmd.env(k, v);
            }
        }
        // (A session from Olo's own login had no language at all:
        // `locale`. Each program takes the system's as it re-executes,
        // and what it starts from then on has it.)
        for (k, v) in locale::missing_here() {
            cmd.env(k, v);
        }
    }
}

/// The user's runtime directory (`XDG_RUNTIME_DIR` if it's absolute,
/// where the session's sockets and per-display files are). A program
/// started with a bare environment (a coding agent's MCP server: Codex
/// passes only HOME, PATH and a few more) or a relative one finds the
/// standard one, /run/user/UID, when it's there and the user's; else the
/// temporary directory if `TMPDIR` is absolute, else /tmp. Never a
/// relative folder.
pub fn runtime_dir() -> std::path::PathBuf {
    runtime_dir_under(Path::new("/run/user"))
}

/// [`runtime_dir`], with the per-user runtime folders in `users`.
fn runtime_dir_under(users: &Path) -> PathBuf {
    if let Some(dir) = std::env::var_os("XDG_RUNTIME_DIR").map(PathBuf::from).filter(|d| d.is_absolute()) {
        return dir;
    }
    // SAFETY: getuid can't fail.
    let uid = unsafe { libc::getuid() };
    let standard = users.join(uid.to_string());
    match std::fs::metadata(&standard) {
        Ok(m) if m.is_dir() && std::os::unix::fs::MetadataExt::uid(&m) == uid => standard,
        _ => Some(std::env::temp_dir()).filter(|d| d.is_absolute()).unwrap_or_else(|| PathBuf::from("/tmp")),
    }
}

/// What a session service exits with when it isn't wanted (turned off in
/// its settings): olo-session doesn't start it again (until an upgrade
/// asks its services to start once more).
pub const SERVICE_NOT_WANTED: i32 = 75;

/// Closing the supervised Passwords window with SSH off returns it to
/// the launch listener. The session starts a fresh copy for that.
pub const PASSWORDS_DORMANT: i32 = 76;

/// Passwords' SSH agent's socket for this session (`SSH_AUTH_SOCK`): in
/// the runtime folder, one a display (an Agent Screen's Passwords has its
/// own).
pub fn ssh_agent_socket() -> std::path::PathBuf {
    let display: String = display_name().chars().filter(|c| c.is_ascii_alphanumeric() || *c == '-').collect();
    runtime_dir().join(format!("olo-ssh-agent-{}.sock", if display.is_empty() { "wayland-0".into() } else { display }))
}

/// The Linux desktop app's standard SSH socket. Selecting it for the
/// next login doesn't start 1Password or require it to be running now.
pub fn onepassword_agent_socket() -> Option<PathBuf> {
    std::env::var_os("HOME").map(PathBuf::from).filter(|p| p.is_absolute()).map(|p| p.join(".1password/agent.sock"))
}

/// This session's Wayland display by its name (`wayland-1`; empty if
/// none), for files and sockets kept per display: `WAYLAND_DISPLAY` may
/// name the socket by its full path instead.
/// Where state that's usually not there is said in the runtime folder
/// (an upgrade offered, a recording going, notifications waiting, what's
/// shared, AirPlay's plays): `$XDG_RUNTIME_DIR/olo-state/`, made as it's
/// asked for. A folder of its own, quiet: something waiting for one of
/// these to come watches its folder, and a watch of the runtime folder
/// itself wakes for every change in it (Token Manager's meters and the
/// supervisor's state several times a second: Deskbar woke 5 times a
/// second idle so, 2026-11-15).
pub fn state_runtime_dir() -> std::path::PathBuf {
    let dir = runtime_dir().join("olo-state");
    let _ = std::fs::create_dir_all(&dir);
    dir
}

pub fn display_name() -> String {
    let display = std::env::var("WAYLAND_DISPLAY").unwrap_or_default();
    display.rsplit('/').next().unwrap_or_default().to_owned()
}

/// Run a shell command line detached from us (own session, no stdin or
/// stdout; Olo's own programs keep our stderr, the journal).
/// Our own programs are found beside us first, as `find_program` finds
/// them: the login screen gives a session a bare PATH that needn't
/// include where Olo is installed (~/.local/bin).
pub fn spawn_detached(cmd: &str) -> std::io::Result<()> {
    spawn_detached_pid(cmd, &[]).map(drop)
}

/// `spawn_detached` for desktop entry `app_id`, in a scope of its own
/// (`scope`; not Olo's own programs). The shell runs a lone command in
/// its own place, so the scope holds the program.
pub fn spawn_detached_app(cmd: &str, app_id: &str) -> std::io::Result<()> {
    spawn_detached_app_with(cmd, app_id, &[])
}

/// [`spawn_detached_app`] with `env` set for it (`NEW_INSTANCE`).
pub fn spawn_detached_app_with(cmd: &str, app_id: &str, env: &[(&str, &str)]) -> std::io::Result<()> {
    experimental::check_enabled(experimental::is_otalk_id(app_id))?;
    let pid = spawn_detached_pid(cmd, env)?;
    if cmd.split_whitespace().next().is_some_and(|p| !scope::ours(p.as_ref())) {
        scope::place(pid, app_id);
    }
    Ok(())
}

/// Set for a program started as a copy of its own beside the one running
/// (Deskbar's ⌘-click): the kit's `instance::forward` hands nothing over
/// then, and clears it, so what the copy starts isn't one too.
pub const NEW_INSTANCE: &str = "OLO_NEW_INSTANCE";

/// Set for a login item, to the process ID of the session that starts it.
pub(crate) const LOGIN_ITEM: &str = "OLO_LOGIN_ITEM";

/// Whether the session started this program as a login item. The person
/// didn't ask for it now, so it has nobody to tell that it can't open.
/// (What a login item starts has the variable too, but another parent.)
pub fn started_at_login() -> bool {
    std::env::var(LOGIN_ITEM).is_ok_and(|session| session == std::os::unix::process::parent_id().to_string())
}

/// Wait for a launched child on a worker and return its pid to the launcher.
pub fn reap_child(mut child: std::process::Child) -> u32 {
    let pid = child.id();
    std::thread::spawn(move || child.wait());
    pid
}

fn spawn_detached_pid(cmd: &str, env: &[(&str, &str)]) -> std::io::Result<u32> {
    let mut c = std::process::Command::new("/bin/sh");
    detach(&mut c, cmd.split_whitespace().next().map(AsRef::as_ref));
    // Only shell commands look beside the launcher first. Desktop
    // entries keep the caller's PATH, including for a sign-in's browser.
    if let Some(dir) = std::env::current_exe().ok().and_then(|e| Some(e.parent()?.to_owned())) {
        let path = std::env::var_os("PATH").unwrap_or_default();
        if let Ok(path) = std::env::join_paths(std::iter::once(dir).chain(std::env::split_paths(&path))) {
            c.env("PATH", path);
        }
    }
    c.arg("-c").arg(cmd).envs(env.iter().copied()).spawn().map(reap_child)
}

/// Give shell commands and expanded desktop entries the same session
/// and log destination. Only an explicit request starts a copy.
fn detach(c: &mut std::process::Command, program: Option<&std::ffi::OsStr>) {
    use std::os::unix::process::CommandExt;
    c.env_remove(NEW_INSTANCE);
    locale::give(c);
    if let Some(program) = program {
        electron::on_screen(c, program);
        quirks::apply(c, program);
    }
    c.stdin(std::process::Stdio::null()).stdout(std::process::Stdio::null());
    // Olo's own programs log where we do (the session's journal); others'
    // chatter is theirs.
    if !program.is_some_and(scope::ours) {
        c.stderr(std::process::Stdio::null());
    }
    // SAFETY: setsid, sigemptyset and sigprocmask are async-signal-safe.
    // The set lives on the child's stack. On error we only capture errno.
    unsafe {
        c.pre_exec(|| {
            libc::setsid();
            // The login worker blocks signals for the session's wait loop.
            // A detached app needs to receive them, including SIGTERM.
            let mut empty: libc::sigset_t = std::mem::zeroed();
            if libc::sigemptyset(&mut empty) != 0 || libc::sigprocmask(libc::SIG_SETMASK, &empty, std::ptr::null_mut()) != 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
}

/// Olo's settings directory (`$XDG_CONFIG_HOME/olo`); apps keep their
/// preferences in `NAME.json` there.
pub fn config_dir() -> PathBuf {
    config_home().join("olo")
}

pub(crate) fn config_home() -> PathBuf {
    base_dir("XDG_CONFIG_HOME", ".config")
}

/// Where Olo's folders are when there's no absolute home folder (no
/// `$HOME`, or a relative one): under a file, where no folder can be
/// made, by root either (ENOTDIR). Settings there can't be read or
/// written, and never land in the folder a program started in or in the
/// account's real home.
const NO_HOME: &str = "/dev/null";

/// The folder the XDG variable `key` names if it's absolute, else
/// `default` in the home folder ([`user_home_from`]), else in [`NO_HOME`].
fn base_dir(key: &str, default: &str) -> PathBuf {
    user_home_from(|k| std::env::var_os(k), key, default).unwrap_or_else(|| Path::new(NO_HOME).join(default))
}

/// The person's home folder: `$HOME` if it's absolute; None if it's
/// unset, empty or relative. It never falls back to the password
/// database: a program started without HOME, such as a test kept out of
/// the real home, must not reach the account's home.
pub fn home_dir() -> Option<PathBuf> {
    home_from(|key| std::env::var_os(key))
}

/// [`home_dir`], with `$HOME` from the environment `var` gives.
fn home_from(var: impl Fn(&str) -> Option<std::ffi::OsString>) -> Option<PathBuf> {
    var("HOME").map(PathBuf::from).filter(|h| h.is_absolute())
}

/// The person's config folder: `$XDG_CONFIG_HOME` if it's absolute, else
/// `~/.config` in the home folder ([`home_dir`]); None if there's neither
/// (the XDG spec says a relative path is to be ignored).
pub fn user_config_home() -> Option<PathBuf> {
    user_home_from(|key| std::env::var_os(key), "XDG_CONFIG_HOME", ".config")
}

/// The person's cache folder: `$XDG_CACHE_HOME` if it's absolute, else
/// `~/.cache` in the home folder ([`home_dir`]); None if there's neither.
pub fn user_cache_home() -> Option<PathBuf> {
    user_home_from(|key| std::env::var_os(key), "XDG_CACHE_HOME", ".cache")
}

/// The person's data folder: `$XDG_DATA_HOME` if it's absolute, else
/// `~/.local/share` in the home folder ([`home_dir`]); None if there's
/// neither.
pub fn user_data_home() -> Option<PathBuf> {
    user_home_from(|key| std::env::var_os(key), "XDG_DATA_HOME", ".local/share")
}

/// The folder variable `key` names if it's absolute, else `default` in
/// the home folder ([`home_dir`]), in the environment `var` gives.
pub(crate) fn user_home_from(var: impl Fn(&str) -> Option<std::ffi::OsString>, key: &str, default: &str) -> Option<PathBuf> {
    var(key).map(PathBuf::from).filter(|p| p.is_absolute()).or_else(|| home_from(&var).map(|h| h.join(default)))
}

/// Write `bytes` to a file made for this write alone beside `path`, then
/// put it in `path`'s place. A file, link or FIFO already there under the
/// new file's name is never opened, and a failed write or rename removes
/// only the file made here. The new file keeps the permissions of a
/// regular file it replaces, as they are once its bytes are written
/// (made 0600 until then, so its bytes are never more widely readable
/// than the old file's). An error looking at what's there, other than
/// nothing being there, is returned.
pub fn replace_file(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    replace_file_with(path, bytes, || ())
}

/// [`replace_file`], with `after_write` run once the bytes are written,
/// before the old file's mode is looked at again (a test's way in).
fn replace_file_with(path: &Path, bytes: &[u8], after_write: impl FnOnce()) -> std::io::Result<()> {
    write_whole(path, bytes, after_write, rustix::fs::RenameFlags::empty())
}

/// [`replace_file`], where nothing is at `path` yet: what is there, or comes
/// before the new file does, stays and is an `AlreadyExists` error.
pub fn new_file(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    write_whole(path, bytes, || (), rustix::fs::RenameFlags::NOREPLACE)
}

/// Moves `from` to `to`, where nothing is yet (else `AlreadyExists`).
pub(crate) fn rename_new(from: &Path, to: &Path) -> std::io::Result<()> {
    use rustix::fs::{CWD, RenameFlags, renameat_with};
    Ok(renameat_with(CWD, from, CWD, to, RenameFlags::NOREPLACE)?)
}

/// Has the files at `a` and `b` change places, in one step.
pub(crate) fn exchange(a: &Path, b: &Path) -> std::io::Result<()> {
    use rustix::fs::{CWD, RenameFlags, renameat_with};
    Ok(renameat_with(CWD, a, CWD, b, RenameFlags::EXCHANGE)?)
}

/// A name nothing has in `path`'s folder, once `make` has put something
/// there (it says `AlreadyExists` where something is).
pub(crate) fn beside(path: &Path, mut make: impl FnMut(&Path) -> std::io::Result<()>) -> std::io::Result<PathBuf> {
    use std::{io::ErrorKind, sync::atomic};
    static NEXT: atomic::AtomicU32 = atomic::AtomicU32::new(0);
    for _ in 0..100 {
        let aside = path.with_file_name(format!(".olo-aside.{}.{}", std::process::id(), NEXT.fetch_add(1, atomic::Ordering::Relaxed)));
        match make(&aside) {
            Err(e) if e.kind() == ErrorKind::AlreadyExists => {}
            made => return made.map(|()| aside),
        }
    }
    Err(ErrorKind::AlreadyExists.into())
}

/// A file held open, whatever takes its name meanwhile.
pub(crate) struct Held(std::fs::File);

/// The file at `path` and the text in it. None: nothing is there, or no plain
/// text file. A link is none, wherever it leads, and nor is a FIFO, which
/// isn't waited for.
pub(crate) fn hold(path: &Path) -> std::io::Result<Option<(Held, String)>> {
    use std::os::unix::fs::OpenOptionsExt as _;
    let held = match std::fs::File::options().read(true).custom_flags(libc::O_PATH | libc::O_NOFOLLOW).open(path) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        held => Held(held?),
    };
    Ok(reference::read_text(&held.itself(), desktop_entry::LARGEST).map(|text| (held, text)))
}

impl Held {
    fn itself(&self) -> PathBuf {
        use std::os::fd::AsRawFd as _;
        PathBuf::from(format!("/proc/self/fd/{}", self.0.as_raw_fd()))
    }

    /// To change this file in place. One that has taken its name isn't
    /// touched, and has the name all along: no system call removes a name only
    /// while it is still a certain file's.
    pub(crate) fn to_write(&self) -> std::io::Result<std::fs::File> {
        std::fs::File::options().write(true).open(self.itself())
    }
}

/// Someone else's file stays at `aside`, because of `e`.
pub(crate) fn kept(aside: &Path, e: std::io::Error) -> std::io::Error {
    std::io::Error::other(format!("another program's file is kept as {}: {e}", aside.display()))
}

fn write_whole(path: &Path, bytes: &[u8], after_write: impl FnOnce(), rename: rustix::fs::RenameFlags) -> std::io::Result<()> {
    let (dir, name) = leaf(path)?;
    let dir = if dir.as_os_str().is_empty() {
        Path::new(".")
    } else {
        std::fs::create_dir_all(dir)?;
        dir
    };
    replace_in(&open_folder(dir)?, name, bytes, after_write, || Ok(()), rename)
}

/// The folder `path` is in and its name there, for a file to be replaced.
/// A path whose last part is empty, `.` or `..` (one that ends in `/`,
/// `/.` or `/..`) names a folder, whatever `Path` drops of it, and is
/// refused. The bytes are read as they are, so a name that isn't UTF-8
/// stays whole.
fn leaf(path: &Path) -> std::io::Result<(&Path, &std::ffi::OsStr)> {
    use std::os::unix::ffi::OsStrExt;
    let last = path.as_os_str().as_bytes().rsplit(|&b| b == b'/').next().unwrap_or_default();
    match (path.parent(), path.file_name()) {
        (Some(folder), Some(name)) if !matches!(last, b"" | b"." | b"..") => Ok((folder, name)),
        _ => Err(std::io::Error::new(std::io::ErrorKind::InvalidInput, "the path of a file to replace ends in a folder")),
    }
}

/// A handle on the folder `dir`, to write in it whatever its name comes
/// to name later. It is only a place to work from (`O_PATH`), so a folder
/// its owner may write in but not list (mode 0300) opens too.
fn open_folder(dir: &Path) -> std::io::Result<rustix::fd::OwnedFd> {
    use rustix::fs::{Mode, OFlags};
    Ok(rustix::fs::open(dir, OFlags::PATH | OFlags::DIRECTORY | OFlags::CLOEXEC, Mode::empty())?)
}

/// [`replace_file`] of `name` in the folder `folder` is a handle on: a new
/// file made beside it, then renamed over it, all through that handle.
/// `before_rename` runs once the new file is written, right before it is
/// renamed, as `rename` says: if either fails, the new file is removed and
/// nothing is replaced.
fn replace_in(
    folder: &rustix::fd::OwnedFd,
    name: &std::ffi::OsStr,
    bytes: &[u8],
    after_write: impl FnOnce(),
    before_rename: impl FnOnce() -> std::io::Result<()>,
    rename: rustix::fs::RenameFlags,
) -> std::io::Result<()> {
    use rustix::fs::{AtFlags, FileType, Mode, OFlags};
    use std::io::{ErrorKind, Write};
    use std::os::unix::fs::PermissionsExt;
    static NEXT: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
    // A regular file's permission bits (none: nothing there, or no
    // regular file).
    let mode_of = || match rustix::fs::statat(folder, name, AtFlags::SYMLINK_NOFOLLOW) {
        Ok(st) => Ok((FileType::from_raw_mode(st.st_mode) == FileType::RegularFile).then_some(st.st_mode & 0o777)),
        Err(rustix::io::Errno::NOENT) => Ok(None),
        Err(e) => Err(std::io::Error::from(e)),
    };
    let mode = mode_of()?;
    let (mut after_write, mut before_rename) = (Some(after_write), Some(before_rename));
    for _ in 0..100 {
        // Short, whatever the name's length (up to the 255 bytes a name may
        // have).
        let temporary = std::ffi::OsString::from(format!(".olo-new.{}.{}", std::process::id(), NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)));
        // (Never the file's own name: it would be written in place.)
        if temporary.as_os_str() == name {
            continue;
        }
        let flags = OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC;
        let made = Mode::from_raw_mode(if mode.is_some() { 0o600 } else { 0o666 });
        let mut file = match rustix::fs::openat(folder, temporary.as_os_str(), flags, made) {
            Ok(fd) => std::fs::File::from(fd),
            Err(rustix::io::Errno::EXIST) => continue,
            Err(e) => return Err(e.into()),
        };
        let written = file.write_all(bytes).and_then(|()| {
            if let Some(after_write) = after_write.take() {
                after_write();
            }
            // (Again: a file made private meanwhile stays so.)
            mode_of()?.or(mode).map_or(Ok(()), |m| file.set_permissions(std::fs::Permissions::from_mode(m)))
        });
        drop(file);
        let replaced = written.and_then(|()| before_rename.take().map_or(Ok(()), |check| check())).and_then(|()| Ok(rustix::fs::renameat_with(folder, temporary.as_os_str(), folder, name, rename)?));
        if replaced.is_err() {
            let _ = rustix::fs::unlinkat(folder, temporary.as_os_str(), AtFlags::empty());
        }
        return replaced;
    }
    Err(ErrorKind::AlreadyExists.into())
}

/// Where a list the person keeps was read ([`list_place`]): its full
/// path, and the deepest folder above that path that was there then, by
/// its device and inode, so another folder made under that one's name is
/// told apart from it.
#[derive(Clone, Debug)]
pub(crate) struct ListPlace {
    pub(crate) path: PathBuf,
    folder: PathBuf,
    id: (u64, u64),
}

impl ListPlace {
    /// Whether `list` is still where it was read: the same full path, in
    /// the same folder. Its link or a folder's above it naming another, or
    /// another folder in that one's place, is an error.
    pub(crate) fn check(&self, list: &Path) -> std::io::Result<()> {
        let (path, _) = place_of(list)?;
        if path != self.path || folder_id(&self.folder).ok() != Some(self.id) {
            return Err(link_moved());
        }
        Ok(())
    }
}

/// Where a list the person keeps is, in full: for a link, the file the
/// link names (a link to nothing is NotFound); else its name in the real
/// folder it is in ([`entry_place`]). A list read through a link, to it
/// or to a folder above it, is known by that folder, wherever the link
/// points later and whatever folder takes that one's name.
pub(crate) fn list_place(path: &Path) -> std::io::Result<ListPlace> {
    let (path, folder) = place_of(path)?;
    let id = folder_id(&folder)?;
    Ok(ListPlace { path, folder, id })
}

/// [`list_place`]'s full path, and the deepest folder above it that is
/// there.
fn place_of(path: &Path) -> std::io::Result<(PathBuf, PathBuf)> {
    match std::fs::symlink_metadata(path) {
        Ok(m) if m.file_type().is_symlink() => {
            let place = std::fs::canonicalize(path)?;
            let folder = place.parent().unwrap_or(Path::new("/")).to_owned();
            Ok((place, folder))
        }
        Ok(_) => in_real_folder(path),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => in_real_folder(path),
        Err(e) => Err(e),
    }
}

/// A folder's device and inode, itself and not what a link there names.
fn folder_id(folder: &Path) -> std::io::Result<(u64, u64)> {
    use std::os::unix::fs::MetadataExt;
    let m = std::fs::symlink_metadata(folder)?;
    Ok((m.dev(), m.ino()))
}

/// `path`'s name in the real folder it is in: the deepest folder above it
/// that is there, through every link, then the rest of the path as given.
pub(crate) fn entry_place(path: &Path) -> std::io::Result<PathBuf> {
    in_real_folder(path).map(|(place, _)| place)
}

/// [`entry_place`], and that deepest folder.
fn in_real_folder(path: &Path) -> std::io::Result<(PathBuf, PathBuf)> {
    let mut rest = Vec::new();
    let mut at = path;
    while let (Some(name), Some(parent)) = (at.file_name(), at.parent()) {
        rest.push(name);
        let folder = if parent.as_os_str().is_empty() { Path::new(".") } else { parent };
        match std::fs::canonicalize(folder) {
            Ok(folder) => {
                let mut place = folder.clone();
                place.extend(rest.iter().rev());
                return Ok((place, folder));
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => at = parent,
            Err(e) => return Err(e),
        }
    }
    Err(std::io::Error::new(std::io::ErrorKind::InvalidInput, "a list's path names no file"))
}

/// A list's link names another file than when the list was read.
pub(crate) fn link_moved() -> std::io::Error {
    std::io::Error::other("a list's link changed since it was read")
}

/// [`replace_file`] for a list the person keeps (their choices, their own
/// kinds), read at `place` ([`list_place`]): through a link, to the
/// regular file it names, so the link stays (a list kept in a dotfiles
/// folder), and in the folder it was read from. A list whose place has
/// changed since ([`ListPlace::check`]), or a link to what isn't a
/// regular file, is an error, and nothing is written.
///
/// The list's own folder is made if it isn't there (`olo/`, the first
/// time), opened, checked to be the one at its name, and written in
/// through that handle. The place and the folder are checked again once
/// the new text is written, right before it is published, and through a
/// link that a regular file is still there, so a folder moved meanwhile,
/// or a FIFO put in the file's place, gets nothing. What comes back is where the list now
/// is, bound to that folder, so taking the save back later finds a
/// folder put in that one's place.
pub(crate) fn replace_listed_file(path: &Path, bytes: &[u8], place: &ListPlace) -> std::io::Result<ListPlace> {
    replace_listed_file_with(path, bytes, place, || (), || Ok(()))
}

/// [`replace_listed_file`], published only if `check` passes right
/// before the list's place is checked the last time: if it fails, what
/// was there stays, and that's the error.
pub(crate) fn replace_listed_file_checked(path: &Path, bytes: &[u8], place: &ListPlace, check: impl FnOnce() -> std::io::Result<()>) -> std::io::Result<ListPlace> {
    replace_listed_file_with(path, bytes, place, || (), check)
}

/// [`replace_listed_file_checked`], with `after_write` run once the bytes
/// are written (a test's way in).
fn replace_listed_file_with(path: &Path, bytes: &[u8], place: &ListPlace, after_write: impl FnOnce(), check: impl FnOnce() -> std::io::Result<()>) -> std::io::Result<ListPlace> {
    use std::io::ErrorKind;
    place.check(path)?;
    let linked = std::fs::symlink_metadata(path).is_ok_and(|m| m.file_type().is_symlink());
    let no_file = || std::io::Error::new(ErrorKind::InvalidInput, "a list's link names no regular file");
    if linked && !std::fs::symlink_metadata(&place.path)?.is_file() {
        return Err(no_file());
    }
    let (parent, name) = leaf(&place.path)?;
    std::fs::create_dir_all(parent)?;
    let folder = open_folder(parent)?;
    let opened = rustix::fs::fstat(&folder)?;
    let id = (opened.st_dev, opened.st_ino);
    // Still where it was read, and the folder opened is the one there;
    // through a link, still a regular file there, so what was put in its
    // place meanwhile (a FIFO, a folder) isn't replaced.
    let still_there = || {
        place.check(path)?;
        if folder_id(parent).ok() != Some(id) {
            return Err(link_moved());
        }
        if linked && !rustix::fs::statat(&folder, name, rustix::fs::AtFlags::SYMLINK_NOFOLLOW).is_ok_and(|st| rustix::fs::FileType::from_raw_mode(st.st_mode) == rustix::fs::FileType::RegularFile) {
            return Err(no_file());
        }
        Ok(())
    };
    still_there()?;
    replace_in(&folder, name, bytes, after_write, || check().and_then(|()| still_there()), rustix::fs::RenameFlags::empty())?;
    Ok(ListPlace { path: place.path.clone(), folder: parent.to_owned(), id })
}

/// Holds the folder a list the person keeps was read in, at `place`
/// ([`list_place`]), so one program at a time reads and writes the
/// person's lists: an exclusive `flock` on the folder, let go when the
/// hold is dropped. A folder that isn't there yet (`olo/`, the first
/// time) is made a part at a time below the one that was there when the
/// list was read, and each part is opened without following a link, so
/// nothing is made or held through a link put there since. Two programs
/// that read the list before its folder was made hold the same folder.
/// The place is checked first, and again once the folder is held, with
/// the folder at its name the one held.
///
/// What comes back is where the list is, bound to the folder held, so
/// the list is read and written only there ([`ListPlace::check`],
/// [`replace_listed_file`]) and another folder renamed into that one's
/// place gets nothing. A folder that can't be opened to be held (mode
/// 0300) or a file system with no locks gives no lock, and the place is
/// bound to the folder all the same.
pub(crate) fn hold_list_folder(path: &Path, place: &ListPlace) -> std::io::Result<HeldFolder> {
    use rustix::fs::{FileType, FlockOperation, Mode, OFlags};
    place.check(path)?;
    let (parent, _) = leaf(&place.path)?;
    let below = parent.strip_prefix(&place.folder).map_err(|_| link_moved())?;
    let a_folder = |fd: &rustix::fd::OwnedFd, id: Option<(u64, u64)>| -> std::io::Result<(u64, u64)> {
        let st = rustix::fs::fstat(fd)?;
        if FileType::from_raw_mode(st.st_mode) != FileType::Directory || id.is_some_and(|id| id != (st.st_dev, st.st_ino)) {
            return Err(link_moved());
        }
        Ok((st.st_dev, st.st_ino))
    };
    let mut at = open_folder(&place.folder)?;
    let mut id = a_folder(&at, Some(place.id))?;
    for part in below.components() {
        let std::path::Component::Normal(name) = part else { return Err(link_moved()) };
        match rustix::fs::mkdirat(&at, name, Mode::from_raw_mode(0o777)) {
            Ok(()) | Err(rustix::io::Errno::EXIST) => {}
            Err(e) => return Err(e.into()),
        }
        at = rustix::fs::openat(&at, name, OFlags::PATH | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC, Mode::empty())?;
        id = a_folder(&at, None)?;
    }
    let lock = match rustix::fs::openat(&at, ".", OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC, Mode::empty()) {
        Ok(held) => loop {
            match rustix::fs::flock(&held, FlockOperation::LockExclusive) {
                Ok(()) => break Some(held),
                Err(rustix::io::Errno::INTR) => {}
                Err(rustix::io::Errno::NOLCK | rustix::io::Errno::OPNOTSUPP) => break None,
                Err(e) => return Err(e.into()),
            }
        },
        Err(rustix::io::Errno::ACCESS) => None,
        Err(e) => return Err(e.into()),
    };
    place.check(path)?;
    if folder_id(parent).ok() != Some(id) {
        return Err(link_moved());
    }
    Ok(HeldFolder { lock, place: ListPlace { path: place.path.clone(), folder: parent.to_owned(), id } })
}

/// A list's folder held ([`hold_list_folder`]).
pub(crate) struct HeldFolder {
    /// The hold (none: the folder can't be held), let go when dropped.
    pub(crate) lock: Option<rustix::fd::OwnedFd>,
    /// Where the list is, bound to the folder held.
    pub(crate) place: ListPlace,
}

/// Removes a list a save made (taking that save back), at `place`
/// ([`ListPlace::check`]), through a handle on its folder, and only when
/// that folder is the one the save wrote in: a folder put in its place
/// keeps its list. Nothing there is no error.
pub(crate) fn remove_listed_file(path: &Path, place: &ListPlace) -> std::io::Result<()> {
    use std::io::ErrorKind;
    place.check(path)?;
    let (parent, name) = leaf(&place.path)?;
    let folder = match open_folder(parent) {
        Ok(folder) => folder,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e),
    };
    let opened = rustix::fs::fstat(&folder)?;
    let id = (opened.st_dev, opened.st_ino);
    if (place.folder == parent && id != place.id) || folder_id(parent).ok() != Some(id) {
        return Err(link_moved());
    }
    match rustix::fs::unlinkat(&folder, name, rustix::fs::AtFlags::empty()) {
        Ok(()) | Err(rustix::io::Errno::NOENT) => Ok(()),
        Err(e) => Err(e.into()),
    }
}

/// Whether `a` and `b` are one file, through links and hard links alike
/// (no when either isn't there).
pub fn same_file(a: &Path, b: &Path) -> std::io::Result<bool> {
    use std::os::unix::fs::MetadataExt;
    let id = |p: &Path| match std::fs::metadata(p) {
        Ok(m) => Ok(Some((m.dev(), m.ino()))),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    };
    Ok(matches!((id(a)?, id(b)?), (Some(x), Some(y)) if x == y))
}

/// Olo Doctor's opt-in welcome for newly opened interactive Terminal shells.
pub fn terminal_welcome_path() -> PathBuf {
    config_dir().join("terminal-welcome")
}

/// Olo's cache directory (`$XDG_CACHE_HOME/olo`).
pub fn cache_dir() -> PathBuf {
    base_dir("XDG_CACHE_HOME", ".cache").join("olo")
}

/// Olo's data directory (`$XDG_DATA_HOME/olo`): what the person makes
/// with Olo's apps that isn't a document of theirs elsewhere (To-Do's
/// lists).
pub fn data_dir() -> PathBuf {
    base_dir("XDG_DATA_HOME", ".local/share").join("olo")
}

/// Olo's state directory (`$XDG_STATE_HOME/olo`): what programs
/// keep between runs that is neither a setting nor a cache (histories).
pub fn state_dir() -> PathBuf {
    base_dir("XDG_STATE_HOME", ".local/state").join("olo")
}

/// The variable naming the folder the screens keep their state in (a
/// browser's profile, a title, a history), in place of
/// `$XDG_STATE_HOME/olo/screens`: Olo Agent Armada gives each agent's run
/// and job its own, so two agents' screens of one name are two, while the
/// rest of `$XDG_STATE_HOME` (a harness's sign-in, its locks) is the
/// account's.
pub const SCREENS_STATE_ENV: &str = "OLO_SCREENS_STATE";

/// The `XDG_STATE_HOME` [`SCREENS_STATE_ENV`] was given with (unset: none
/// was set).
pub const SCREENS_STATE_FOR_ENV: &str = "OLO_SCREENS_STATE_FOR";

/// Where the screens keep their state: `$OLO_SCREENS_STATE` (an absolute
/// path) while `XDG_STATE_HOME` is still the one it was given with,
/// `state_dir()/screens` otherwise. A process given a state folder of its
/// own (a test's, a test desktop's) keeps its screens in that, as it
/// always did, never in its agent's. Every program that finds a screen's
/// state finds it here (and `olo-agent`'s, which doesn't link this crate,
/// by the same rule).
pub fn screens_state_dir() -> PathBuf {
    let given = std::env::var_os(SCREENS_STATE_ENV).map(PathBuf::from).filter(|p| p.is_absolute());
    let still = std::env::var_os("XDG_STATE_HOME") == std::env::var_os(SCREENS_STATE_FOR_ENV);
    given.filter(|_| still).unwrap_or_else(|| state_dir().join("screens"))
}

/// Where Agent Screens lists the sessions it started. A test desktop
/// shares Wayland's runtime with other desktops. Its screen registry
/// stays private until a child gets its own runtime, as Armada agents do.
pub fn screens_runtime_dir(runtime: &Path) -> PathBuf {
    let test =
        std::env::var_os("OLO_TEST_SCREENS_RUNTIME").map(PathBuf::from).filter(|p| p.is_absolute() && std::env::var_os("OLO_TEST_SCREENS_RUNTIME_FOR").as_deref().map(Path::new) == Some(runtime));
    legacy::runtime_file(test.as_deref().unwrap_or(runtime), "olo-screens")
}

/// The agent screen this process is on (`OLO_SCREEN`; None: the person's
/// own session, or a test's).
pub fn screen() -> Option<String> {
    std::env::var("OLO_SCREEN").ok().filter(|s| !s.is_empty() && !s.contains('/'))
}

/// Where a program keeps what belongs to the session it serves, not to
/// the person's programs wherever they show: a screen's own folder on an
/// agent screen (`screens_state_dir()/NAME`), the state directory
/// itself otherwise. An agent screen is the person's account and home,
/// so its services would otherwise write the person's own files: every
/// screen's notification centre kept its history in the person's, each
/// saving over the others' (2026-11-18).
pub fn session_state_dir() -> PathBuf {
    match screen() {
        Some(name) => screens_state_dir().join(name),
        None => state_dir(),
    }
}

/// An app's working file on the current Agent Screen. Only a process
/// without a screen may use its usual file. If the screen or one of
/// its folders is unusable, the app can keep working in memory.
pub fn screen_work_path(relative: impl AsRef<Path>) -> io::Result<Option<PathBuf>> {
    use std::os::unix::fs::MetadataExt;
    let Some(name) = std::env::var_os("OLO_SCREEN") else { return Ok(None) };
    let bytes = name.as_encoded_bytes();
    let relative = relative.as_ref();
    if bytes.len() > 40
        || !bytes.first().is_some_and(u8::is_ascii_alphanumeric)
        || !bytes.iter().all(|b| b.is_ascii_alphanumeric() || matches!(*b, b'-' | b'_'))
        || relative.components().any(|c| !matches!(c, std::path::Component::Normal(_)))
    {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    let mut path = screens_state_dir();
    if name == "olo" && (path.join(&name) == state_dir() || path.join(&name) == config_dir()) {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    let mut parts = std::iter::once(name.as_os_str()).chain(relative.iter()).peekable();
    while let Some(part) = parts.next() {
        path.push(part);
        match std::fs::symlink_metadata(&path) {
            Ok(m) if m.is_dir() || (parts.peek().is_none() && m.is_file() && m.nlink() == 1) => {}
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(e),
            Ok(_) => return Err(io::ErrorKind::InvalidData.into()),
        }
    }
    Ok(Some(path))
}

/// A nameless file on disk to gather bytes in rather than memory (not in
/// /tmp, which is memory too): in `cache_dir()/scratch`, gone once closed.
pub fn scratch_file() -> std::io::Result<std::fs::File> {
    use std::os::unix::fs::OpenOptionsExt;
    let dir = cache_dir().join("scratch");
    std::fs::create_dir_all(&dir)?;
    std::fs::OpenOptions::new().read(true).write(true).custom_flags(libc::O_TMPFILE).mode(0o600).open(&dir)
}

/// A path for display, with the home folder shortened to `~`.
pub fn display_path(p: &Path) -> String {
    let Some(home) = std::env::var_os("HOME").map(PathBuf::from) else { return p.display().to_string() };
    match p.strip_prefix(&home) {
        Ok(rest) if rest.as_os_str().is_empty() => "~".into(),
        Ok(rest) => format!("~/{}", rest.display()),
        Err(_) => p.display().to_string(),
    }
}

/// A user folder from `user-dirs.dirs` (`"PICTURES"`, `"DESKTOP"`, ...), if
/// it is set and exists; otherwise None (callers fall back to home).
pub fn user_dir(name: &str) -> Option<PathBuf> {
    let home = home_dir()?;
    user_dir_in(name, &home, &config_home())
}

/// [`user_dir`] for the home folder `home` whose settings are in
/// `config`.
pub fn user_dir_in(name: &str, home: &Path, config: &Path) -> Option<PathBuf> {
    const USER_DIRS_LIMIT: u64 = 128 * 1024;
    let text = reference::read_text(&config.join("user-dirs.dirs"), USER_DIRS_LIMIT)?;
    parse_user_dir(&text, name, home).filter(|d| d.is_dir())
}

fn parse_user_dir(text: &str, name: &str, home: &Path) -> Option<PathBuf> {
    let key = format!("XDG_{name}_DIR=");
    let value = text.lines().map(str::trim).find_map(|l| l.strip_prefix(key.as_str()))?;
    let value = value.trim().trim_matches('"');
    let dir = match value.strip_prefix("$HOME") {
        Some(rest) => home.join(rest.trim_start_matches('/')),
        None => PathBuf::from(value),
    };
    // "$HOME/" alone means the folder is disabled.
    (dir != home && dir.is_absolute()).then_some(dir)
}

/// Put `op` beside `olo-op` in `dir` (a link to it: Olo's stand-in
/// for 1Password's command-line tool), or take it away. An `op` there
/// that isn't ours (1Password's own, say) is left alone.
pub fn link_op(dir: &std::path::Path, on: bool) -> std::io::Result<()> {
    let link = dir.join("op");
    let target = std::fs::read_link(&link).ok();
    // Ours, or ours from before the rename (`tabula-op`, then made new).
    let old = target.as_ref().is_some_and(|t| t.file_name().is_some_and(|n| n == "tabula-op"));
    let ours = old || target.as_ref().is_some_and(|t| t.file_name().is_some_and(|n| n == "olo-op"));
    let there = std::fs::symlink_metadata(&link).is_ok();
    if there && !ours {
        return Ok(());
    }
    if on && (!there || old) && dir.join("olo-op").is_file() {
        let tmp = dir.join(".op.link");
        let _ = std::fs::remove_file(&tmp);
        std::os::unix::fs::symlink("olo-op", &tmp)?;
        std::fs::rename(&tmp, &link)?;
    } else if !on && ours {
        std::fs::remove_file(&link)?;
    }
    Ok(())
}

/// [`link_op`] in the directory our own programs run from (not a build
/// directory, `target/debug`), on a thread.
pub fn link_op_here(on: bool) {
    let Some(dir) = std::env::current_exe().ok().and_then(|e| Some(e.parent()?.to_owned())) else { return };
    if dir.parent().and_then(|p| p.file_name()).is_some_and(|n| n == "target") {
        return;
    }
    // Workers may start out of order when the user switches back.
    // Read the latest choice after the previous link change finishes.
    use std::sync::atomic::{AtomicBool, Ordering};
    static REQUESTED: AtomicBool = AtomicBool::new(false);
    static ONE_AT_A_TIME: olo_sync::Mutex<()> = olo_sync::Mutex::new(());
    REQUESTED.store(on, Ordering::Release);
    std::thread::spawn(move || {
        let _guard = ONE_AT_A_TIME.lock().unwrap();
        let _ = link_op(&dir, REQUESTED.load(Ordering::Acquire));
    });
}

#[cfg(test)]
mod op_link_tests {
    #[test]
    fn links_only_ours() {
        let scratch = crate::test_dir::new("op-link-");
        let dir = scratch.path();
        std::fs::write(dir.join("olo-op"), "").unwrap();
        super::link_op(dir, true).unwrap();
        assert_eq!(std::fs::read_link(dir.join("op")).unwrap(), std::path::Path::new("olo-op"));
        super::link_op(dir, false).unwrap();
        assert!(std::fs::symlink_metadata(dir.join("op")).is_err());
        // One from before the rename is ours: made new, or taken away.
        std::os::unix::fs::symlink("tabula-op", dir.join("op")).unwrap();
        super::link_op(dir, true).unwrap();
        assert_eq!(std::fs::read_link(dir.join("op")).unwrap(), std::path::Path::new("olo-op"));
        let _ = std::fs::remove_file(dir.join("op"));
        std::os::unix::fs::symlink("tabula-op", dir.join("op")).unwrap();
        super::link_op(dir, false).unwrap();
        assert!(std::fs::symlink_metadata(dir.join("op")).is_err());
        // Someone else's op stays, on or off.
        std::fs::write(dir.join("op"), "theirs").unwrap();
        super::link_op(dir, true).unwrap();
        super::link_op(dir, false).unwrap();
        assert_eq!(std::fs::read_to_string(dir.join("op")).unwrap(), "theirs");
    }
}

// The shell launch test makes its pipe writer inheritable while it spawns.
#[cfg(test)]
static TEST_CHILD_SPAWN: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// Run `run` for each of `cases` in a child of this test with a home,
/// config, data and temporary folder of its own under a private root
/// (its working folder), spawned under `TEST_CHILD_SPAWN` so it inherits
/// no other test's pipe.
#[cfg(test)]
pub(crate) fn in_private_config(cases: &[&str], run: impl FnOnce(&str, &Path)) {
    in_private_config_with(cases, |_, root| root.join("config"), run);
}

#[cfg(test)]
pub(crate) fn in_private_config_with(cases: &[&str], config: impl Fn(&str, &Path) -> PathBuf, run: impl FnOnce(&str, &Path)) {
    in_environment(cases, |case, root| config_env(root, config(case, root)), run);
}

/// Run `run` in a child of this test for each of `cases`, with only the
/// variables `env` gives it and a temporary folder, in a folder of its
/// own (its working folder). Every case runs, and the test fails naming
/// each case that failed.
#[cfg(test)]
pub(crate) fn in_environment(cases: &[&str], env: impl Fn(&str, &Path) -> Vec<(&'static str, std::ffi::OsString)>, run: impl FnOnce(&str, &Path)) {
    use std::ffi::OsString;
    const CASE: &str = "OLO_TEST_XDG_ENVIRONMENT";
    const SCRATCH: &str = "xdg-env-";
    // A case's whole environment: its name, its temporary folder and
    // what `env` gives.
    let given = |case: &str, root: &Path| {
        let mut vars: std::collections::BTreeMap<OsString, OsString> = [(CASE.into(), case.into()), ("TMPDIR".into(), root.into())].into_iter().collect();
        vars.extend(env(case, root).into_iter().map(|(k, v)| (OsString::from(k), v)));
        vars
    };
    if let Some(case) = std::env::var_os(CASE) {
        // A case runs only in the folder and environment its parent gave
        // it: the variable inherited by a test run elsewhere stops here,
        // before anything is touched.
        let root = std::env::current_dir().unwrap();
        let case = case.to_str().and_then(|c| cases.iter().find(|k| **k == c)).copied();
        let scratch = root.file_name().and_then(|n| n.to_str()).is_some_and(|n| n.starts_with(SCRATCH));
        let ours = case.is_some_and(|case| scratch && std::env::vars_os().collect::<std::collections::BTreeMap<_, _>>() == given(case, &root));
        assert!(ours, "{case:?}: not in the folder and environment this test gives a case");
        run(case.unwrap(), &root);
        return;
    }
    let mut failed = Vec::new();
    for case in cases {
        let scratch = crate::test_dir::new(SCRATCH);
        let root = &scratch.path().canonicalize().unwrap();
        let mut command = std::process::Command::new(std::env::current_exe().unwrap());
        command.args(["--exact", std::thread::current().name().unwrap(), "--nocapture"]).current_dir(root).env_clear().envs(given(case, root));
        let mut child = {
            let _spawning = TEST_CHILD_SPAWN.lock().unwrap();
            command.spawn().unwrap()
        };
        // Told when the child has ended, without reaping it: only `child`
        // reaps it, so killing it can't reach another process given its id.
        let pid = child.id();
        let (sent, ended) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let waited = loop {
                // SAFETY: waitid writes only into `info`, this thread's own.
                let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
                // SAFETY: as above; WNOWAIT leaves the child to be reaped.
                if unsafe { libc::waitid(libc::P_PID, pid, &mut info, libc::WEXITED | libc::WNOWAIT) } == 0 {
                    break Ok(());
                }
                let error = std::io::Error::last_os_error();
                if error.kind() != std::io::ErrorKind::Interrupted {
                    break Err(error);
                }
            };
            let _ = sent.send(waited);
        });
        // A hang guard only: a case waits on nothing. The child is waited
        // for unkilled only once waitid has said it ended.
        let why = match ended.recv_timeout(std::time::Duration::from_secs(75)) {
            Ok(Ok(())) => {
                let status = child.wait().unwrap();
                if !status.success() {
                    failed.push(format!("{case}: {status}"));
                }
                continue;
            }
            Ok(Err(error)) => format!("waitid: {error}"),
            Err(_) => "did not return".to_owned(),
        };
        let _ = child.kill();
        let _ = child.wait();
        failed.push(format!("{case}: {why}"));
    }
    assert!(failed.is_empty(), "{failed:?}");
}

/// What a case of [`in_environment`] needs for a home, config and data
/// folder of its own under `root`.
#[cfg(test)]
pub(crate) fn private_env(root: &Path) -> Vec<(&'static str, std::ffi::OsString)> {
    config_env(root, root.join("config"))
}

#[cfg(test)]
fn config_env(root: &Path, config: PathBuf) -> Vec<(&'static str, std::ffi::OsString)> {
    vec![("HOME", root.join("home").into()), ("XDG_CONFIG_HOME", config.into()), ("OLO_DATA", root.join("data").into())]
}

/// Put `bytes` in `path`'s place as a new file with the old one's
/// modification time, as a sync tool or an editor that keeps times does.
#[cfg(test)]
pub(crate) fn replace_keeping_time(path: &Path, bytes: &[u8]) {
    let when = std::fs::metadata(path).unwrap().modified().unwrap();
    let new = path.with_extension("replacement");
    std::fs::write(&new, bytes).unwrap();
    std::fs::File::options().write(true).open(&new).unwrap().set_modified(when).unwrap();
    std::fs::rename(&new, path).unwrap();
}

#[cfg(test)]
mod user_dir_tests {
    use super::*;

    #[test]
    fn screen_work_never_follows_an_alias_to_personal_state() {
        crate::in_environment(
            &["screen", "other home", "invalid", "alias", "link", "blocked"],
            |case, root| {
                let mut env = private_env(root);
                let name = match case {
                    "invalid" => "../terminal",
                    "alias" => "olo",
                    _ => "study",
                };
                env.push(("OLO_SCREEN", name.into()));
                env.push((SCREENS_STATE_ENV, root.join(if case == "alias" { "home/.local/state" } else { "screens" }).into()));
                if case == "other home" {
                    env.push(("XDG_STATE_HOME", root.join("other").into()));
                }
                env
            },
            |case, root| {
                let personal = state_dir().join("terminal");
                std::fs::create_dir_all(&personal).unwrap();
                let screen = root.join("screens/study");
                std::fs::create_dir_all(&screen).unwrap();
                match case {
                    "link" => std::os::unix::fs::symlink(&personal, screen.join("terminal")).unwrap(),
                    "blocked" => std::fs::write(screen.join("terminal"), "unrelated").unwrap(),
                    _ => {}
                }
                let file = screen_work_path("terminal/windows.json");
                match case {
                    "screen" => assert_eq!(file.unwrap(), Some(screen.join("terminal/windows.json"))),
                    "other home" => assert_eq!(file.unwrap(), Some(root.join("other/olo/screens/study/terminal/windows.json"))),
                    _ => assert!(file.is_err()),
                }
            },
        );
    }

    /// A program we start finds ours first. Its PATH comes back through a pipe its shell is
    /// handed, read to its end, which comes as the shell ends, having written or not: a
    /// shell slow to start is waited for however long it takes, and one that ends without
    /// writing fails the test at once. (Read from a file 100 times 20 ms apart, it failed
    /// on a shell not yet run after 2 s, the host at load 120: 2026-12-10.)
    #[test]
    fn launches_find_our_programs_first() {
        use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
        let mut ends = [0; 2];
        // SAFETY: two descriptors written into `ends`, each owned once, below.
        assert_eq!(unsafe { libc::pipe2(ends.as_mut_ptr(), libc::O_CLOEXEC) }, 0, "{}", std::io::Error::last_os_error());
        // SAFETY: the pipe's two ends, just made, owned by nothing else.
        let (read, write) = unsafe { (OwnedFd::from_raw_fd(ends[0]), OwnedFd::from_raw_fd(ends[1])) };
        let spawning = TEST_CHILD_SPAWN.lock().unwrap();
        // Keep the writing end open across exec for this shell.
        // SAFETY: a descriptor of ours, open.
        assert_eq!(unsafe { libc::fcntl(write.as_raw_fd(), libc::F_SETFD, 0) }, 0, "{}", std::io::Error::last_os_error());
        spawn_detached(&format!("printf %s \"$PATH\" > /dev/fd/{}", write.as_raw_fd())).unwrap();
        drop(write);
        drop(spawning);
        let mut path = String::new();
        std::io::Read::read_to_string(&mut std::fs::File::from(read), &mut path).unwrap();
        let ours = std::env::current_exe().unwrap().parent().unwrap().to_owned();
        assert_eq!(std::env::split_paths(&path).next(), Some(ours));
    }

    #[test]
    fn parses_user_dirs() {
        let text = "# comment\nXDG_DESKTOP_DIR=\"$HOME/Desktop\"\nXDG_PICTURES_DIR=\"$HOME/Pictures\"\nXDG_MUSIC_DIR=\"$HOME/\"\nXDG_VIDEOS_DIR=\"/srv/videos\"\n";
        let home = Path::new("/home/x");
        assert_eq!(parse_user_dir(text, "PICTURES", home), Some(PathBuf::from("/home/x/Pictures")));
        assert_eq!(parse_user_dir(text, "MUSIC", home), None);
        assert_eq!(parse_user_dir(text, "VIDEOS", home), Some(PathBuf::from("/srv/videos")));
        assert_eq!(parse_user_dir(text, "TEMPLATES", home), None);
    }
}

#[cfg(test)]
mod config_read_tests {
    use super::*;
    use std::{
        ffi::CString,
        fs,
        os::unix::{fs::symlink, net::UnixListener},
    };

    fn fifo(path: &Path) {
        let name = CString::new(path.as_os_str().as_encoded_bytes()).unwrap();
        // SAFETY: The name is NUL-terminated and points inside the test's private directory.
        assert_eq!(unsafe { libc::mkfifo(name.as_ptr(), 0o600) }, 0);
    }

    /// MIME types, globs, broader kinds and icons come from the data
    /// folders the XDG variables name: an absolute `XDG_DATA_HOME`, the
    /// absolute entries of `XDG_DATA_DIRS`, and the spec's folders when it
    /// is empty.
    #[test]
    fn types_and_icons_come_from_the_xdg_data_folders() {
        const KIND: &str = "application/x-olo-fixture-data";
        crate::in_environment(
            &["data home", "relative entry", "empty"],
            |case, root| {
                let mut env = crate::private_env(root);
                env.push(match case {
                    "data home" => ("XDG_DATA_HOME", root.join("share").into()),
                    "relative entry" => ("XDG_DATA_DIRS", "share".into()),
                    _ => ("XDG_DATA_DIRS", "".into()),
                });
                env
            },
            |case, root| {
                let share = root.join("share");
                fs::create_dir_all(share.join("mime")).unwrap();
                fs::write(share.join("mime/globs2"), format!("50:{KIND}:*.olo-fixture-data\n")).unwrap();
                fs::write(share.join("mime/types"), format!("{KIND}\n")).unwrap();
                fs::write(share.join("mime/subclasses"), format!("{KIND} text/plain\n")).unwrap();
                let icons = share.join("icons/hicolor/scalable/apps");
                fs::create_dir_all(&icons).unwrap();
                fs::write(icons.join("olo-fixture-data.svg"), r#"<svg xmlns="http://www.w3.org/2000/svg" width="8" height="8"/>"#).unwrap();
                let seen = [
                    mime::known().iter().any(|t| t == KIND),
                    mime::from_name("x.olo-fixture-data").as_deref() == Some(KIND),
                    mime::broader_of(KIND).iter().any(|t| t == "text/plain"),
                    find_icon_in("classic", "olo-fixture-data", 32).is_some(),
                ];
                match case {
                    "data home" => assert_eq!(seen, [true; 4], "{case}: types, globs, broader kinds, icons"),
                    "relative entry" => assert_eq!(seen, [false; 4], "{case}: types, globs, broader kinds, icons"),
                    _ => {
                        if let Some(first) = fs::read_to_string("/usr/share/mime/types").ok().and_then(|t| t.lines().next().map(str::to_owned)) {
                            assert!(mime::known().contains(&first), "{case}: {first} is unknown");
                        }
                    }
                }
            },
        );
    }

    /// With no absolute home folder in the environment (none, or a relative
    /// one) and XDG variables that aren't absolute, the person has no
    /// folders of their own and Olo's can't be made, never under the
    /// folder a program started in.
    #[test]
    fn folders_never_fall_back_to_the_working_folder() {
        crate::in_environment(
            &["no home", "relative home", "relative variables"],
            |case, _| match case {
                "no home" => Vec::new(),
                "relative home" => vec![("HOME", "home".into())],
                _ => ["XDG_CONFIG_HOME", "XDG_DATA_HOME", "XDG_CACHE_HOME", "XDG_STATE_HOME"].into_iter().map(|k| (k, "rel".into())).chain([("HOME", "".into())]).collect(),
            },
            |case, root| {
                let mut folders = vec![config_dir(), data_dir(), cache_dir(), state_dir(), open::choices_file(), mime::own_kinds_file()];
                folders.extend(xdg_data_dirs());
                folders.extend(cursors::icon_dirs());
                let wrong: Vec<_> = folders.iter().filter(|f| !f.is_absolute() || f.starts_with(root)).collect();
                let own = [home_dir(), user_config_home(), user_data_home(), user_cache_home()];
                let made: Vec<_> = [config_dir(), data_dir(), cache_dir(), state_dir()].into_iter().filter(|f| fs::create_dir_all(f).is_ok()).collect();
                assert!(wrong.is_empty() && own.iter().all(Option::is_none) && made.is_empty(), "{case}: {wrong:?}, {own:?}, made {made:?}");
            },
        );
    }

    /// The runtime folder is absolute whatever `XDG_RUNTIME_DIR` and
    /// `TMPDIR` say: the standard one when it's there, else the temporary
    /// folder if that is absolute, else /tmp.
    #[test]
    fn the_runtime_folder_is_always_absolute() {
        let cases = ["relative variable", "empty variable, relative temporary folder", "empty temporary folder", "standard folder"];
        crate::in_environment(
            &cases,
            |case, _| {
                let runtime = if case.starts_with("empty variable") { "" } else { "run" };
                let temp = match case {
                    "empty variable, relative temporary folder" => Some("tmp"),
                    "empty temporary folder" => Some(""),
                    _ => None,
                };
                [("XDG_RUNTIME_DIR", runtime)].into_iter().chain(temp.map(|t| ("TMPDIR", t))).map(|(k, v)| (k, v.into())).collect()
            },
            |case, root| {
                let users = root.join("users");
                // SAFETY: getuid can't fail.
                let mine = users.join(unsafe { libc::getuid() }.to_string());
                let expected = match case {
                    "relative variable" => root.to_owned(),
                    "standard folder" => {
                        fs::create_dir_all(&mine).unwrap();
                        mine
                    }
                    _ => PathBuf::from("/tmp"),
                };
                assert_eq!(runtime_dir_under(&users), expected, "{case}");
            },
        );
    }

    /// An icon's drawing put in place with the old one's length and time
    /// changes the stamp of Olo's icons, so it is drawn again.
    #[test]
    fn an_icon_replaced_with_its_time_kept_is_drawn_again() {
        crate::in_private_config(&["replaced"], |_, root| {
            let path = root.join("data/icons/svg/olo-fixture-stamp.svg");
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            let drawing = |fill: &str| format!(r#"<svg xmlns="http://www.w3.org/2000/svg" width="8" height="8"><rect width="8" height="8" fill="{fill}"/></svg>"#);
            fs::write(&path, drawing("red")).unwrap();
            let before = own_icons_stamp("classic", ["olo-fixture-stamp"].into_iter());
            crate::replace_keeping_time(&path, drawing("tan").as_bytes());
            assert_ne!(own_icons_stamp("classic", ["olo-fixture-stamp"].into_iter()), before);
        });
    }

    /// A path that ends in `/` or `/.` names a folder: a file of that name
    /// is left as it is, and nothing is made beside it.
    #[test]
    fn a_file_is_replaced_only_at_its_own_name() {
        let scratch = crate::test_dir::new("replace-name-");
        let list = scratch.path().join("list");
        fs::write(&list, "old").unwrap();
        let mut wrong = Vec::new();
        for end in ["/", "/."] {
            let mut path = list.clone().into_os_string();
            path.push(end);
            let replaced = replace_file(Path::new(&path), b"new");
            let names: Vec<_> = fs::read_dir(scratch.path()).unwrap().map(|e| e.unwrap().file_name()).collect();
            if replaced.is_ok() || fs::read(&list).unwrap() != b"old" || names != ["list"] {
                wrong.push(format!("{end:?}: {replaced:?}, now {:?}, beside it {names:?}", fs::read_to_string(&list)));
            }
        }
        assert!(wrong.is_empty(), "{wrong:?}");
    }

    /// A list whose folder is moved, and another made under its name, while
    /// its new text is written is published in neither, and what was
    /// written is taken away.
    #[test]
    fn a_list_moved_while_it_is_written_is_not_published() {
        let scratch = crate::test_dir::new("list-moved-");
        let (olo, old) = (scratch.path().join("config/olo"), scratch.path().join("config/old"));
        fs::create_dir_all(&olo).unwrap();
        let list = olo.join("default-apps.list");
        fs::write(&list, "old").unwrap();
        let place = list_place(&list).unwrap();
        let written = replace_listed_file_with(
            &list,
            b"new",
            &place,
            || {
                fs::rename(&olo, &old).unwrap();
                fs::create_dir(&olo).unwrap();
            },
            || Ok(()),
        );
        let names = |dir: &Path| fs::read_dir(dir).unwrap().map(|e| e.unwrap().file_name().into_string().unwrap()).collect::<Vec<_>>();
        let (in_old, in_new) = (names(&old), names(&olo));
        let kept = fs::read_to_string(old.join("default-apps.list")).unwrap();
        assert!(written.is_err() && kept == "old" && in_old == ["default-apps.list"] && in_new.is_empty(), "{written:?}: old holds {in_old:?} ({kept:?}), the new folder {in_new:?}");
    }

    /// Two programs that read the person's choices before their folder
    /// was made both hold the one real folder made for it, so the second
    /// waits for the first. A link put in that folder's place since is
    /// refused, and what it names isn't held.
    #[test]
    fn lists_read_before_their_folder_was_made_are_held_in_one_folder() {
        use std::os::fd::AsFd as _;
        crate::in_private_config(&["two first saves", "a link put there"], |case, root| {
            let choices = crate::open::choices_file();
            let olo = choices.parent().unwrap().to_owned();
            if case == "a link put there" {
                fs::create_dir_all(olo.parent().unwrap()).unwrap();
            }
            let (first, second) = (list_place(&choices).unwrap(), list_place(&choices).unwrap());
            let held = |folder: &Path| {
                let folder = fs::File::open(folder).unwrap();
                rustix::fs::flock(folder.as_fd(), rustix::fs::FlockOperation::NonBlockingLockExclusive).is_err()
            };
            if case == "a link put there" {
                let away = root.join("away");
                fs::create_dir(&away).unwrap();
                std::os::unix::fs::symlink(&away, &olo).unwrap();
                let hold = hold_list_folder(&choices, &first);
                assert!(hold.is_err() && !held(&away), "{:?}", hold.map(|h| h.lock.is_some()));
                return;
            }
            let hold = hold_list_folder(&choices, &first).unwrap();
            assert!(fs::symlink_metadata(&olo).unwrap().is_dir() && hold.lock.is_some() && held(&olo), "the first holds the folder made for it");
            drop(hold);
            let hold = hold_list_folder(&choices, &second).unwrap();
            assert!(hold.lock.is_some() && held(&olo), "the second holds that same folder");
        });
    }

    /// A file named as the first temporary of a fresh process
    /// (`.olo-new.PID.0`) is written beside its name and then put in
    /// place, so nothing is at its name until it is whole. The temporary
    /// was the file itself, its bytes there while they were written.
    #[test]
    fn a_file_named_as_a_temporary_is_put_in_place_whole() {
        crate::in_private_config(&["fresh process"], |_, root| {
            let path = root.join(format!(".olo-new.{}.0", std::process::id()));
            replace_file_with(&path, b"whole", || assert!(fs::symlink_metadata(&path).is_err(), "the file was at its name while it was written")).unwrap();
            assert_eq!(fs::read(&path).unwrap(), b"whole");
        });
    }

    /// A file made private while its replacement is written stays private
    /// (the person's lists of choices and kinds).
    #[test]
    fn a_file_made_private_while_replaced_stays_so() {
        use std::os::unix::fs::PermissionsExt;
        let scratch = crate::test_dir::new("replace-mode-");
        let path = scratch.path().join("default-apps.list");
        fs::write(&path, "old").unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
        replace_file_with(&path, b"new", || fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap()).unwrap();
        let mode = fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!((fs::read_to_string(&path).unwrap().as_str(), format!("{mode:o}")), ("new", "600".to_owned()));
    }

    #[test]
    fn data_dirs_skip_a_fifo_build_marker_even_with_an_override() {
        in_private_config(&["FIFO build-dir"], |_, root| {
            let installed = root.join("home/.local/share/olo");
            let override_data = root.join("data");
            fs::create_dir_all(&installed).unwrap();
            fs::create_dir_all(override_data.join("words")).unwrap();
            fs::write(override_data.join("words/fr.txt"), "Save\nEnregistrer\n").unwrap();
            fifo(&installed.join("build-dir"));
            let dirs = data_dirs();
            assert_eq!(dirs.first(), Some(&override_data));
            assert!(dirs.contains(&installed));
        });
    }

    #[test]
    fn user_dirs_skip_a_fifo_or_socket_config() {
        in_private_config(&["nonregular user-dirs.dirs"], |_, root| {
            let path = root.join("config/user-dirs.dirs");
            fs::create_dir_all(root.join("config")).unwrap();
            fifo(&path);
            assert_eq!(user_dir("DOWNLOAD"), None);
            fs::remove_file(&path).unwrap();
            let _socket = UnixListener::bind("config/user-dirs.dirs").unwrap();
            assert!(reference::read_text(&path, 128 * 1024).is_none());
            assert_eq!(user_dir("DOWNLOAD"), None);
        });
    }

    #[test]
    fn data_dirs_follow_a_regular_build_marker_and_skip_an_oversized_one() {
        in_private_config(&["symlinked build-dir", "oversized build-dir"], |case, root| {
            let installed = root.join("home/.local/share/olo");
            let tree_data = root.join("project/data");
            let build = root.join("project/target/release");
            fs::create_dir_all(&installed).unwrap();
            fs::create_dir_all(&tree_data).unwrap();
            let oversized = case == "oversized build-dir";
            let mut marker = format!("{}\n", build.display());
            if oversized {
                marker.push_str(&" ".repeat(16 * 1024 + 1 - marker.len()));
            }
            fs::write(installed.join("build-location"), marker).unwrap();
            symlink("build-location", installed.join("build-dir")).unwrap();
            let dirs = data_dirs();
            assert!(dirs.contains(&installed));
            assert_eq!(dirs.contains(&tree_data), !oversized);
        });
    }

    #[test]
    fn user_dirs_follow_regular_config_symlinks_and_skip_oversized_input() {
        in_private_config(&["user-dirs.dirs limits"], |_, root| {
            let downloads = root.join("home/My Downloads");
            let config = root.join("config");
            let source = config.join("folders");
            fs::create_dir_all(&downloads).unwrap();
            fs::create_dir_all(&config).unwrap();
            let mut text = "XDG_DOWNLOAD_DIR=\"$HOME/My Downloads\"\nXDG_MUSIC_DIR=\"$HOME/\"\nXDG_PICTURES_DIR=\"$HOME/Missing\"\n".to_owned();
            fs::write(&source, &text).unwrap();
            symlink("folders", config.join("user-dirs.dirs")).unwrap();
            assert_eq!(user_dir("DOWNLOAD"), Some(downloads));
            assert_eq!(user_dir("MUSIC"), None);
            assert_eq!(user_dir("PICTURES"), None);

            text.push('#');
            text.push_str(&" ".repeat(128 * 1024 + 1 - text.len()));
            fs::write(source, text).unwrap();
            assert_eq!(user_dir("DOWNLOAD"), None);
        });
    }
}
