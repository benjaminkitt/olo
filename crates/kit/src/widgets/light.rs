//! A status light: a small round dot before a line of words that says
//! how a thing stands (a host's connection, a service, a pool on a
//! host), in the look's own colours: on, waiting, down (something went
//! wrong: a square, its shape its own) and off (nothing wrong: not in
//! use). And three quarters of a ring in its place for a thing being done
//! now. Rex's windows had them first; Token
//! Manager's Hosts window is the second app to (2026-11-23), so they are
//! the kit's.

use olo_interface::{Element, Hsla, IntoElement as _, Styled as _, canvas, point, px};

use crate::{style, theme};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Light {
    On,
    Waiting,
    Down,
    Off,
}

impl Light {
    pub fn color(self, p: &olo_theme::Palette) -> Hsla {
        match self {
            Light::On => style::c(p.success),
            // (The look's orange: `warning` is made to be read as
            // text, and as a dot it was a brown hard to tell from red
            // at 1×.)
            Light::Waiting => {
                let raw = p.hue(olo_theme::Hue::Orange);
                if p.mode == olo_theme::ThemeMode::Dark {
                    style::c(raw)
                } else {
                    // (Darken light-mode orange enough to pass 3:1 non-text
                    // contrast against light panels without turning brown:
                    // Opus's look, 2026-11-25.)
                    style::c(olo_theme::readable(raw, p.panel_background, 3.2))
                }
            }
            Light::Down => style::c(p.failure),
            Light::Off => style::disabled_text(p),
        }
    }
}

/// How far across a status light is.
pub const LIGHT: f32 = 8.0;

/// A status light before a line of text: 8 points across and no wider
/// than it looks, so that its edge is the edge of what it is set under
/// (in a box of 10 it stood a point to the right of the label above
/// it); to be centred on the line beside it.
pub fn light(light: Light) -> Element {
    light_of(light, LIGHT)
}

/// The same light, `across` points across: before words set smaller
/// than a label's (a status bar's), in their proportion.
pub fn light_of(light: Light, across: f32) -> Element {
    canvas(move |g, b| paint(g, b.center(), across, light)).paint_key(style::key((light, across.to_bits()))).w(px(across)).h(px(across)).flex_shrink_0().into_any_element()
}

/// How wide the waiting light's ring is, and an amber ring's
/// ([`ring_of`]).
const AMBER_RING: f32 = 2.0;

/// A light, `across` points across, centred on `center`: a dot; the
/// waiting light a ring, hollow, its line [`AMBER_RING`] wide, so amber is
/// never told from green by its hue alone ("Amber vs green is
/// distinguished by hue alone, on an 8 pt dot … Draw both amber states as
/// a ring: 8 pt outer, 2 pt amber stroke, hollow centre": Opus 5.5's look
/// at Rex's Host window, 2026-11-27); the down light a square, so it is
/// told from the one on by its shape too, in grey and to an eye that
/// doesn't tell red from green ("Running and Failed are the same dot and
/// differ only in green vs red": Opus's look, 2026-11-29). For a light
/// drawn among an app's own drawing (a list's cell).
pub fn paint(g: &mut olo_interface::Painter, center: olo_interface::Point<olo_interface::Pixels>, across: f32, light: Light) {
    let color = light.color(&theme::palette());
    match light {
        Light::Waiting => style::ring_of_width(g, center, across, AMBER_RING, color),
        Light::Down => style::fill_rect(g, style::snap_centred(g, center, down_side(across), down_side(across)), color),
        _ => style::dot(g, center, across, color),
    }
}

/// The down light's square's side for a light `across` points across:
/// as much of it as a dot that wide has (seven eighths), so the square
/// is no louder than the dots beside it.
fn down_side(across: f32) -> f32 {
    (across * 0.875 * 2.0).round() / 2.0
}

/// A thing being done now, where a light would stand: three quarters of
/// a ring, `across` points across, in the neutral slate of what says how
/// far and nothing more (`style::neutral_bar`): not a light's colour (a
/// ring in the waiting light's orange, it was the waiting light to a
/// still eye: Opus's look, 2026-11-29; "in-progress marks use a neutral
/// ¾-arc", the design lessons). Still, as a light is: nothing turns.
pub fn busy_of(across: f32) -> Element {
    canvas(move |g, b| paint_busy(g, b.center(), across)).paint_key(style::key(("busy", across.to_bits()))).w(px(across)).h(px(across)).flex_shrink_0().into_any_element()
}

