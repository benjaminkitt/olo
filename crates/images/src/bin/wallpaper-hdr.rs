//! The wallpaper pack's HDR versions: a gain map beside each picture
//! (`olo_images::gain`), made from the picture itself.
//!
//!   wallpaper-hdr [DIR] [--preview OUT]
//!
//! DIR is the pack (`data/wallpapers` unless given): every picture in its
//! `4k/` and `ultrawide/` (WebP, PNG or JPEG; not the tiles) gets
//! `NAME.gain.png` beside it, made again only
//! where the picture is newer. `--preview OUT` also writes, for each, the
//! picture with what shines tinted (red at the most), to look at.
//! (Not an `olo-` program: the session doesn't install it.)

use std::{
    collections::HashSet,
    fs,
    io::{self, BufReader, BufWriter, Write},
    os::{
        fd::AsRawFd,
        unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt},
    },
    path::{Path, PathBuf},
};

use tempfile::NamedTempFile;

#[path = "../regular_file.rs"]
mod regular_file;

fn pictures(dir: &Path) -> io::Result<Vec<PathBuf>> {
    let mut out = Vec::new();
    for sub in ["4k", "ultrawide"] {
        let entries = match fs::read_dir(dir.join(sub)) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
            other => other?,
        };
        for e in entries {
            let p = e?.path();
            let name = p.file_name().and_then(|n| n.to_str()).unwrap_or_default();
            if [".webp", ".png", ".jpg"].iter().any(|x| name.ends_with(x)) && !name.ends_with(".gain.png") {
                out.push(p);
            }
        }
    }
    out.sort();
    Ok(out)
}

