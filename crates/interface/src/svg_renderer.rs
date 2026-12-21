use crate::{AssetSource, DevicePixels, IsZero, Result, SharedString, Size};
use resvg::tiny_skia::Pixmap;
use std::{
    hash::Hash,
    sync::{Arc, LazyLock},
};

#[derive(Clone, PartialEq, Hash, Eq)]
pub(crate) struct RenderSvgParams {
    pub(crate) path: SharedString,
    pub(crate) size: Size<DevicePixels>,
}

#[derive(Clone)]
pub struct SvgRenderer {
    asset_source: Arc<dyn AssetSource>,
    usvg_options: Arc<usvg::Options<'static>>,
}

pub enum SvgSize {
    Size(Size<DevicePixels>),
    ScaleFactor(f32),
}

impl SvgRenderer {
    pub fn new(asset_source: Arc<dyn AssetSource>) -> Self {
        static FONT_DB: LazyLock<Arc<usvg::fontdb::Database>> = LazyLock::new(|| {
            let mut db = usvg::fontdb::Database::new();
            db.load_system_fonts();
            Arc::new(db)
        });
        let default_font_resolver = usvg::FontResolver::default_font_selector();
        let font_resolver = Box::new(move |font: &usvg::Font, db: &mut Arc<usvg::fontdb::Database>| {
            if db.is_empty() {
                *db = FONT_DB.clone();
            }
            default_font_resolver(font, db)
        });
        // (A picture an SVG holds is drawn, and a file it links never
        // read: a pasted SVG linking a FIFO would hold the app.)
        let options = usvg::Options {
            font_resolver: usvg::FontResolver { select_font: font_resolver, select_fallback: usvg::FontResolver::default_fallback_selector() },
            image_href_resolver: usvg::ImageHrefResolver { resolve_string: Box::new(|_, _| None), ..Default::default() },
            ..Default::default()
        };
        Self { asset_source, usvg_options: Arc::new(options) }
    }

    pub(crate) fn render(&self, params: &RenderSvgParams) -> Result<Option<(Size<DevicePixels>, Vec<u8>)>> {
        anyhow::ensure!(!params.size.is_zero(), "can't render at a zero size");

        // Load the tree.
        let Some(bytes) = self.asset_source.load(&params.path)? else {
            return Ok(None);
        };

        let pixmap = self.render_pixmap(&bytes, SvgSize::Size(params.size))?;

        // Convert the pixmap's pixels into an alpha mask.
        let size = Size::new(DevicePixels(pixmap.width() as i32), DevicePixels(pixmap.height() as i32));
        let alpha_mask = pixmap.pixels().iter().map(|p| p.alpha()).collect::<Vec<_>>();
        Ok(Some((size, alpha_mask)))
    }

    pub fn render_pixmap(&self, bytes: &[u8], size: SvgSize) -> Result<Pixmap, usvg::Error> {
        let tree = usvg::Tree::from_data(bytes, &self.usvg_options)?;
        let svg_size = tree.size();
        let scale = match size {
            SvgSize::Size(size) => size.width.0 as f32 / svg_size.width(),
            SvgSize::ScaleFactor(scale) => scale,
        };

        // Render the SVG to a pixmap with the specified width and height.
        let mut pixmap = resvg::tiny_skia::Pixmap::new((svg_size.width() * scale) as u32, (svg_size.height() * scale) as u32).ok_or(usvg::Error::InvalidSize)?;

        let transform = resvg::tiny_skia::Transform::from_scale(scale, scale);

        resvg::render(&tree, transform, &mut pixmap.as_mut());

        Ok(pixmap)
    }
}

#[cfg(test)]
mod tests {
    use crate::{Image, ImageFormat, SvgRenderer};
    use std::{
        os::fd::AsRawFd,
        sync::{Arc, mpsc},
        time::Duration,
    };

    /// One opaque blue pixel, as a PNG.
    const BLUE_PNG: &str = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR4nGNgYPj/HwADAgH/5ncLrgAAAABJRU5ErkJggg==";

    /// A pasted SVG is drawn with the pictures it holds, and a file it
    /// links is never read: a FIFO would hold the app, and any other file
    /// would show what it was never given.
    #[test]
    fn a_pasted_svg_never_reads_a_file_it_links() {
        let dir = tempfile::tempdir().unwrap();
        // (Linked through the folder held open, so the link is plain ASCII
        // whatever the temporary folder's name holds.)
        let held = std::fs::File::open(dir.path()).unwrap();
        let png = dir.path().join("linked.png");
        image::RgbaImage::from_pixel(1, 1, image::Rgba([255, 0, 0, 255])).save(&png).unwrap();
        let fifo = dir.path().join("linked-fifo.png");
        let name = std::ffi::CString::new(fifo.as_os_str().as_encoded_bytes()).unwrap();
        // SAFETY: The NUL-terminated name is inside the test's own folder.
        assert_eq!(unsafe { libc::mkfifo(name.as_ptr(), 0o600) }, 0);
        let drawing = |linked: &str| {
            format!(
                r#"<svg xmlns="http://www.w3.org/2000/svg" width="8" height="8"><image x="0" y="0" width="4" height="8" preserveAspectRatio="none" href="data:image/png;base64,{BLUE_PNG}"/><image x="4" y="0" width="4" height="8" preserveAspectRatio="none" href="/proc/self/fd/{}/{linked}"/></svg>"#,
                held.as_raw_fd()
            )
        };
        let (tx, rx) = mpsc::channel();
        for linked in ["linked.png", "linked-fifo.png"] {
            let (tx, svg) = (tx.clone(), drawing(linked));
            std::thread::spawn(move || {
                let image = Image::from_bytes(ImageFormat::Svg, svg.into_bytes()).to_image_data(SvgRenderer::new(Arc::new(()))).unwrap();
                let bytes = image.as_bytes(0).unwrap();
                let alpha = |x: usize| bytes[(4 * 8 + x) * 4 + 3];
                tx.send((linked, alpha(1), alpha(6))).unwrap();
            });
        }
        drop(tx);
        for _ in 0..2 {
            // (The hang guard: a linked FIFO waits for a writer that never comes.)
            let (linked, own, theirs) = match rx.recv_timeout(Duration::from_secs(10)) {
                Ok(drawn) => drawn,
                Err(mpsc::RecvTimeoutError::Timeout) => panic!("the SVG waited on a file it links"),
                Err(mpsc::RecvTimeoutError::Disconnected) => panic!("the SVG wasn't drawn"),
            };
            assert_eq!((own, theirs), (255, 0), "{linked}: its own picture, and the file it links");
        }
    }
}
