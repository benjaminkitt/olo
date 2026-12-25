//! A keyboard with what a layout's keys type written on them, drawn as the
//! typing tutor's (typing_tutor.rs), without its space bar's row, its
//! fingers and their colours. Nothing in it takes a click.

use olo_kit::{Bounds, FontWeight, IntoElement, Painter, Styled as _, agent, canvas, point, px, size, style};
use olo_protocol::letters::{BESIDE_SHIFT, BESIDE_Z, Typed, Types, YEN, needs_key_beside_z, us_key};

use crate::typing_tutor::{WIDE, rows};

/// How tall it is: its four rows, and a frame.
pub const PICTURE: f32 = 128.0;
/// How far one key is from the next, and one row.
const KEY: f32 = 30.0;
const ROW: f32 = 29.0;
/// A key's face.
const TALL: f32 = 27.0;
/// From its edge to the first row.
const ABOVE: f32 = 7.0;
/// What a key types with Shift, over what it types alone.
const SHIFTED_SIZE: f32 = 9.0;

/// A key: what it types alone and with Shift, or None for one that types
/// nothing (Tab, Shift). How wide it is, in quarters of a key.
#[derive(Hash)]
struct Key {
    types: Option<(Option<char>, Option<char>)>,
    quarters: u16,
}

/// What to write on a key: its capital alone where Shift types that, else
/// both. A key that waits for a letter has its accents.
fn written([alone, shifted]: [Types; 2]) -> (Option<char>, Option<char>) {
    match (alone.shown(), shifted.shown()) {
        // (Turkish has İ over i, and I over ı.)
        (Some(c), Some(up)) if up != c && (c.to_uppercase().eq([up]) || up.to_lowercase().next() == Some(c)) => (Some(up), None),
        (alone, shifted) => (alone, shifted.filter(|_| shifted != alone)),
    }
}

/// The keys of a layout that a US keyboard hasn't: the one left of Z where
/// it types what no other does, and Brazil's and Japan's where they type
/// what none of the others drawn does.
fn beyond_us(typed: &Typed) -> Vec<u32> {
    let mut drawn: Vec<u32> = typed.iter().map(|(key, _)| *key).filter(|key| ![BESIDE_Z, BESIDE_SHIFT, YEN].contains(key)).collect();
    let mut more: Vec<u32> = needs_key_beside_z(typed).then_some(BESIDE_Z).into_iter().collect();
    drawn.extend(&more);
    let types = |keys: &[u32]| typed.iter().filter(|(key, _)| keys.contains(key)).flat_map(|(_, t)| t.iter().filter_map(|t| t.shown())).collect::<Vec<_>>();
    let there = types(&drawn);
    // (Japan's two both have \, which neither would be drawn for if each
    // were measured against the other.)
    more.extend([BESIDE_SHIFT, YEN].into_iter().filter(|key| types(&[*key]).iter().any(|c| !there.contains(c))));
    more
}

/// The keys of the four rows. With more keys than a US keyboard it is one
/// of those with a tall Return, and the key over that on a US keyboard is
/// beside it. The keys beside them make room, so each row stays as wide as
/// it was. Blank keys where there is no layout to show.
fn keys(typed: Option<&Typed>) -> [Vec<Key>; 4] {
    let key = |key: u32| {
        let types = typed.and_then(|t| t.iter().find(|(k, _)| *k == key)).map_or([Types::Nothing; 2], |(_, t)| *t);
        Key { types: Some(written(types)), quarters: 4 }
    };
    let plain = |quarters| Key { types: None, quarters };
    let [numbers, top, home, bottom, _] = rows().map(|row| -> Vec<Key> {
        let of = |c| us_key(c).map(key);
        row.into_iter().map(|(c, _, wide)| c.and_then(of).unwrap_or(plain((wide * 4.0) as u16))).collect()
    });
    let mut keys = [numbers, top, home, bottom];
    let more = typed.map(beyond_us).unwrap_or_default();
    let [numbers, top, home, bottom] = &mut keys;
    if !more.is_empty() {
        let beside_return = top.pop();
        top.push(plain(4));
        home.pop();
        home.extend(beside_return);
        home.push(plain(3));
    }
    for more in more {
        let key = key(more);
        match more {
            BESIDE_Z => drop(bottom.splice(0..1, [plain(5), key])),
            BESIDE_SHIFT => drop(bottom.splice(bottom.len() - 1.., [key, plain(5)])),
            _ => drop(numbers.splice(numbers.len() - 1.., [key, plain(2)])),
        }
    }
    keys
}

