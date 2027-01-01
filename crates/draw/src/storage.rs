//! All disk access runs on a worker. Save uses the file version read by
//! Open or confirmed in the Save panel, including for SVG exports.

use std::{
    fmt::Write as _,
    io::{self, Read},
    path::Path,
    sync::atomic::{AtomicBool, Ordering},
};

use olo_kit::files::{
    Identity,
    entry::{Entry, Refused, System},
};

use super::{
    document::{Board, Drawing, Kind, arrowhead},
    formats,
    paths::{Contour, midpoint},
};

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Output {
    Drawing,
    Svg,
    Png,
    Pdf,
}

pub const MAX_BYTES: u64 = 32 << 20;

pub fn cancelled(stop: &AtomicBool) -> io::Result<()> {
    if stop.load(Ordering::Acquire) { Err(io::ErrorKind::Interrupted.into()) } else { Ok(()) }
}

pub fn read(path: &Path, stop: &AtomicBool) -> io::Result<(Vec<u8>, Identity)> {
    cancelled(stop)?;
    let entry = Entry::open_to_read(path)?.ok_or(io::ErrorKind::NotFound)?;
    let file = entry.read_file()?;
    let id = Identity::of(&file.metadata()?);
    let mut bytes = Vec::new();
    if id.size <= MAX_BYTES {
        (&file).take(MAX_BYTES + 1).read_to_end(&mut bytes)?;
    }
    cancelled(stop)?;
    if id.size > MAX_BYTES || bytes.len() as u64 > MAX_BYTES {
        return Err(io::Error::other(olo_kit::tr!("Draw can open files up to 32 MiB.")));
    }
    if id != Identity::of(&file.metadata()?) || id.size != bytes.len() as u64 {
        return Err(io::Error::other(olo_kit::tr!("The file changed while Draw was reading it. Open it again.")));
    }
    Ok((bytes, id))
}

pub fn parse(bytes: &[u8]) -> io::Result<Drawing> {
    let drawing: Drawing = serde_json::from_slice(bytes).map_err(|_| io::Error::other(olo_kit::tr!("Choose a drawing saved by Draw (.olodraw).")))?;
    if !drawing.valid() {
        return Err(io::Error::other(olo_kit::tr!("Draw can’t open this version of the document or read all its shapes.")));
    }
    Ok(drawing)
}

pub fn open(path: &Path, stop: &AtomicBool) -> io::Result<(Drawing, Identity)> {
    let (bytes, id) = read(path, stop)?;
    let drawing = parse(&bytes)?;
    formats::prepare(&drawing, stop)?;
    Ok((drawing, id))
}

pub fn save(drawing: &Drawing, path: &Path, replace: Option<Identity>, output: Output, stop: &AtomicBool) -> io::Result<Identity> {
    cancelled(stop)?;
    if !drawing.valid() {
        return Err(io::Error::other(olo_kit::tr!("The drawing contains a shape that can’t be saved.")));
    }
    formats::prepare(drawing, stop)?;
    let data = match output {
        Output::Drawing => serde_json::to_vec(drawing)?,
        Output::Svg => svg(drawing, true, true).into_bytes(),
        Output::Png => formats::png(drawing, false, stop)?,
        Output::Pdf => super::pdf::export(drawing, stop)?,
    };
    if output == Output::Drawing && data.len() as u64 > MAX_BYTES {
        return Err(io::Error::other(olo_kit::tr!("This drawing exceeds the 32 MiB limit.")));
    }
    let entry = if replace.is_some() {
        let entry = Entry::open(path)?.ok_or(io::ErrorKind::NotFound)?;
        if !entry.writable() {
            return Err(io::Error::other(olo_kit::tr!("Draw can’t write to this file. Use Save As to choose another name.")));
        }
        entry
    } else {
        Entry::leaf(path.parent().ok_or(io::ErrorKind::InvalidInput)?, path.file_name().ok_or(io::ErrorKind::InvalidInput)?)?
    };
    cancelled(stop)?;
    let mut draft = entry.draft(if replace.is_some() { 0o600 } else { 0o666 })?;
    draft.write(&data)?;
    let id = draft.seal(None)?;
    cancelled(stop)?;
    match replace {
        Some(previous) => entry.replace(draft, &previous, &System),
        None => entry.put_new(draft, &System),
    }
    .map_err(|reason| match reason {
        Refused::Failed { error, .. } => error,
        Refused::Taken | Refused::Changed { .. } => io::Error::other(olo_kit::tr!("The file changed on disk. Choose another name to keep both versions.")),
        Refused::Unfinished { displaced, .. } => io::Error::other(olo_kit::tr!("The file changed during the save. Check “{}” before saving again.", entry.folder().join(displaced).display())),
        _ => io::Error::other(olo_kit::tr!("Draw couldn’t save the file safely here. Choose another folder.")),
    })?;
    Ok(id)
}

