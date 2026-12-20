use std::{
    fs,
    path::{Path, PathBuf},
    process::Command,
    time::{Duration, Instant},
};

thread_local! {
    static REPLACEMENT: std::cell::RefCell<Option<PathBuf>> = const { std::cell::RefCell::new(None) };
}

pub(super) fn after_probe(path: &Path) {
    if let Some(replacement) = REPLACEMENT.take() {
        fs::rename(replacement, path).unwrap();
    }
}

#[test]
fn pathname_image_decoders_return_without_a_fifo_writer() {
    const CASE: &str = "OLO_IMAGE_FIFO_CASE";
    if let Ok(case) = std::env::var(CASE) {
        let dir = crate::test_dir::new("image-fifo-");
        let path = dir.path().join("input").with_extension(&case);
        let name = std::ffi::CString::new(path.as_os_str().as_encoded_bytes()).unwrap();
        // SAFETY: The name is NUL-terminated and belongs to the fixture.
        assert_eq!(unsafe { libc::mkfifo(name.as_ptr(), 0o600) }, 0);
        let refused = match case.as_str() {
            "png" => crate::open(&path).is_err(),
            "jpg" => crate::open_wide(&path).is_err(),
            "tgs" => crate::lottie::Lottie::open(&path).is_err(),
            "webm" => crate::webm::Webm::open(&path).is_err(),
            _ => panic!("unknown fixture {case}"),
        };
        assert!(refused);
        return;
    }

    let mut children = ["png", "jpg", "tgs", "webm"].map(|case| {
        let child = Command::new(std::env::current_exe().unwrap()).args(["--exact", std::thread::current().name().unwrap(), "--nocapture"]).env(CASE, case).spawn().unwrap();
        (case, child)
    });
    let deadline = Instant::now() + Duration::from_secs(10);
    let mut failures = Vec::new();
    for (case, child) in &mut children {
        loop {
            if let Some(status) = child.try_wait().unwrap() {
                if !status.success() {
                    failures.push(format!("{case}: {status}"));
                }
                break;
            }
            if Instant::now() >= deadline {
                let _ = child.kill();
                child.wait().unwrap();
                failures.push(format!("{case}: blocked opening the input"));
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    }
    assert!(failures.is_empty(), "{}", failures.join(", "));
}

#[test]
fn decoding_keeps_the_picture_that_was_probed() {
    let dir = crate::test_dir::new("image-probed-");
    let disk = dir.path().join("disk.bmp");
    let path = dir.path().join("picture.bmp");
    let replacement = dir.path().join("replaced.bmp");
    let original = [80, 100, 240];
    let later = [200, 50, 40];
    image::RgbImage::from_pixel(160, 100, image::Rgb(original)).save(&disk).unwrap();
    for wide in [false, true] {
        std::os::unix::fs::symlink(&disk, &path).unwrap();
        image::RgbImage::from_pixel(160, 100, image::Rgb(later)).save(&replacement).unwrap();
        REPLACEMENT.replace(Some(replacement.clone()));
        let image = if wide { crate::open_wide(&path).unwrap().0 } else { crate::open(&path).unwrap().0 };
        assert_eq!(image.to_rgb8().get_pixel(159, 0).0, original);
        fs::remove_file(&path).unwrap();
    }
    fs::File::create(&path).unwrap();
    assert!(crate::open(&path).is_err());
}
