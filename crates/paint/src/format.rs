//! A Paint document stores a PNG for each layer in stacking order.
//! Layer visibility, opacity and the selected layer live in the same file.

use std::{
    io::{Cursor, Read},
    path::Path,
    sync::atomic::AtomicBool,
};

use olo_kit::files::{
    Identity,
    entry::{Entry, Refused, System},
};
use png::{BitDepth, ColorType};

use super::{
    bitmap::{Document, Dot, Layer, MAX_SLOTS, Pixel, SIDE, TOO_LARGE, check},
    layers::Properties,
};
use image::{DynamicImage, ImageDecoder as _, ImageFormat};

const MAGIC: &[u8] = b"OloPaint";
const BAD: &str = "This file is incomplete or uses a format Paint can’t read.";
pub const LIMIT: usize = 48 << 20;

fn message(e: impl std::fmt::Display) -> String {
    e.to_string()
}

fn decode_png(data: &[u8], expected: Option<(usize, usize)>, stop: &AtomicBool) -> Result<(usize, usize, Layer), String> {
    check(stop)?;
    let mut decoder = png::Decoder::new_with_limits(Cursor::new(data), png::Limits { bytes: LIMIT });
    decoder.set_ignore_text_chunk(true);
    decoder.set_ignore_iccp_chunk(true);
    decoder.set_transformations(png::Transformations::normalize_to_color8());
    // The file has already been read. A decoder failure here means an
    // invalid PNG or layer, including an incomplete header or frame.
    let mut png = decoder.read_info().map_err(|_| BAD)?;
    let (w, h) = (png.info().width as usize, png.info().height as usize);
    if !Document::fits(w, h, 1) {
        return Err(TOO_LARGE.into());
    }
    if expected.is_some_and(|size| size != (w, h)) {
        return Err(BAD.into());
    }
    if png.info().animation_control.is_some() {
        return Err("Choose a still PNG image. Paint can’t edit animated PNGs.".into());
    }
    let size = png.output_buffer_size().filter(|n| *n <= w * h * 4).ok_or(BAD)?;
    let mut raw = vec![0; size];
    let info = png.next_frame(&mut raw).map_err(|_| BAD)?;
    png.finish().map_err(|_| BAD)?;
    check(stop)?;
    if (info.width as usize, info.height as usize) != (w, h) || info.bit_depth != BitDepth::Eight || info.buffer_size() != size || size != w * h * info.color_type.samples() {
        return Err(BAD.into());
    }
    let layer = if info.color_type == ColorType::Rgba {
        Layer::from_pixels(w, h, raw.as_chunks::<4>().0)
    } else {
        let mut pixels = Vec::with_capacity(w * h);
        for row in raw.chunks_exact(info.line_size) {
            check(stop)?;
            for p in row.chunks_exact(info.color_type.samples()) {
                pixels.push(match *p {
                    [r, g, b] => [r, g, b, 255],
                    [x, a] => [x, x, x, a],
                    [x] => [x, x, x, 255],
                    _ => return Err(BAD.into()),
                });
            }
        }
        Layer::from_pixels(w, h, &pixels)
    };
    Ok((w, h, layer))
}

pub fn png(doc: &Document, source: Option<&Layer>, stop: &AtomicBool) -> Result<Vec<u8>, String> {
    let mut pixels: Vec<Pixel> = Vec::with_capacity(doc.width * doc.height);
    let cols = doc.cols();
    for y in 0..doc.height {
        check(stop)?;
        pixels.extend((0..doc.width).map(|x| match source {
            Some(layer) => layer.pixel(cols, Dot(x, y)),
            None => doc.sample(Dot(x, y)),
        }));
    }
    let mut out = Vec::new();
    let mut encoder = png::Encoder::new(&mut out, doc.width as u32, doc.height as u32);
    encoder.set_color(ColorType::Rgba);
    encoder.set_depth(BitDepth::Eight);
    encoder.set_compression(png::Compression::Fast);
    let mut writer = encoder.write_header().map_err(message)?;
    writer.write_image_data(pixels.as_flattened()).map_err(message)?;
    writer.finish().map_err(message)?;
    Ok(out)
}