fn color([r, g, b]: [u8; 3]) -> String {
    format!("#{r:02x}{g:02x}{b:02x}")
}

pub fn font_attribute(family: &str, mono: bool) -> String {
    let fallback = if mono { "monospace" } else { "sans-serif" };
    let escaped = escape(family).replace('"', "&quot;").replace('\\', "\\\\").replace('\'', "\\'");
    format!("'{escaped}', {fallback}")
}

fn path_data(curves: &[Contour]) -> String {
    let mut data = String::new();
    for c in curves {
        if let Some(k) = c.nodes.first() {
            let _ = write!(&mut data, "M {} {} ", k.p.x, k.p.y);
        }
        for (a, b) in c.edges() {
            if a.outgoing == a.p && b.incoming == b.p {
                let _ = write!(&mut data, "L {} {} ", b.p.x, b.p.y);
            } else {
                let _ = write!(&mut data, "C {} {}, {} {}, {} {} ", a.outgoing.x, a.outgoing.y, b.incoming.x, b.incoming.y, b.p.x, b.p.y);
            }
        }
        if c.closed {
            data.push('Z');
        }
    }
    data
}

pub fn escape(s: &str) -> String {
    s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;")
}

/// Preserve editable text in SVG. The renderer uses the actual glyph
/// outlines for variable weight faces before it places them on a page.
pub fn svg(board: &Board, paper: bool, measured: bool) -> String {
    scene(board, paper, measured, false)
}
pub fn rendered_scene(board: &Board, paper: bool, measured: bool) -> String {
    scene(board, paper, measured, true)
}