pub fn picture(typed: Option<&Typed>) -> impl IntoElement + use<> {
    let keys = keys(typed);
    let look = style::key(&keys);
    canvas(move |g, b| paint(g, b, &keys)).paint_key(look).w_full().h(px(PICTURE)).flex_shrink_0()
}

fn paint(g: &mut Painter, b: Bounds<olo_kit::Pixels>, keys: &[Vec<Key>; 4]) {
    let p = olo_kit::theme::palette();
    let r = style::snap(g, b);
    style::sunken(g, r, &p, false);
    style::fill_rect(g, style::inset(g, r, 2.0), style::shade(&p, p.panel_background, 0.94));
    let left = r.center().x - px(KEY * WIDE / 2.0);
    let (ink, dim) = (style::c(p.control_text), style::secondary_on(&p, p.control_background));
    for (i, row) in keys.iter().enumerate() {
        let top = r.top() + px(ABOVE + ROW * i as f32);
        let mut x = 0.0;
        let mut said = String::new();
        for key in row {
            let wide = f32::from(key.quarters) / 4.0;
            let k = style::snap(g, Bounds::new(point(left + px(x * KEY + 0.5), top), size(px(wide * KEY - 1.0), px(TALL))));
            x += wide;
            g.with_element_opacity(key.types.is_none().then_some(0.55), |g| {
                style::fill_rect(g, k, style::c(p.control_background));
                style::raised(g, k, &p);
            });
            let Some((Some(c), shifted)) = key.types else { continue };
            // (Two characters stand lower and higher than the letter on
            // the next key, as on a keyboard.)
            olo_kit::review::own_grid(g, k);
            let mut write = |c: char, down: f32, size: f32, weight, ink| {
                style::label(g, k.center().x, k.center().y + px(down), style::Align::Center, c.to_string(), size, style::ui_font(weight), ink);
            };
            write(c, if shifted.is_some() { 4.5 } else { 0.0 }, style::PLAIN_SIZE, FontWeight::MEDIUM, ink);
            if let Some(shifted) = shifted {
                write(shifted, -7.0, SHIFTED_SIZE, FontWeight::NORMAL, dim);
            }
            if !said.is_empty() {
                said.push(' ');
            }
            said.push(c);
        }
        if !said.is_empty() {
            g.agent(agent::Node::label(said, Bounds::new(point(left, top), size(px(KEY * WIDE), px(TALL)))));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Each character of Brazil's and Japan's keyboards is in the picture
    /// (without their own keys nobody finds / on the one or _ on the other),
    /// German has its key left of Z and no more, and the picture stays as
    /// wide as it was.
    #[test]
    fn the_picture_has_the_keys_of_other_keyboards() {
        for (layout, expected) in [
            ("us", ["`1234567890-=", "QWERTYUIOP[]\\", "ASDFGHJKL;'", "ZXCVBNM,./"]),
            ("de", ["^1234567890ß´", "QWERTZUIOPÜ+", "ASDFGHJKLÖÄ#", "<YXCVBNM,.-"]),
            ("br", ["'1234567890-=", "QWERTYUIOP´[", "ASDFGHJKLÇ~]", "\\ZXCVBNM,.;/"]),
            ("jp", ["1234567890-^\\", "QWERTYUIOP@[", "ASDFGHJKL;:]", "ZXCVBNM,./\\"]),
        ] {
            let typed = olo_kit::keyboard_layout(layout, "").unwrap_or_else(|| panic!("this computer has no layout {layout}"));
            let rows = keys(Some(&typed));
            let written = rows.each_ref().map(|row| row.iter().filter_map(|key| key.types?.0).collect::<String>());
            assert_eq!(written, expected, "{layout}");
            assert_eq!(rows.map(|row| row.iter().map(|key| key.quarters).sum::<u16>()), [(WIDE * 4.0) as u16; 4], "{layout}");
        }
    }
}
