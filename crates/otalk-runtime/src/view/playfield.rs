//! Validate game geometry and custom art before publishing a frame.

use super::{J, Node, Res, stop, too_much};

const MAX_SIZE: f64 = 65_536.;
const MAX_COORDINATE: f64 = 1_000_000.;
const SIDE: usize = 64;

fn coordinate(node: &Node, key: &str) -> bool {
    node.props.get(key).and_then(J::as_f64).is_some_and(|n| n.abs() <= MAX_COORDINATE)
}

fn dimension(node: &Node, key: &str, min: f64) -> bool {
    node.props.get(key).and_then(J::as_f64).is_some_and(|n| (min..=MAX_SIZE).contains(&n))
}

pub(super) fn world(node: &Node) -> Res<()> {
    if !dimension(node, "world_width", 1.) || !dimension(node, "world_height", 1.) {
        return stop("Give Playfield a world width and height between 1 and 65,536.");
    }
    if node.props.get("camera").is_some_and(|v| !v.is_null()) && !coordinate(node, "camera") {
        return stop("Keep the Playfield camera between -1,000,000 and 1,000,000.");
    }
    Ok(())
}

#[derive(Default)]
pub(super) struct Budget {
    sprites: usize,
    cells: usize,
}

impl Budget {
    pub(super) fn sprite(&mut self, node: &mut Node) -> Res<usize> {
        if self.sprites >= 512 {
            return too_much("A view can show at most 512 Sprites.");
        }
        self.sprites += 1;
        if !coordinate(node, "x") || !coordinate(node, "y") {
            return stop("Keep Sprite coordinates between -1,000,000 and 1,000,000.");
        }
        if !dimension(node, "w", 1. / 1024.) || !dimension(node, "h", 1. / 1024.) {
            return stop("Give Sprite a width and height between 1/1024 and 65,536.");
        }
        // Optional arguments can evaluate to none. The renderer chooses
        // the custom drawing path by the presence of the pixels property.
        for name in ["pixels", "palette"] {
            if node.props.get(name).is_some_and(J::is_null) {
                node.props.remove(name);
            }
        }
        let name = node.props.get("image").and_then(J::as_str).unwrap_or_default();
        if name.trim().is_empty() {
            return stop("Give the Sprite image a name.");
        }
        let (pixels, palette) = (node.props.get("pixels"), node.props.get("palette"));
        if pixels.is_none() && palette.is_none() {
            return match name {
                "sam" | "toaster" | "dune" | "shelf" | "ring" | "spark" | "toast" | "flag" => Ok(0),
                _ => stop("Use a built-in Sprite image or supply pixels and a palette."),
            };
        }
        let (Some(rows), Some(colors)) = (pixels.and_then(J::as_array), palette.and_then(J::as_array)) else {
            return stop("Give a custom Sprite both pixels and a palette.");
        };
        if !(1..=16).contains(&colors.len()) || !colors.iter().all(valid_color) {
            return stop("Give the Sprite palette 1 to 16 colors.");
        }
        let width = rows.first().and_then(J::as_str).map_or(0, str::len);
        if !(1..=SIDE).contains(&width) || rows.len() > SIDE {
            return stop("A Sprite image must be 1 to 64 pixels wide and 1 to 64 pixels tall.");
        }
        let cells = width * rows.len();
        if self.cells + cells > 32_768 {
            return too_much("A view can use at most 32,768 Sprite pixels, including transparent pixels.");
        }
        for row in rows {
            let Some(row) = row.as_str().filter(|s| s.len() == width) else {
                return stop("Use the same number of pixels in each Sprite row.");
            };
            for pixel in row.bytes() {
                if pixel != b'.' && !(pixel as char).to_digit(16).is_some_and(|i| (i as usize) < colors.len()) {
                    return stop("Each Sprite pixel must be a dot or a hexadecimal index into its palette.");
                }
            }
        }
        self.cells += cells;
        Ok(cells)
    }
}

fn valid_color(value: &J) -> bool {
    value.as_str().and_then(|s| s.strip_prefix('#')).is_some_and(|s| matches!(s.len(), 6 | 8) && s.bytes().all(|b| b.is_ascii_hexdigit()))
}