fn count(bytes: &mut &[u8]) -> Result<usize, String> {
    let n = bytes.split_off(..4).ok_or(BAD)?;
    Ok(u32::from_le_bytes(n.try_into().map_err(|_| BAD)?) as usize)
}

pub const FORMATS: &[(&str, &str, &[&str])] =
    &[("png", "PNG", &["png"]), ("jpg", "JPEG", &["jpg", "jpeg"]), ("webp", "WebP", &["webp"]), ("tif", "TIFF", &["tif", "tiff"]), ("bmp", "BMP", &["bmp"]), ("gif", "GIF", &["gif"])];

fn read_picture(data: &[u8], stop: &AtomicBool) -> Result<(usize, usize, Layer), String> {
    check(stop)?;
    let kind = image::guess_format(data).map_err(|_| BAD)?;
    if kind == ImageFormat::Png {
        return decode_png(data, None, stop);
    }
    if !matches!(kind, ImageFormat::Jpeg | ImageFormat::WebP | ImageFormat::Tiff | ImageFormat::Bmp | ImageFormat::Gif) {
        return Err(BAD.into());
    }
    let mut reader = image::ImageReader::with_format(Cursor::new(data), kind);
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(4096);
    limits.max_image_height = Some(4096);
    limits.max_alloc = Some(96 << 20);
    reader.limits(limits);
    let mut decoder = reader.into_decoder().map_err(|_| BAD)?;
    let (width, height) = decoder.dimensions();
    if !Document::fits(width as usize, height as usize, 1) || decoder.total_bytes() > 64 << 20 {
        return Err(TOO_LARGE.into());
    }
    let orientation = decoder.orientation().map_err(|_| BAD)?;
    check(stop)?;
    let mut image = DynamicImage::from_decoder(decoder).map_err(|_| BAD)?;
    check(stop)?;
    image.apply_orientation(orientation);
    let (w, h) = (image.width() as usize, image.height() as usize);
    let bytes = image.into_rgba8().into_raw();
    check(stop)?;
    Ok((w, h, Layer::from_pixels(w, h, bytes.as_chunks::<4>().0)))
}

fn export_picture(doc: &Document, path: &Path, stop: &AtomicBool) -> Result<Vec<u8>, String> {
    let kind = ImageFormat::from_path(path).map_err(|_| BAD)?;
    if kind == ImageFormat::Png {
        return png(doc, None, stop);
    }
    let mut rgba = Vec::with_capacity(doc.width * doc.height * 4);
    for y in 0..doc.height {
        check(stop)?;
        for x in 0..doc.width {
            let mut pixel = doc.sample(Dot(x, y));
            if kind == ImageFormat::Jpeg {
                pixel = super::layers::Blend::Normal.over([255; 4], pixel);
            }
            rgba.extend_from_slice(&pixel);
        }
    }
    let image = image::RgbaImage::from_raw(doc.width as u32, doc.height as u32, rgba).ok_or(BAD)?;
    let mut bytes = Cursor::new(Vec::new());
    let image = DynamicImage::ImageRgba8(image);
    if kind == ImageFormat::Jpeg {
        let mut encoder = image::codecs::jpeg::JpegEncoder::new_with_quality(&mut bytes, 95);
        encoder.encode_image(&image.into_rgb8()).map_err(message)?;
    } else {
        image.write_to(&mut bytes, kind).map_err(message)?;
    }
    check(stop)?;
    Ok(bytes.into_inner())
}