fn scene(board: &Board, paper: bool, measured: bool, outline: bool) -> String {
    let (width, height) = (board.width, board.height);
    let mut out = format!(r#"<svg xmlns="http://www.w3.org/2000/svg" xmlns:xlink="http://www.w3.org/1999/xlink" width="{width}" height="{height}" viewBox="0 0 {width} {height}">"#);
    if paper {
        out.push_str(r#"<rect width="100%" height="100%" fill="white"/>"#);
    }
    for (i, o) in board.objects.iter().enumerate() {
        if !board.visible(i) {
            continue;
        }
        let line = o.kind.line();
        let route = if line { board.route(o) } else { Vec::new() };
        let mut fill = if line { "none".to_owned() } else { o.ink.fill().map(color).unwrap_or_else(|| "none".into()) };
        if !line
            && o.ink.filled
            && let Some(end) = o.ink.gradient
        {
            let _ = write!(
                &mut out,
                r#"<defs><linearGradient id="g{i}" x1="0%" y1="0%" x2="0%" y2="100%"><stop offset="0" stop-color="{fill}"/><stop offset="1" stop-color="{}"/></linearGradient></defs>"#,
                color(end)
            );
            fill = format!("url(#g{i})");
        }
        let stroke = color(o.ink.stroke());
        let width = o.ink.width;
        let dash = if o.ink.dashed && width > 0 { format!(r#" stroke-dasharray="{} {}""#, u16::from(width) * 3, u16::from(width) * 2) } else { String::new() };
        let rule = if o.ink.nonzero { "nonzero" } else { "evenodd" };
        let attrs = format!(r#"fill="{fill}" fill-rule="{rule}" stroke="{stroke}" stroke-width="{width}"{dash}"#);
        let center = if line { midpoint(&route) } else { o.center() };
        let frame = o.frame();
        let _ = write!(&mut out, r#"<g opacity="{}">"#, f32::from(o.ink.opacity) / 100.);
        if o.ink.shadow && o.kind != Kind::Text {
            let curves = if line { vec![Contour::poly(route.iter().copied(), false)] } else { o.contours() };
            let face = if line || (!o.ink.filled && o.kind != Kind::Image) { "none" } else { "black" };
            let _ = write!(&mut out, r#"<path transform="translate(4 5)" opacity="0.216" fill="{face}" fill-rule="{rule}" stroke="black" stroke-width="{width}" d="{}"/>"#, path_data(&curves));
        }
        match o.kind {
            Kind::Text => {}
            Kind::Image => {
                if let Some(pic) = &o.image {
                    let _ = write!(
                        &mut out,
                        r#"<image transform="rotate({} {} {})" x="{}" y="{}" width="{}" height="{}" preserveAspectRatio="none" xlink:href="data:image/png;base64,{}"/>"#,
                        o.angle,
                        center.x,
                        center.y,
                        frame.0.x,
                        frame.0.y,
                        frame.size().x,
                        frame.size().y,
                        pic.png
                    );
                }
            }
            Kind::Line | Kind::Arrow | Kind::Elbow => {
                if let [a, b] = &route[..] {
                    let _ = writeln!(&mut out, r#"<line x1="{}" y1="{}" x2="{}" y2="{}" {attrs}/>"#, a.x, a.y, b.x, b.y);
                } else {
                    let _ = write!(&mut out, r#"<path d="{}" {attrs}/>"#, path_data(&[Contour::poly(route.iter().copied(), false)]));
                }
                if o.kind.connector()
                    && width > 0
                    && let [.., a, b] = &route[..]
                {
                    let data = path_data(&[Contour::poly(arrowhead(*a, *b, width), true)]);
                    let _ = write!(&mut out, r#"<path d="{data}" fill="{stroke}"/>"#);
                }
            }
            _ => {
                let _ = write!(&mut out, r#"<path d="{}" {attrs}/>"#, path_data(&o.contours()));
            }
        }
        if !o.label.is_empty() {
            let label = escape(&o.label);
            let ink = color(o.ink.text(o.kind));
            let font = font_attribute(o.text.family(), o.text.mono);
            let weight = o.text.weight();
            let italic = if o.text.italic { "italic" } else { "normal" };
            let room = o.label_room();
            let (align, x) = match if line { 0 } else { o.text.align } {
                -1 => ("start", center.x - room.x * 0.5),
                1 => ("end", center.x + room.x * 0.5),
                _ => ("middle", center.x),
            };
            let size = if measured { o.label_size() } else { o.nominal().min(room.y).min(room.x / (o.label.chars().count() as f32 * 0.6)) };
            if line {
                let w = if measured { f32::from(olo_kit::style::text_width(o.label.clone(), size, o.text.font())) } else { o.label.chars().count() as f32 * size * 0.6 } + 6.;
                let _ = write!(&mut out, r#"<rect x="{}" y="{}" width="{w}" height="{}" fill="white"/>"#, center.x - w * 0.5, center.y - size * 0.7, size * 1.4);
            }
            let turn = if o.angle == 0. { String::new() } else { format!(r#" transform="rotate({} {} {})""#, o.angle, center.x, center.y) };
            if outline
                && (weight != 400 || !o.text.family.is_empty())
                && let Some((curves, advance)) = formats::Label::for_object(o).shaped()
            {
                let width = size * advance;
                let cx = match align {
                    "start" => x + width * 0.5,
                    "end" => x - width * 0.5,
                    _ => x,
                };
                let _ = write!(&mut out, r#"<g{turn}><path transform="translate({cx} {}) scale({size})" fill="{ink}" d="{}"/></g>"#, center.y, path_data(&curves));
            } else {
                let _ = write!(
                    &mut out,
                    r#"<text id="label-{i}"{turn} x="{x}" y="{}" xml:space="preserve" text-anchor="{align}" dominant-baseline="central" font-family="{font}" font-weight="{weight}" font-style="{italic}" font-size="{size}" fill="{ink}">{label}</text>"#,
                    center.y
                );
            }
        }
        out.push_str("</g>\n");
    }
    out.push_str("</svg>\n");
    out
}
