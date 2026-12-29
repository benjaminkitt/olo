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

use super::document::{Drawing, HEIGHT, Kind, Pt, WIDTH, arrowhead};

const MAX_BYTES: u64 = 1 << 20;

fn cancelled(stop: &AtomicBool) -> io::Result<()> {
    if stop.load(Ordering::Acquire) { Err(io::ErrorKind::Interrupted.into()) } else { Ok(()) }
}

pub fn open(path: &Path, stop: &AtomicBool) -> io::Result<(Drawing, Identity)> {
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
        return Err(io::Error::other(olo_kit::tr!("Draw can open drawings up to 1 MiB.")));
    }
    if id != Identity::of(&file.metadata()?) || id.size != bytes.len() as u64 {
        return Err(io::Error::other(olo_kit::tr!("The file changed while Draw was reading it. Open it again.")));
    }
    let drawing: Drawing = serde_json::from_slice(&bytes).map_err(|_| io::Error::other(olo_kit::tr!("Choose a drawing saved by Draw (.olodraw).")))?;
    if !drawing.valid() {
        return Err(io::Error::other(olo_kit::tr!("Draw can’t open this version of the document or read all its shapes.")));
    }
    Ok((drawing, id))
}

pub fn save(drawing: &Drawing, path: &Path, replace: Option<Identity>, export: bool, stop: &AtomicBool) -> io::Result<Identity> {
    cancelled(stop)?;
    if !drawing.valid() {
        return Err(io::Error::other(olo_kit::tr!("The drawing contains a shape that can’t be saved.")));
    }
    let data = if export { svg(drawing).into_bytes() } else { serde_json::to_vec(drawing)? };
    if !export && data.len() as u64 > MAX_BYTES {
        return Err(io::Error::other(olo_kit::tr!("This drawing exceeds the 1 MiB limit.")));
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

fn polygon(svg: &mut String, points: &[Pt], attrs: &str) {
    let _ = write!(svg, "<polygon {attrs} points=\"");
    for p in points {
        let _ = write!(svg, "{},{} ", p.x, p.y);
    }
    svg.push_str("\"/>\n");
}

fn svg(drawing: &Drawing) -> String {
    let mut svg = format!(
        r#"<svg xmlns="http://www.w3.org/2000/svg" width="{WIDTH}" height="{HEIGHT}" viewBox="0 0 {WIDTH} {HEIGHT}">
<rect width="100%" height="100%" fill="white"/>
"#
    );
    for o in &drawing.objects {
        let stroke = color(o.ink.stroke());
        let fill = o.ink.fill().map(color).unwrap_or_else(|| "none".into());
        let width = o.ink.width;
        let attrs = format!(r#"fill="{fill}" stroke="{stroke}" stroke-width="{width}""#);
        let c = o.center();
        let r = o.radius();
        match o.kind {
            Kind::Rectangle => {
                let a = o.bounds()[0];
                let _ = writeln!(svg, r#"<rect x="{}" y="{}" width="{}" height="{}" {attrs}/>"#, a.x, a.y, 2. * r.x, 2. * r.y);
            }
            Kind::Ellipse => {
                let _ = writeln!(svg, r#"<ellipse cx="{}" cy="{}" rx="{}" ry="{}" {attrs}/>"#, c.x, c.y, r.x, r.y);
            }
            Kind::Diamond => polygon(&mut svg, &o.outline(), &attrs),
            Kind::Text => {}
            Kind::Line | Kind::Arrow => {
                let [a, b] = drawing.ends(o);
                let _ = writeln!(svg, r#"<line x1="{}" y1="{}" x2="{}" y2="{}" {attrs}/>"#, a.x, a.y, b.x, b.y);
                if o.kind == Kind::Arrow {
                    polygon(&mut svg, &arrowhead(a, b, width), &format!(r#"fill="{stroke}""#));
                }
            }
        }
        if !o.label.is_empty() {
            let label = o.label.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;");
            let ink = color(o.ink.text(o.kind));
            let _ = writeln!(
                svg,
                r#"<text x="{}" y="{}" xml:space="preserve" text-anchor="middle" dominant-baseline="central" font-family="Noto Sans, sans-serif" font-size="{}" fill="{ink}">{label}</text>"#,
                c.x,
                c.y,
                o.label_size()
            );
        }
    }
    svg.push_str("</svg>\n");
    svg
}
