//! Package pictures belong to one worker. Only decoded pixels reach the window.

use std::{
    collections::{BTreeMap, HashMap},
    io::Cursor,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};

use image::{DynamicImage, ImageDecoder, Limits, codecs::png::PngDecoder};
use olo_kit::RenderImage;
use otalk_lang::{Program, bindings::Control, library::library};
use otalk_package::{MAX_DEPTH, MAX_FILE, MAX_FILES, Registry};
use otalk_runtime::Node;

use crate::{Options, controls::Props, files::Choices};

pub(crate) type Files = BTreeMap<String, Vec<u8>>;
const IMAGE_BYTES: u64 = 16 << 20;
const CACHE_BYTES: u64 = 32 << 20;

pub(crate) enum Source {
    Files(Arc<Files>),
    Checked(HashMap<String, Option<Arc<RenderImage>>>),
}

impl Source {
    pub(crate) fn checked(files: &Files, cancel: &AtomicBool) -> anyhow::Result<Self> {
        use anyhow::ensure;
        ensure!(files.len() <= MAX_FILES, "Use at most {MAX_FILES} preview pictures.");
        let mut bytes = 0;
        for (name, data) in files {
            ensure!(name.len() <= 240 && valid_name(name), "Give each picture a PNG name under assets/, such as assets/progress.png.");
            ensure!(data.len() <= MAX_FILE, "The picture {name} exceeds 8 MiB.");
            bytes += data.len();
            ensure!(bytes <= otalk_package::MAX_BYTES, "Supply at most 32 MiB of PNG files.");
        }
        let mut remaining = CACHE_BYTES;
        let mut images = HashMap::new();
        for (name, data) in files {
            ensure!(!cancel.load(Ordering::Acquire), "Loading preview pictures was cancelled.");
            let image = decode(data, &mut remaining)
                .ok_or_else(|| anyhow::anyhow!("Could not load {name}. Use valid PNGs up to 4096 pixels per side, 16 MiB decoded per picture and 32 MiB decoded in total."))?;
            images.insert(name.clone(), Some(image));
        }
        ensure!(!cancel.load(Ordering::Acquire), "Loading preview pictures was cancelled.");
        Ok(Self::Checked(images))
    }
}

struct Revision {
    registry: Registry,
    app: String,
    revision: String,
    program: Arc<Program>,
}

impl Revision {
    fn files(self) -> anyhow::Result<Files> {
        let effective = self.registry.revision(&self.app, &self.revision)?.effective()?;
        effective.verify(&self.program)?;
        Ok(effective.assets)
    }
}

pub(crate) struct Assets {
    pending: Option<Revision>,
    files: Arc<Files>,
    images: HashMap<String, Option<Arc<RenderImage>>>,
    remaining: u64,
    cancel: Arc<AtomicBool>,
}

impl Assets {
    pub(crate) fn new(options: &Options, revision: Option<&str>, program: &Arc<Program>, cancel: Arc<AtomicBool>) -> Option<Self> {
        let elements = &library().elements;
        if !program.tables.elements.iter().any(|e| matches!(elements[e.element as usize].control, Control::Preview)) {
            return None;
        }
        let (pending, files) = if let Some(revision) = revision {
            let (registry, app) = options.installation.clone().or_else(|| options.authoring.as_ref().map(|(path, app)| (Registry::new(path), app.clone())))?;
            (Some(Revision { registry, app, revision: revision.into(), program: program.clone() }), Arc::default())
        } else {
            match options.assets.as_ref()? {
                Source::Files(files) => (None, files.clone()),
                Source::Checked(images) => return Some(Self { pending: None, files: Arc::default(), images: images.clone(), remaining: 0, cancel }),
            }
        };
        Some(Self { pending, files, images: HashMap::new(), remaining: CACHE_BYTES, cancel })
    }