pub fn decode(bytes: &[u8], stop: &AtomicBool) -> Result<(Document, bool), String> {
    if bytes.len() > LIMIT {
        return Err("Choose a file smaller than 48 MiB.".into());
    }
    let Some(mut data) = bytes.strip_prefix(MAGIC) else {
        let (width, height, layer) = read_picture(bytes, stop)?;
        return Ok((Document { width, height, layers: vec![layer], active: 0, selection: None, composite: Default::default() }, true));
    };
    let version = *data.split_off_first().ok_or(BAD)?;
    if !matches!(version, 1..=3) {
        return Err(BAD.into());
    }
    let width = count(&mut data)?;
    let height = count(&mut data)?;
    let total = count(&mut data)?;
    let active = count(&mut data)?;
    if !Document::fits(width, height, total) {
        return Err(TOO_LARGE.into());
    }
    if active >= total {
        return Err(BAD.into());
    }
    let mut planes = total;
    let mut layers = Vec::<Layer>::with_capacity(total);
    for _ in 0..total {
        check(stop)?;
        let number = count(&mut data)? as u32;
        let visible = *data.split_off_first().ok_or(BAD)?;
        let opacity = *data.split_off_first().ok_or(BAD)?;
        if visible > 1 || opacity > 100 || layers.iter().any(|l| l.number == number) {
            return Err(BAD.into());
        }
        let label = if version == 1 {
            String::new()
        } else {
            let len = usize::from(*data.split_off_first().ok_or(BAD)?);
            let name = std::str::from_utf8(data.split_off(..len).ok_or(BAD)?).map_err(|_| BAD)?;
            if !Layer::valid_label(name) {
                return Err(BAD.into());
            }
            name.trim().to_owned()
        };
        let (props, mask) = if version == 3 {
            let length = count(&mut data)?;
            if length > 32768 {
                return Err(BAD.into());
            }
            let props: Properties = serde_json::from_slice(data.split_off(..length).ok_or(BAD)?).map_err(|_| BAD)?;
            let size = count(&mut data)?;
            if !props.valid(size > 0) {
                return Err(BAD.into());
            }
            let mask = if size > 0 {
                planes += 1;
                if planes * width.div_ceil(SIDE) * height.div_ceil(SIDE) > MAX_SLOTS {
                    return Err(TOO_LARGE.into());
                }
                let raw = data.split_off(..size).ok_or(BAD)?;
                Some(decode_png(raw, Some((width, height)), stop)?.2.tiles)
            } else {
                None
            };
            (props, mask)
        } else {
            (Properties::default(), None)
        };
        let len = count(&mut data)?;
        let layer = data.split_off(..len).ok_or(BAD)?;
        let (_, _, raw) = decode_png(layer, Some((width, height)), stop)?;
        layers.push(Layer { number, label, visible: visible != 0, opacity, mask, props, ..raw });
    }
    if !data.is_empty() {
        return Err(BAD.into());
    }
    let doc = Document { width, height, layers, active, selection: None, composite: Default::default() };
    if !doc.fits_pixels() {
        return Err(TOO_LARGE.into());
    }
    Ok((doc, false))
}

pub fn open(path: &Path, stop: &AtomicBool) -> Result<(Document, Option<Identity>), String> {
    let entry = Entry::open_to_read(path).map_err(message)?.ok_or("Paint couldn’t find the file.")?;
    let mut file = entry.read_file().map_err(message)?;
    let id = Identity::of(&file.metadata().map_err(message)?);
    if id.size > LIMIT as u64 {
        return Err("Choose a file smaller than 48 MiB.".into());
    }
    let mut data = vec![0; id.size as usize];
    for chunk in data.chunks_mut(64 * 1024) {
        check(stop)?;
        file.read_exact(chunk).map_err(message)?;
    }
    if Identity::of(&file.metadata().map_err(message)?) != id {
        return Err("The file changed while Paint was reading it. Open it again.".into());
    }
    let (doc, imported) = decode(&data, stop)?;
    check(stop)?;
    Ok((doc, (!imported).then_some(id)))
}

