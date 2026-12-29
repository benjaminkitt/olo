//! Fit the current layer inside the space left after the window's bars.
//! Keep the server's tree and zoom state intact across local resizes.

use olo_rex_client::{LayoutNode, SplitNode};

pub(super) fn header(model: Option<&crate::settings::otalk::SettingsModel>) -> f32 {
    if model.is_some_and(|model| model.text("client.setting.interface.panes.density") == "comfortable") { olo_kit::metrics::CONTROL_HEIGHT } else { crate::settings::PANE_HEADER }
}

/// A header can still include Close at this width.
pub(super) const WITH_CLOSE: f32 = 140.0;

#[derive(Clone, Copy)]
pub(super) struct Minimum {
    width: f32,
    height: f32,
    line: f32,
}

impl Minimum {
    pub(super) fn fits(self, (width, height): (f32, f32)) -> bool {
        width >= self.width && height >= self.height
    }

    pub(super) fn for_height(cell: (f32, f32), pad: (f32, f32), header: f32, scale: f32, available: f32) -> Self {
        let regular = Self::new(cell, pad, header, scale);
        if header > 0. && available < regular.height { Self::new(cell, pad, 0., scale) } else { regular }
    }

    pub(super) fn new(cell: (f32, f32), pad: (f32, f32), header: f32, scale: f32) -> Self {
        // Metrics::grid_size clamps to two columns and one row even if
        // there is no space to draw them. Check the space before splitting.
        let width = 2. * (pad.0 + cell.0);
        let above = if header > 0. { header } else { pad.1 };
        Self { width: if header > 0. { width.max(WITH_CLOSE) } else { width }, height: above + pad.1 + cell.1, line: 1. / scale }
    }
}

#[derive(Clone, Copy)]
pub(super) struct Area {
    pub width: f32,
    pub height: f32,
    line: f32,
    stack: bool,
}

impl Area {
    /// Prefer the usual narrow-window stack. A short window can have room
    /// side by side instead. If neither fits, show this layer's focused pane.
    pub(super) fn fit(tree: &LayoutNode, width: f32, height: f32, minimum: Option<Minimum>) -> Option<Self> {
        let mut area = Self { width, height, line: 1., stack: true };
        if let Some(minimum) = minimum {
            area.line = minimum.line;
            if !area.fits(tree, minimum) {
                area.stack = false;
                if !area.fits(tree, minimum) {
                    return None;
                }
            }
        }
        Some(area)
    }

    fn fits(self, tree: &LayoutNode, min: Minimum) -> bool {
        if self.width < min.width || self.height < min.height {
            return false;
        }
        let Some(split) = &tree.split else { return true };
        let (_, _, before, after) = self.parts(split);
        before.fits(&split.before, min) && after.fits(&split.after, min)
    }

    pub(super) fn parts(self, split: &SplitNode) -> (bool, f32, Self, Self) {
        let horizontal = split.direction.is_horizontal() && (!self.stack || self.width >= 540.);
        let ratio = if split.ratio > 0. && split.ratio < 1. { split.ratio as f32 } else { 0.5 };
        let child = |share| if horizontal { Self { width: (self.width - self.line) * share, ..self } } else { Self { height: (self.height - self.line) * share, ..self } };
        (horizontal, ratio, child(ratio), child(1. - ratio))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use olo_rex_client::SplitDirection::{Horizontal, Vertical};

    fn pane(id: &str) -> LayoutNode {
        LayoutNode { rect: [0.; 4], block_id: Some(id.into()), split: None }
    }

    fn split(direction: olo_rex_client::SplitDirection, ratio: f64, before: LayoutNode, after: LayoutNode) -> LayoutNode {
        LayoutNode { rect: [0.; 4], block_id: None, split: Some(SplitNode { split_id: "split".into(), direction, ratio, before: Box::new(before), after: Box::new(after) }) }
    }

    #[test]
    fn short_splits_give_the_last_visible_terminal_row_priority_over_headers() {
        let pair = split(Horizontal, 0.5, pane("first"), pane("second"));
        for scale in [1., 1.25, 1.5, 1.75, 2.] {
            let minimum = |h| Minimum::for_height((8., 16.), (6., 5.), 24., scale, h);
            assert!(minimum(45.).fits((160., 45.)));
            assert!(!minimum(45.).fits((160., 44.)));
            assert!(!minimum(45.).fits((139., 45.)));
            assert!(Area::fit(&pair, 346., 26., Some(minimum(26.))).is_some());
            assert!(Area::fit(&pair, 346., 25., Some(minimum(25.))).is_none());
        }
    }

    #[test]
    fn short_windows_keep_all_three_demo_panes_and_growing_tall_restores_the_stack() {
        let tree = split(Horizontal, 0.54, pane("build"), split(Vertical, 0.56, pane("agent"), pane("shell")));
        let root = tree.split.as_ref().unwrap();
        for scale in [1., 1.25, 1.5, 1.75, 2.] {
            let min = Minimum::new((7., 17.), (16., 6.), 24., scale);
            for width in [360., 408.] {
                // At 220 pt the menu, tabs and status leave 139 pt for the layer.
                let area = Area::fit(&tree, width, 139., Some(min)).unwrap();
                let (row, _, left, right) = area.parts(root);
                assert!(row);
                let (_, _, top, bottom) = right.parts(root.after.split.as_ref().unwrap());
                for part in [left, top, bottom] {
                    assert!(part.width >= WITH_CLOSE && part.height >= 24. + 6. + 17.);
                }
                assert!(!Area::fit(&tree, width, 479., Some(min)).unwrap().parts(root).0);
                assert!(!Area::fit(&tree, width, 139., None).unwrap().parts(root).0);
            }
        }
    }

    #[test]
    fn fit_accounts_for_the_pixel_divider_and_current_header_padding_and_font() {
        let tree = split(Vertical, 0.5, pane("a"), pane("b"));
        let fit = |h, row, pad, header, scale| Area::fit(&tree, 360., h, Some(Minimum::new((7., row), (16., pad), header, scale))).is_some();
        assert!(fit(95., 17., 6., 24., 1.));
        assert!(!fit(94.5, 17., 6., 24., 1.));
        assert!(fit(94.5, 17., 6., 24., 2.));
        assert!(!fit(95., 18., 6., 24., 1.));
        assert!(!fit(95., 17., 7., 24., 1.));
        assert!(fit(91., 17., 6., 22., 1.));
        assert!(fit(59., 17., 6., 0., 1.));
        assert!(!fit(58.5, 17., 6., 0., 1.));
    }
}