/// [`busy_of`]'s mark centred on `center`, among an app's own drawing:
/// its line as wide as the waiting light's ring, in whole device pixels,
/// open at its top right.
pub fn paint_busy(g: &mut olo_interface::Painter, center: olo_interface::Point<olo_interface::Pixels>, across: f32) {
    let s = g.scale_factor();
    let r = style::snap_centred(g, center, across, across);
    let line = (AMBER_RING * s).round().max(1.0) / s;
    let outer = r.size.width / 2.0;
    let quarter = std::f32::consts::FRAC_PI_2;
    // (From three o'clock round through the foot and the left to twelve.)
    g.paint_sector(r.center(), outer - px(line), outer, quarter, 3.0 * quarter, style::neutral_bar(&theme::palette()));
}

/// A thing finished, where a light would stand: a check `across` points
/// wide around `center`, as Rex's Activity draws an agent that is done.
/// Its shape tells it from a dot without its color. Its line is `line`
/// points in whole device pixels, so it stays sharp in a mark of 12
/// points or less, where [`style::check_mark`] is soft.
pub fn paint_check(g: &mut olo_interface::Painter, center: olo_interface::Point<olo_interface::Pixels>, across: f32, line: f32, ink: Hsla) {
    let s = g.scale_factor();
    let line = (line * s).round().max(1.0) / s;
    let r = style::snap_centred(g, center, across, across * 0.8);
    let mut path = olo_interface::PathBuilder::stroke(px(line));
    path.move_to(point(r.left(), r.top() + r.size.height * 0.52));
    path.line_to(point(r.left() + r.size.width * 0.38, r.bottom()));
    path.line_to(point(r.right(), r.top()));
    if let Ok(path) = path.build() {
        g.paint_path(path, ink);
    }
}

/// How long a [`paint_turning`] ring takes to go round once, in seconds.
const TURN: f64 = 1.2;

/// A thing being done that is seen happening, `across` points round
/// `center`: three quarters of a ring that turn once in 1.2 s over its
/// whole track drawn faint, in the neutral slate of a thing being done
/// (`style::neutral_bar`), its line 1.5 points in whole device pixels.
/// A working agent's mark (Rex's Activity, Armada's tree, its head and
/// its Fleet), a job running, a host's step under way. Still, it reads
/// as a ring, not a "c" ([`paint_busy`], which a word an agent wrote
/// about its work still has, says less: no track). By the kit's one
/// clock (`style::turned`), so all that turn in a window turn together;
/// it asks to be drawn again a tenth of a second on, which the window
/// does only while it can be seen (`Painter::paint_again_within`).
pub fn paint_turning(g: &mut olo_interface::Painter, center: olo_interface::Point<olo_interface::Pixels>, across: f32) {
    let c = style::snap_centred(g, center, across, across).center();
    let s = g.scale_factor();
    let line = (1.5 * s).round().max(1.0) / s;
    let outer = across / 2.0;
    let ink = style::neutral_bar(&theme::palette());
    let tau = std::f32::consts::TAU;
    // (Its whole track faint under the turning three quarters, so a still
    // frame reads as a ring, never a "c" beside Keep It Going's loop: both
    // looks of Rex's Wave 2A.)
    g.paint_sector(c, olo_interface::px(outer - line), olo_interface::px(outer), 0.0, tau, ink.opacity(0.3));
    g.paint_sector(c, olo_interface::px(outer - line), olo_interface::px(outer), style::turned(g, TURN) * tau, 1.5 * std::f32::consts::PI, ink);
    g.paint_again_within(0.1);
}

/// [`paint_turning`]'s ring as an element `across` points square.
pub fn turning_of(across: f32) -> Element {
    canvas(move |g, b| paint_turning(g, b.center(), across)).paint_key(style::key(("turning", across.to_bits()))).w(px(across)).h(px(across)).flex_shrink_0().into_any_element()
}

/// A ring in `light`'s colour, `across` points across: a thing not at
/// rest in that standing. In the off light's, one that waits its turn
/// behind a thing being done ([`busy_of`]: a row of steps of which one
/// runs), in the grey of what hasn't begun.
pub fn ring_of(light: Light, across: f32) -> Element {
    // (An amber one as the waiting light is: both amber states rings of
    // one weight.)
    let width = if light == Light::Waiting { AMBER_RING } else { 1.5 };
    canvas(move |g, b| style::ring_of_width(g, b.center(), across, width, light.color(&theme::palette())))
        .paint_key(style::key(("ring", light, across.to_bits())))
        .w(px(across))
        .h(px(across))
        .flex_shrink_0()
        .into_any_element()
}