pub fn write(doc: &Document, path: &Path, replacing: Option<Identity>, export: bool, stop: &AtomicBool) -> Result<Identity, String> {
    check(stop)?;
    let ext = path.extension().and_then(|e| e.to_str()).unwrap_or_default();
    if export {
        if !FORMATS.iter().flat_map(|f| f.2).any(|e| e.eq_ignore_ascii_case(ext)) {
            return Err("Choose PNG, JPEG, WebP, TIFF, BMP or GIF for the exported image.".into());
        }
    } else if !ext.eq_ignore_ascii_case("olopaint") {
        return Err(olo_kit::tr!("Choose a name ending in “.{}”.", "olopaint"));
    }
    let entry = if replacing.is_some() {
        Entry::open(path).map_err(message)?.ok_or("The destination no longer exists.")?
    } else {
        Entry::leaf(path.parent().ok_or(BAD)?, path.file_name().ok_or(BAD)?).map_err(message)?
    };
    if replacing.is_some() && !entry.writable() {
        return Err("This file is read-only. Use Save As to choose another file.".into());
    }
    let mut draft = entry.draft(0o600).map_err(message)?;
    if export {
        for part in export_picture(doc, path, stop)?.chunks(64 * 1024) {
            check(stop)?;
            draft.write(part).map_err(message)?;
        }
    } else {
        draft.write(MAGIC).map_err(message)?;
        draft.write(&[3]).map_err(message)?;
        for n in [doc.width, doc.height, doc.layers.len(), doc.active] {
            draft.write(&(n as u32).to_le_bytes()).map_err(message)?;
        }
        for layer in &doc.layers {
            let image = png(doc, Some(layer), stop)?;
            draft.write(&layer.number.to_le_bytes()).map_err(message)?;
            draft.write(&[u8::from(layer.visible), layer.opacity, u8::try_from(layer.label.len()).map_err(|_| BAD)?]).map_err(message)?;
            draft.write(layer.label.as_bytes()).map_err(message)?;
            let properties = serde_json::to_vec(&layer.props).map_err(message)?;
            if properties.len() > 32768 || !layer.props.valid(layer.mask.is_some()) {
                return Err(BAD.into());
            }
            draft.write(&(properties.len() as u32).to_le_bytes()).map_err(message)?;
            draft.write(&properties).map_err(message)?;
            let mask = if let Some(plane) = &layer.mask {
                let mask = Layer { tiles: plane.clone(), ..layer.clone() };
                png(doc, Some(&mask), stop)?
            } else {
                Vec::new()
            };
            draft.write(&(mask.len() as u32).to_le_bytes()).map_err(message)?;
            for part in mask.chunks(64 * 1024) {
                check(stop)?;
                draft.write(part).map_err(message)?;
            }
            draft.write(&(image.len() as u32).to_le_bytes()).map_err(message)?;
            for part in image.chunks(64 * 1024) {
                check(stop)?;
                draft.write(part).map_err(message)?;
            }
        }
    }
    let identity = draft.seal(None).map_err(message)?;
    if !export && identity.size > LIMIT as u64 {
        return Err(TOO_LARGE.into());
    }
    check(stop)?;
    let result = match replacing {
        Some(id) => entry.replace(draft, &id, &System),
        None => entry.put_new(draft, &System),
    };
    result.map_err(|error| match error {
        Refused::Failed { error, .. } => error.to_string(),
        Refused::Unfinished { displaced, .. } => olo_kit::tr!("Paint couldn’t finish replacing the file. Check “{}” in the same folder.", displaced.to_string_lossy()),
        Refused::Taken | Refused::Changed { .. } => "Another program changed this file. Use Save As to keep both versions.".to_owned(),
        _ => "Paint couldn’t save the file here. Choose another folder.".to_owned(),
    })?;
    Ok(identity)
}

/// Tracker calls this on a worker. A preview never reopens the path,
/// looks up a font or evaluates a document command.
pub fn preview(bytes: &[u8], edge: u32) -> Option<(Vec<u8>, u32, u32, String)> {
    if edge == 0 || !bytes.starts_with(MAGIC) {
        return None;
    }
    let (doc, _) = decode(bytes, &AtomicBool::new(false)).ok()?;
    let (w, h) = (doc.width, doc.height);
    let factor = (edge.min(4096) as f64 / (w.max(h) as f64)).min(1.);
    let (width, height) = ((w as f64 * factor).round().max(1.) as usize, (h as f64 * factor).round().max(1.) as usize);
    let mut rgba = Vec::with_capacity(width * height * 4);
    for y in 0..height {
        for x in 0..width {
            rgba.extend_from_slice(&doc.sample(Dot((2 * x + 1) * w / (2 * width), (2 * y + 1) * h / (2 * height))));
        }
    }
    let layers = olo_kit::words::count(doc.layers.len() as u64, "{n} layer", "{n} layers");
    let info = format!("{w} × {h} px · {layers}");
    Some((rgba, width as u32, height as u32, info))
}