fn existing(path: &Path) -> io::Result<Option<fs::Metadata>> {
    match fs::symlink_metadata(path) {
        Ok(m) if m.is_file() && m.nlink() == 1 => Ok(Some(m)),
        Ok(_) => Err(io::Error::other("expected a regular file with no other links")),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

fn id(m: &fs::Metadata) -> (u64, u64) {
    (m.dev(), m.ino())
}

fn revision(m: &fs::Metadata) -> ((u64, u64), i64, i64) {
    (id(m), m.ctime(), m.ctime_nsec())
}

/// Keep the directory open for the temporary file, its final rename
/// and cleanup if the directory moves during encoding.
struct Output {
    name: PathBuf,
    dir: fs::File,
    before: Option<fs::Metadata>,
}

impl Output {
    fn new(name: PathBuf, inputs: &HashSet<(u64, u64)>) -> io::Result<Self> {
        let dir = fs::File::options().read(true).custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_PATH).open(name.parent().unwrap())?;
        let mut out = Self { name, dir, before: None };
        out.before = existing(&out.path())?;
        if out.before.as_ref().is_some_and(|m| inputs.contains(&id(m))) {
            return Err(io::Error::other("the output is a source picture"));
        }
        Ok(out)
    }

    fn path(&self) -> PathBuf {
        PathBuf::from(format!("/proc/self/fd/{}", self.dir.as_raw_fd())).join(self.name.file_name().unwrap())
    }

    fn stage(&self, image: &image::DynamicImage) -> io::Result<NamedTempFile> {
        let mut builder = tempfile::Builder::new();
        if self.before.is_none() {
            // A new picture gets the usual file mode under the caller's umask.
            builder.permissions(fs::Permissions::from_mode(0o666));
        }
        let mut part = builder.tempfile_in(self.path().parent().unwrap())?;
        let format = image::ImageFormat::from_path(&self.name).map_err(io::Error::other)?;
        {
            let mut writer = BufWriter::new(part.as_file_mut());
            image.write_to(&mut writer, format).map_err(io::Error::other)?;
            writer.flush()?;
        }
        if let Some(old) = &self.before {
            part.as_file().set_permissions(fs::Permissions::from_mode(old.mode() & 0o777))?;
        }
        part.as_file().sync_all()?;
        Ok(part)
    }

    fn check(&self) -> io::Result<()> {
        if existing(&self.path())?.as_ref().map(revision) != self.before.as_ref().map(revision) {
            return Err(io::Error::other("the output changed while the picture was being encoded"));
        }
        Ok(())
    }

    fn publish(&self, part: NamedTempFile) -> io::Result<()> {
        let path = self.path();
        if self.before.is_some() {
            self.check()?;
            part.persist(path)
        } else {
            part.persist_noclobber(path)
        }
        .map(drop)
        .map_err(|e| e.error)
    }
}

/// A quarter-size picture, tinted red where it shines.
fn tinted(img: &image::RgbaImage, map: &image::GrayImage) -> image::DynamicImage {
    let small = image::imageops::resize(img, (img.width() / 4).max(1), (img.height() / 4).max(1), image::imageops::FilterType::Triangle);
    let g = image::imageops::resize(map, small.width(), small.height(), image::imageops::FilterType::Triangle);
    image::RgbaImage::from_fn(small.width(), small.height(), |x, y| {
        let p = small.get_pixel(x, y).0;
        let t = g.get_pixel(x, y)[0] as f32 / 255.0;
        let mix = |c: u8, to: f32| ((c as f32) * (1.0 - t) + to * t) as u8;
        image::Rgba([mix(p[0], 255.0), mix(p[1], 0.0), mix(p[2], 0.0), 255])
    })
    .into()
}

fn make(picture: &Path, preview: Option<PathBuf>, inputs: &HashSet<(u64, u64)>) -> image::ImageResult<()> {
    let start = std::time::Instant::now();
    let gain_path = olo_images::gain::path_for(picture);
    let gain_error = |e| io::Error::other(format!("{}: {e}", gain_path.display()));
    let gain = Output::new(gain_path.clone(), inputs).map_err(gain_error)?;
    let source = fs::metadata(picture)?;
    if preview.is_none()
        && let Some(m) = &gain.before
        && m.modified()? >= source.modified()?
    {
        return Ok(());
    }
    let file = regular_file::open(picture)?;
    let format = image::ImageFormat::from_path(picture)?;
    let img = image::ImageReader::with_format(BufReader::new(file), format).decode()?.into_rgba8();
    let map = olo_images::gain::make(&img);
    let mean = map.pixels().map(|p| p[0] as f64).sum::<f64>() / (map.width() * map.height()) as f64;
    let lit = map.pixels().filter(|p| p[0] > 128).count() as f64 / (map.width() * map.height()) as f64;
    // Finish both encoders and flush both files before publishing either.
    // A preview failure must leave the old map in place for another run.
    let staged = preview
        .map(|path| {
            let why = |e| io::Error::other(format!("{}: {e}", path.display()));
            let out = Output::new(path.clone(), inputs).map_err(why)?;
            let part = out.stage(&tinted(&img, &map)).map_err(why)?;
            // Drop the temporary file before the directory it uses.
            Ok::<_, io::Error>((part, out))
        })
        .transpose()?;
    let part = gain.stage(&map.into()).map_err(gain_error)?;
    if revision(&fs::metadata(picture)?) != revision(&source) {
        return Err(io::Error::other("the picture changed during encoding").into());
    }
    if let Some((preview, out)) = staged {
        gain.check().map_err(gain_error)?;
        out.publish(preview).map_err(|e| io::Error::other(format!("{}: {e}", out.name.display())))?;
    }
    gain.publish(part).map_err(gain_error)?;
    println!(
        "{}: {} KB, mean {:.2} stops, {:.2}% above one stop, {:.1} s",
        gain_path.display(),
        fs::metadata(&gain_path)?.len() / 1024,
        mean / 255.0 * olo_images::gain::MAX_STOPS as f64,
        lit * 100.0,
        start.elapsed().as_secs_f64()
    );
    Ok(())
}

fn run() -> io::Result<bool> {
    let mut dir = None;
    let mut preview = None;
    let mut args = std::env::args_os().skip(1);
    while let Some(arg) = args.next() {
        if arg == "--preview" && preview.is_none() {
            preview = Some(PathBuf::from(args.next().ok_or_else(|| io::Error::other("--preview needs a folder"))?));
        } else if dir.is_none() && !arg.as_encoded_bytes().starts_with(b"--") {
            dir = Some(PathBuf::from(arg));
        } else {
            return Err(io::Error::other("usage: wallpaper-hdr [DIR] [--preview OUT]"));
        }
    }
    let dir = dir.unwrap_or_else(|| PathBuf::from("data/wallpapers"));
    let all = pictures(&dir)?;
    if all.is_empty() {
        return Err(io::Error::other(format!("no pictures in {}/4k or ultrawide", dir.display())));
    }
    // A link can make a source picture look like an ordinary output.
    // Two pictures with the same stem also claim the same gain map.
    let mut inputs = HashSet::new();
    let mut gains = HashSet::new();
    for picture in &all {
        inputs.insert(id(&fs::metadata(picture)?));
        let path = olo_images::gain::path_for(picture);
        if !gains.insert(path.clone()) {
            return Err(io::Error::other(format!("two pictures would write {}", path.display())));
        }
    }
    if let Some(p) = &preview {
        fs::create_dir_all(p).map_err(|e| io::Error::other(format!("{}: {e}", p.display())))?;
    }
    let mut ok = true;
    for picture in all {
        let out = preview.as_ref().map(|out| out.join(picture.strip_prefix(&dir).unwrap().to_string_lossy().replace('/', "-")));
        if let Err(e) = make(&picture, out, &inputs) {
            eprintln!("{}: {e}", picture.display());
            ok = false;
        }
    }
    Ok(ok)
}

fn main() -> std::process::ExitCode {
    olo_crash::install();
    match run() {
        Ok(true) => return std::process::ExitCode::SUCCESS,
        Ok(false) => {}
        Err(e) => eprintln!("wallpaper-hdr: {e}"),
    }
    std::process::ExitCode::FAILURE
}
