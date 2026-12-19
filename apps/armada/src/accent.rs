//! A project's accent colour as the window shows it: a chip before the project's name (the
//! location field and its menu, the Helm's table and tiles) and a strip under the menu bar
//! of a window that shows the project. The host keeps the colour by its name
//! (`olo_armada_proto::project::ACCENTS`); a name this app doesn't know is drawn as no
//! colour and never sent back.

use olo_kit::{Bounds, Element, IntoElement, SharedString, Styled as _, canvas, point, px, style, theme};
use olo_theme::{Hue, Rgba};

/// The strip's height, in points: `(4 × scale)` rounded, in device pixels.
pub(crate) const STRIP: f32 = 4.0;

/// The hue a project's colour names; none for no colour, or one this app doesn't know.
pub(crate) fn hue(accent: Option<&str>) -> Option<Hue> {
    match accent? {
        "teal" => Some(Hue::Teal),
        "purple" => Some(Hue::Purple),
        "pink" => Some(Hue::Pink),
        _ => None,
    }
}

/// A colour's name as the window says it, in the person's language ("Teal").
pub(crate) fn said(hue: Hue) -> SharedString {
    olo_kit::words::tr(hue.name()).into()
}

/// A project's chip: its colour in this look and the colour's name, which agents read.
pub(crate) fn chip(accent: Option<&str>) -> Option<(Rgba, SharedString)> {
    let hue = hue(accent)?;
    Some((theme::palette().hue(hue), said(hue)))
}

/// The strip of colour `hue` across the top of whatever holds it: from its first row of
/// device pixels, `STRIP` points high in whole pixels, over what is drawn there. Agents read
/// it as a status named as New Project's pop-up is ("Accent colour"), the colour's name its
/// value: where the sidebar is put away, it alone shows the colour.
pub(crate) fn strip(hue: Hue) -> Element {
    let fill = theme::palette().hue(hue);
    // (Named as the kit names a labelled field: its label without its colon.)
    let name: SharedString = olo_kit::words::label_name(olo_kit::words::tr("Accent colour:")).to_owned().into();
    let colour = said(hue);
    let key = style::key(("accent-strip", fill, &colour));
    canvas(move |g, b| {
        let scale = g.scale_factor();
        let top = style::snap_coord(g, b.top());
        let high = px((STRIP * scale).round() / scale);
        let band = Bounds::from_corners(point(style::snap_coord(g, b.left()), top), point(style::snap_coord(g, b.right()), top + high));
        style::fill_rect(g, band, style::c(fill));
        g.agent(olo_kit::agent::Node { role: "Status", name: Some(name.clone()), value: Some(colour.clone()), bounds: band, enabled: true, ..Default::default() });
    })
    .paint_key(key)
    .absolute()
    .top_0()
    .left_0()
    .right_0()
    .h(px(STRIP))
    .into_element()
}