    fn get(&mut self, token: &str) -> Option<Arc<RenderImage>> {
        if self.cancel.load(Ordering::Relaxed) || token.len() > 240 {
            return None;
        }
        if let Some(image) = self.images.get(token) {
            return image.clone();
        }
        if !valid_name(token) {
            return None;
        }
        // Read the pinned revision once, even if the first request comes
        // after a different worker has begun staging an update.
        if let Some(source) = self.pending.take() {
            self.files = Arc::new(source.files().ok()?);
        }
        let bytes = self.files.get(token)?;
        if self.images.len() >= MAX_FILES || self.cancel.load(Ordering::Relaxed) {
            return None;
        }
        let image = decode(bytes, &mut self.remaining);
        // Cache failures only for names in the package. A generated token
        // must not grow the cache or retry a malformed PNG every frame.
        self.images.insert(token.to_owned(), image.clone());
        image
    }
}

fn valid_name(token: &str) -> bool {
    token.starts_with("assets/")
        && token.rsplit_once('.').is_some_and(|(_, ext)| ext.eq_ignore_ascii_case("png"))
        && token.split('/').count() <= MAX_DEPTH
        && token.split('/').all(|part| !part.is_empty() && !part.starts_with('.') && !part.ends_with('.') && part.bytes().all(|b| b.is_ascii_alphanumeric() || b"-_.".contains(&b)))
}

fn decode(bytes: &[u8], remaining: &mut u64) -> Option<Arc<RenderImage>> {
    if bytes.len() > MAX_FILE || *remaining < 4 {
        return None;
    }
    let mut limits = Limits::default();
    limits.max_image_width = Some(4096);
    limits.max_image_height = Some(4096);
    limits.max_alloc = Some(IMAGE_BYTES);
    let decoder = PngDecoder::with_limits(Cursor::new(bytes), limits).ok()?;
    let (width, height) = decoder.dimensions();
    let size = u64::from(width) * u64::from(height) * 4;
    if decoder.total_bytes() > IMAGE_BYTES || size > IMAGE_BYTES.min(*remaining) {
        return None;
    }
    let mut image = DynamicImage::from_decoder(decoder).ok()?.into_rgba8();
    for pixel in image.pixels_mut() {
        pixel.0.swap(0, 2);
    }
    *remaining -= size;
    Some(Arc::new(RenderImage::new([image::Frame::new(image)])))
}

