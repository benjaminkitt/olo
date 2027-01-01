//! The same bounded project read supplies Tracker's thumbnails, column
//! facts and Quick Look. Decoders get bytes, with no access to a project
//! location or to any file a saved comparison mentions.

use std::{
    io::Read as _,
    path::Path,
    sync::atomic::{AtomicBool, Ordering},
};

use image::RgbaImage;
use olo_kit::{
    files::{Identity, Kind},
    tr, words,
};
use olo_preview::{
    Body,
    doc::{Block, Span},
};

enum Project {
    Image(RgbaImage, String),
    Comparison { mode: &'static str, names: [String; 2] },
}

fn read(path: &Path, kind: Kind, edge: u32, cancel: &AtomicBool) -> Option<Project> {
    if cancel.load(Ordering::Acquire) {
        return None;
    }
    let mut file = olo_files::file::open_regular(path).ok()?;
    let before = Identity::of(&file.metadata().ok()?);
    let limit = match kind {
        Kind::Drawing => 32 << 20,
        Kind::Painting => 48 << 20,
        Kind::Workbook => 24 << 20,
        // The recorder puts a bounded summary before the takes.
        Kind::Recording => (32 << 10) + 12,
        Kind::Comparison => 96 << 10,
        _ => return None,
    };
    if before.size > limit && kind != Kind::Recording {
        return None;
    }
    let mut bytes = Vec::new();
    let size = if kind == Kind::Recording {
        let mut header = [0; 12];
        file.read_exact(&mut header).ok()?;
        let size = u32::from_le_bytes(header[8..].try_into().ok()?) as u64 + 12;
        if size > limit || size > before.size {
            return None;
        }
        bytes.extend_from_slice(&header);
        size
    } else {
        before.size
    };
    let start = bytes.len();
    bytes.resize(size as usize, 0);
    for block in bytes[start..].chunks_mut(256 << 10) {
        if cancel.load(Ordering::Acquire) {
            return None;
        }
        file.read_exact(block).ok()?;
    }
    if cancel.load(Ordering::Acquire) || before != Identity::of(&file.metadata().ok()?) {
        return None;
    }
    let render = match kind {
        Kind::Drawing => olo_draw::preview,
        Kind::Painting => olo_paint::preview,
        Kind::Workbook => olo_tables::preview,
        Kind::Recording => olo_sound_recorder::preview,
        Kind::Comparison => return comparison(&bytes),
        _ => return None,
    };
    let (pixels, w, h, note) = render(&bytes, edge.clamp(1, 2048))?;
    if w == 0 || h == 0 || w.max(h) > 2048 || note.len() > 1024 || cancel.load(Ordering::Acquire) {
        return None;
    }
    Some(Project::Image(RgbaImage::from_raw(w, h, pixels)?, note))
}

fn comparison(bytes: &[u8]) -> Option<Project> {
    let value: serde_json::Value = serde_json::from_slice(bytes).ok()?;
    if value["format"] != 1 || value["compare"] != true || value["paths"].as_array()?.len() != 2 {
        return None;
    }
    let mode = match value["mode"].as_str()? {
        "folders" => "Folders",
        "images" | "reveal" | "overlay" | "blink" | "difference" => "Images",
        "files" | "unified" | "merge" | "edit" => "Files",
        _ => return None,
    };
    let name = |i: usize| -> Option<String> {
        let saved = value["paths"][i].as_str()?;
        if saved.len() > 3 * 4096 + 7 || saved.contains('\0') {
            return None;
        }
        let path = if saved.starts_with("file:///") && !saved.contains(['\n', '\r']) { olo_kit::files::uri_list_paths(saved).pop()? } else { std::path::PathBuf::from(saved) };
        if !path.is_absolute() || path.components().any(|part| part == std::path::Component::ParentDir) {
            return None;
        }
        let leaf = path.file_name().map(|s| s.to_string_lossy()).unwrap_or_else(|| "/".into());
        let clean = |s: &str| s.chars().filter(|c| !c.is_control() && !matches!(*c,'\u{2028}'..='\u{202e}'|'\u{2066}'..='\u{2069}')).take(180).collect::<String>();
        let mut text = clean(&leaf);
        if let Some(rev) = value["revisions"][i].as_str().filter(|s| !s.is_empty()) {
            text.push_str(" · ");
            text.push_str(&clean(rev));
        }
        Some(text)
    };
    Some(Project::Comparison { mode, names: [name(0)?, name(1)?] })
}

pub fn quick_look(path: &Path, kind: Kind, cancel: &AtomicBool) -> Result<Body, String> {
    match read(path, kind, 1600, cancel) {
        Some(Project::Image(image, note)) => {
            let full = [image.width() as f32, image.height() as f32];
            Ok(Body::Image { image: olo_preview::load::color_image(image), full, note })
        }
        Some(Project::Comparison { mode, names }) => {
            let mut blocks = vec![Block::Heading(2, vec![Span { text: words::tr(mode).to_owned(), ..Default::default() }])];
            for (side, text) in ["Left", "Right"].into_iter().zip(names) {
                blocks.push(Block::Para(vec![Span { text: format!("{}  ", words::tr(side)), bold: true, ..Default::default() }, Span { text, ..Default::default() }]));
            }
            Ok(Body::Rich { blocks, note: kind.display_name().to_owned() })
        }
        None => Err(tr!("Tracker couldn’t read this project.").into()),
    }
}

pub fn summary(path: &Path, kind: Kind, cancel: &AtomicBool) -> Option<String> {
    match read(path, kind, 96, cancel)? {
        Project::Image(_, note) => Some(note),
        Project::Comparison { mode, names } => Some(format!("{} · {} ↔ {}", words::tr(mode), names[0], names[1])),
    }
}

pub fn thumbnail(path: &Path, kind: Kind, edge: u32) -> Option<(RgbaImage, String)> {
    match read(path, kind, edge, &AtomicBool::new(false))? {
        Project::Image(image, note) => Some((image, note)),
        Project::Comparison { mode, names } => {
            // The icons stand for the saved mode. Neither side is opened.
            let icon = match mode {
                "Folders" => "folder",
                "Images" => "image",
                _ => "text",
            };
            let px = (edge / 2).max(1);
            let mut tile = olo_xdg::load_icon(icon, px)?;
            if tile.premultiplied {
                for p in tile.rgba.chunks_exact_mut(4) {
                    let a = u32::from(p[3]);
                    if a > 0 && a < 255 {
                        for c in &mut p[..3] {
                            *c = ((u32::from(*c) * 255 + a / 2) / a).min(255) as u8;
                        }
                    }
                }
            }
            let icon = RgbaImage::from_raw(tile.width, tile.height, tile.rgba)?;
            let mut pair = RgbaImage::new(edge, px);
            image::imageops::overlay(&mut pair, &icon, 0, 0);
            image::imageops::overlay(&mut pair, &icon, i64::from(px), 0);
            Some((pair, format!("{} · {} ↔ {}", words::tr(mode), names[0], names[1])))
        }
    }
}
