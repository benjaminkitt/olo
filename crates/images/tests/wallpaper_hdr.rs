//! The command must never draw over a source picture or leave half a PNG in the pack.

use std::{
    fs,
    os::unix::{
        fs::{MetadataExt, PermissionsExt, symlink},
        process::CommandExt,
    },
    path::Path,
    process::{Command, Output, Stdio},
    time::{Duration, Instant},
};

#[path = "../../../tools/dev/test_child.rs"]
mod test_child;
#[path = "../../../tools/dev/test_dir.rs"]
mod test_dir;

fn pack() -> tempfile::TempDir {
    let root = test_dir::new("gain.");
    fs::create_dir(root.path().join("4k")).unwrap();
    image::RgbImage::from_fn(16, 12, |x, y| image::Rgb([x as u8, 120, y as u8])).save(root.path().join("4k/sky.png")).unwrap();
    root
}

fn generate(root: &Path, preview: Option<&str>, short: bool) -> Output {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_wallpaper-hdr"));
    cmd.env_clear().env("HOME", root).env("TMPDIR", root).current_dir(root).arg(root).stdout(Stdio::piped()).stderr(Stdio::piped());
    if let Some(out) = preview {
        cmd.args(["--preview", out]);
    }
    if short {
        // SAFETY: only this child has a short file limit. It should get
        // an I/O error when the encoder writes past the first 16 bytes.
        unsafe {
            cmd.pre_exec(|| {
                libc::signal(libc::SIGXFSZ, libc::SIG_IGN);
                let limit = libc::rlimit { rlim_cur: 16, rlim_max: 16 };
                if libc::setrlimit(libc::RLIMIT_FSIZE, &limit) == 0 { Ok(()) } else { Err(std::io::Error::last_os_error()) }
            });
        }
    }
    let mut child = cmd.spawn().unwrap();
    test_child::wait(&mut child, Instant::now() + Duration::from_secs(20));
    child.wait_with_output().unwrap()
}

#[test]
fn wallpaper_outputs_leave_links_and_their_targets_alone() {
    for output in ["4k/sky.gain.png", "out/4k-sky.png", "out"] {
        let root = pack();
        let here = root.path();
        let other = here.join("other");
        if output == "out" {
            fs::create_dir(&other).unwrap();
        } else {
            fs::create_dir(here.join("out")).unwrap();
            fs::write(&other, b"kept").unwrap();
        }
        symlink(&other, here.join(output)).unwrap();
        let result = generate(here, Some("out"), false);
        assert_eq!(fs::read_link(here.join(output)).unwrap(), other);
        if output == "out" {
            assert_eq!(fs::read_dir(&other).unwrap().count(), 0);
        } else {
            assert_eq!(fs::read(&other).unwrap(), b"kept", "{output}");
        }
        assert!(!result.status.success(), "{output}: {result:?}");
    }
}

#[test]
fn wallpaper_inputs_survive_a_gain_or_preview_with_the_same_file() {
    for alias in ["source link", "hard link", "preview name", "same stem"] {
        let root = pack();
        let here = root.path();
        let picture = here.join("4k/sky.png");
        let gain = here.join("4k/sky.gain.png");
        let before = fs::read(&picture).unwrap();
        let mut preview = "out";
        match alias {
            "source link" => {
                fs::rename(&picture, &gain).unwrap();
                symlink(&gain, &picture).unwrap();
            }
            "hard link" => fs::hard_link(&picture, &gain).unwrap(),
            "preview name" => {
                preview = "4k";
                fs::copy(&picture, here.join("4k/4k-sky.png")).unwrap();
            }
            _ => image::RgbImage::new(8, 8).save(here.join("4k/sky.jpg")).unwrap(),
        }
        let result = generate(here, Some(preview), false);
        assert_eq!(fs::read(&picture).unwrap(), before, "{alias}");
        if alias == "preview name" {
            assert_eq!(fs::read(here.join("4k/4k-sky.png")).unwrap(), before);
        }
        if alias == "same stem" {
            assert!(!gain.exists());
        }
        assert!(!result.status.success(), "{alias}: {result:?}");
    }
}

fn failed_pair(short: bool) {
    let root = pack();
    let here = root.path();
    let gain = here.join("4k/sky.gain.png");
    let out = here.join("out");
    fs::write(&gain, b"previous map").unwrap();
    fs::create_dir(&out).unwrap();
    let preview = out.join("4k-sky.png");
    if short {
        fs::write(&preview, b"previous preview").unwrap();
    } else {
        fs::create_dir(&preview).unwrap();
    }
    let result = generate(here, Some("out"), short);
    assert!(!result.status.success() && !result.stderr.is_empty(), "{result:?}");
    assert_eq!(fs::read(&gain).unwrap(), b"previous map");
    if short {
        assert_eq!(fs::read(&preview).unwrap(), b"previous preview");
    } else {
        assert!(String::from_utf8_lossy(&result.stderr).contains("4k-sky.png"), "{result:?}");
    }
    assert_eq!(fs::read_dir(here.join("4k")).unwrap().count(), 2);
    assert_eq!(fs::read_dir(out).unwrap().count(), 1);
}

#[test]
fn a_preview_error_keeps_the_previous_map() {
    failed_pair(false);
}

#[test]
fn a_partial_write_keeps_the_previous_map_and_preview() {
    failed_pair(true);
}

#[test]
fn wallpaper_rebuilds_stale_images_with_their_permissions() {
    let root = pack();
    let here = root.path();
    fs::create_dir(here.join("out")).unwrap();
    let gain = here.join("4k/sky.gain.png");
    let preview = here.join("out/4k-sky.png");
    for path in [&gain, &preview] {
        fs::write(path, b"older").unwrap();
        fs::set_permissions(path, fs::Permissions::from_mode(0o640)).unwrap();
    }
    fs::create_dir(here.join("ultrawide")).unwrap();
    image::RgbImage::new(16, 8).save(here.join("ultrawide/dusk.jpg")).unwrap();
    image::RgbImage::new(3, 2).save(here.join("4k/snow.webp")).unwrap();
    let result = generate(here, Some("out"), false);
    assert!(result.status.success(), "{result:?}");
    for (path, size) in [(&gain, (8, 6)), (&preview, (4, 3))] {
        assert_eq!(image::image_dimensions(path).unwrap(), size);
        assert_eq!(fs::metadata(path).unwrap().permissions().mode() & 0o777, 0o640);
    }
    assert_eq!(image::open(here.join("out/ultrawide-dusk.jpg")).unwrap().into_rgb8().dimensions(), (4, 2));
    assert_eq!(image::open(here.join("out/4k-snow.webp")).unwrap().into_rgb8().dimensions(), (1, 1));
    assert_eq!(fs::read_dir(here.join("out")).unwrap().count(), 3);
    let before = fs::metadata(&gain).unwrap().ino();
    let fresh = generate(here, None, false);
    assert!(fresh.status.success() && fresh.stdout.is_empty(), "{fresh:?}");
    assert_eq!(fs::metadata(gain).unwrap().ino(), before);
}