pub(crate) fn collect(nodes: &[Node], assets: &mut Option<Assets>, capture: Option<&Choices>, out: &mut HashMap<String, Arc<RenderImage>>) {
    for node in nodes {
        if node.kind == "Preview" {
            if node.flag("away") {
                continue;
            }
            let token = node.string("token");
            let image = if token.starts_with("assets/") { assets.as_mut().and_then(|a| a.get(token)) } else { capture.and_then(|c| c.preview(token)) };
            if let Some(image) = image {
                out.insert(node.key.clone(), image);
            }
        } else if !node.children.is_empty() && !node.flag("away") {
            collect(&node.children, assets, capture, out);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Desktop, Hub};
    use olo_kit::{Proxy, lint, review};
    use otalk_package::{Effective, Layer, Package, Proof};

    const IMAGE: &str = "assets/art/test.png";

    fn png(width: u32, height: u32) -> Vec<u8> {
        let pixels = image::RgbaImage::from_pixel(width, height, image::Rgba([12, 24, 48, 192]));
        let mut bytes = Cursor::new(Vec::new());
        DynamicImage::ImageRgba8(pixels).write_to(&mut bytes, image::ImageFormat::Png).unwrap();
        bytes.into_inner()
    }

    fn desktop(program: Arc<Program>) -> Desktop {
        Desktop::new("olo.otalk-assets", "Gallery", move || Ok(otalk_runtime::Runtime::new(program.clone())?))
    }

    fn gallery() -> Arc<Program> {
        let app = r#"app Gallery { view { Panel { Preview("assets/art/test.png", name: "Portrait", id: "portrait") } } }"#;
        Arc::new(otalk_lang::compile(otalk_lang::Inputs { app, ..Default::default() }).unwrap_or_else(|e| panic!("{}", e.show())))
    }

    #[test]
    fn only_visible_package_images_are_decoded_and_reused() {
        let program = gallery();
        let bytes = png(2, 3);
        let mut files = Files::from([(IMAGE.into(), bytes.clone()), ("assets/broken.png".into(), vec![0])]);
        let invalid = ["/tmp/test.png", "https://example.org/test.png", "assets/../test.png", "assets//test.png", "assets/art/test.jpg", "capture"];
        for token in invalid {
            files.insert(token.into(), bytes.clone());
        }
        let desktop = desktop(program.clone()).assets(files);
        let mut cache = Assets::new(&desktop.options, None, &program, Arc::default());
        let mut node = Node { kind: "Preview".into(), key: "portrait".into(), ..Default::default() };
        node.props.insert("token".into(), IMAGE.into());
        let mut panel = Node { kind: "Panel".into(), children: vec![node], ..Default::default() };
        let mut shown = HashMap::new();
        panel.props.insert("away".into(), true.into());
        collect(std::slice::from_ref(&panel), &mut cache, None, &mut shown);
        assert!(shown.is_empty() && cache.as_ref().unwrap().images.is_empty());
        panel.props.clear();
        collect(&[panel], &mut cache, None, &mut shown);
        let image = &shown["portrait"];
        assert_eq!(&image.as_bytes(0).unwrap()[..4], &[48, 24, 12, 192]);
        let cache = cache.as_mut().unwrap();
        assert!(Arc::ptr_eq(image, &cache.get(IMAGE).unwrap()));
        assert_eq!(cache.remaining, CACHE_BYTES - 24);
        for name in invalid.into_iter().chain(["assets/art/TEST.png", "assets/unknown.png", "assets/broken.png"]) {
            assert!(cache.get(name).is_none(), "{name}");
        }
        assert_eq!(cache.images.len(), 2);
        cache.cancel.store(true, Ordering::Relaxed);
        assert!(cache.get(IMAGE).is_none());
    }

    #[test]
    fn a_checked_preview_shares_pixels_and_rejects_the_entire_bad_set() {
        let program = gallery();
        let cancel = AtomicBool::new(false);
        let mut files = Files::from([(IMAGE.to_owned(), png(2, 3))]);
        let mut sample = desktop(program.clone()).preview_assets(&files, &cancel).unwrap();
        sample.isolate_preview();
        let open = || Assets::new(&sample.options, None, &program, Arc::default()).unwrap();
        let mut first = open();
        let mut second = open();
        assert!(first.files.is_empty() && second.files.is_empty());
        let picture = first.get(IMAGE).unwrap();
        assert_eq!(&picture.as_bytes(0).unwrap()[..4], &[48, 24, 12, 192]);
        assert!(Arc::ptr_eq(&picture, &second.get(IMAGE).unwrap()));
        assert!(second.get("capture").is_none());
        for (name, data) in [("assets/../private.png", png(2, 3)), ("assets/photo.jpg", png(2, 3)), ("assets/too-wide.png", png(4097, 1)), ("assets/broken.png", png(2, 3)[..24].to_vec())] {
            files.insert(name.into(), data);
            assert!(desktop(program.clone()).preview_assets(&files, &cancel).is_err(), "{name}");
            files.remove(name);
        }
        cancel.store(true, Ordering::Release);
        assert!(desktop(program.clone()).preview_assets(&files, &cancel).is_err());
    }

    #[test]
    fn the_decoder_checks_the_header_and_remaining_pixel_budget() {
        let mut left = CACHE_BYTES;
        assert!(decode(&png(4097, 1), &mut left).is_none());
        assert!(decode(b"invalid PNG", &mut left).is_none());
        assert_eq!(left, CACHE_BYTES);
        left = 24;
        assert!(decode(&png(3, 3), &mut left).is_none());
        assert!(decode(&png(2, 3), &mut left).is_some());
        assert_eq!(left, 0);
        assert!(decode(&png(1, 1), &mut left).is_none());
    }

    #[test]
    fn an_unopened_layer_picture_stays_bound_to_its_revision() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let registry = Registry::new(dir.path());
        let mut base = Package::create("gallery", "Gallery", "local")?;
        let app = str::from_utf8(&base.files["app.otalk"])?.replace("// @anchor buttons", "Preview(\"assets/art/test.png\")\n            // @anchor buttons");
        base.files.insert("app.otalk".into(), app.into_bytes());
        let mut draft = registry.propose(base)?;
        let mut layer = Layer::parse(
            r#"// @layer {"app":"gallery","id":"art","name":"Art","origin":"local","version":1,"host":[1,1],"base":[1,1],"assets":["assets/art/test.png"]}
// @after buttons
Text("Portrait")
"#,
        )?;
        layer.assets.insert(IMAGE.into(), png(2, 3));
        draft.put(layer)?;
        let check = |e: &Effective| Ok(Proof::new(&e.compile(&[])?));
        let first = registry.activate(&draft, "person", check)?;
        registry.rendered("gallery", &first.revision, true)?;
        let program = Arc::new(draft.effective()?.compile(&[])?);
        let window = desktop(program.clone()).authoring(dir.path(), "gallery");
        let mut before = Assets::new(&window.options, Some(&first.revision), &program, Arc::default()).unwrap();
        let mut next = registry.edit("gallery")?;
        next.toggle("art", false)?;
        let second = registry.activate(&next, "person", check)?;
        let current = Arc::new(next.effective()?.compile(&[])?);
        let mut after = Assets::new(&window.options, Some(&second.revision), &current, Arc::default()).unwrap();
        assert!(after.get(IMAGE).is_none());
        assert!(before.get(IMAGE).is_some());
        let mut mismatched = Assets::new(&window.options, Some(&first.revision), &current, Arc::default()).unwrap();
        assert!(mismatched.get(IMAGE).is_none());
        Ok(())
    }

    #[test]
    fn decorative_pictures_still_paint_but_do_not_name_an_image_to_agents() {
        let _lint = lint::Lint::new();
        let app = r#"app Gallery { view { Panel(hidden: true) { Preview("assets/art/test.png", name: "Decoration", hidden: true, id: "portrait") } } }"#;
        let program = otalk_lang::compile(otalk_lang::Inputs { app, ..Default::default() }).unwrap_or_else(|e| panic!("{}", e.show()));
        let sample = desktop(Arc::new(program)).assets(Files::from([(IMAGE.into(), png(2, 3))]));
        let mut hub = Hub::new(Arc::new(sample.options), Proxy::new(|_| {}));
        hub.open(None);
        let window = &hub.windows[&1];
        lint::until_drawn(window, "the decoration", |w, _| w.component_node("portrait").is_some());
        assert!(!lint::drawn(window, review::drawn_text).iter().any(|t| t.label.contains("unavailable")));
        assert!(!lint::nodes(window).iter().any(|n| n.role == "Image" || n.name.as_deref() == Some("Decoration")));
        window.close();
    }

    #[test]
    fn an_isolated_sample_can_display_its_own_picture_without_file_access() {
        let _lint = lint::Lint::new();
        let mut sample = desktop(gallery()).assets(Files::from([(IMAGE.into(), png(2, 3))])).preview();
        sample.isolate_preview();
        let mut hub = Hub::new(Arc::new(sample.options), Proxy::new(|_| {}));
        hub.open(None);
        let window = &hub.windows[&1];
        lint::until_drawn(window, "the sample picture", |w, _| w.component_node("portrait").is_some());
        assert!(lint::nodes(window).iter().any(|n| n.role == "Image" && n.name.as_deref() == Some("Portrait")));
        assert!(!lint::drawn(window, review::drawn_text).iter().any(|t| t.label.contains("unavailable")));
        window.close();
    }
}
