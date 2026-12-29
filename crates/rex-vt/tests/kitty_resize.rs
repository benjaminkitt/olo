//! Kitty placement geometry before the Rex renderer or texture cache sees it.
use olo_rex_vt::{GhosttyTerminal, ImagePlacement, RenderState};

fn screen() -> (GhosttyTerminal, RenderState) {
    let mut term = GhosttyTerminal::new(80, 24).unwrap();
    term.resize(80, 24, 8, 16).unwrap();
    (term, RenderState::new().unwrap())
}

fn capture(term: &GhosttyTerminal, state: &mut RenderState) -> Vec<ImagePlacement> {
    state.update(term).unwrap();
    let images = state.extract_image_placements().unwrap();
    state.clean().unwrap();
    for p in &images {
        let pixels = term.kitty_image_rgba(p.image_id).unwrap();
        assert_eq!(pixels.generation, p.image_generation);
        assert_eq!(pixels.rgba[..4], [17, 34, 51, 255]);
    }
    images
}

#[test]
fn kitty_cell_and_pixel_placements_survive_a_narrow_pane() {
    let (mut t, mut state) = screen();
    // The first image extends three cells past the narrow right edge.
    // The natural size of the second image reaches the last row.
    t.vt_write(b"\x1b[4;36H\x1b_Ga=T,q=2,f=24,s=1,v=1,i=7,c=6,r=2,C=1;ESIz\x1b\\");
    t.vt_write(format!("\x1b[23;3H\x1b_Ga=T,q=2,f=24,s=24,v=32,i=8,C=1;{}\x1b\\", "ESIz".repeat(24 * 32)).as_bytes());
    for cols in [80, 38, 110] {
        t.resize(cols, 24, 8, 16).unwrap();
        let mut images = capture(&t, &mut state);
        images.sort_by_key(|p| p.image_id);
        let geometry = images.iter().map(|p| (p.image_id, p.viewport_col, p.viewport_row, p.pixel_width, p.pixel_height)).collect::<Vec<_>>();
        assert_eq!(geometry, [(7, 35, 3, 48, 32), (8, 2, 22, 24, 32)], "width {cols} at {:?}", t.scrollbar());
    }
}

#[test]
fn kitty_worklist_png_stays_visible_before_and_after_redraw() {
    // An 8 by 1 RGB strip. The worklist sends an anonymous PNG and sets
    // only the width in columns. The terminal computes the row count.
    const PNG: &str = "iVBORw0KGgoAAAANSUhEUgAAAAgAAAABCAIAAABsYngUAAAADUlEQVR4nGMQVDLGigAm4QMxinefpgAAAABJRU5ErkJggg==";
    let (mut t, mut state) = screen();
    let geometry = |p: ImagePlacement| (p.viewport_col, p.viewport_row, p.grid_cols, p.pixel_width, p.pixel_height);
    let mut previous = None;
    for cols in [80, 38, 110] {
        t.resize(cols, 24, 8, 16).unwrap();
        if let Some(old) = previous {
            let images = capture(&t, &mut state);
            assert_eq!(images.len(), 1, "width {cols} before redraw");
            assert_eq!(geometry(images[0]), old, "width {cols} before redraw");
        }
        let width = cols - 2;
        t.vt_write(b"\x1b_Ga=d,d=A,q=2\x1b\\\x1b[H\x1b[2J\x1b[3JThe work\r\n\r\nPreview\r\n");
        t.vt_write(format!("\x1b_Ga=T,f=100,q=2,c={width},m=0;{PNG}\x1b\\\r\n").as_bytes());
        let images = capture(&t, &mut state);
        assert_eq!(images.len(), 1, "width {cols} after redraw");
        let p = images[0];
        assert_eq!((p.viewport_col, p.viewport_row, p.grid_cols), (0, 3, u32::from(width)));
        previous = Some(geometry(p));
    }
}

#[test]
fn kitty_scrollback_keeps_a_partially_visible_placement() {
    let (mut t, mut state) = screen();
    t.vt_write(b"\x1b_Ga=T,q=2,f=24,s=1,v=1,i=9,c=4,r=3,C=1;ESIz\x1b\\\x1b[24;1H\r\n");
    for cols in [80, 38, 110] {
        t.resize(cols, 24, 8, 16).unwrap();
        for (top, row) in [(false, -1), (true, 0), (false, -1)] {
            if top {
                t.scroll_to_top().unwrap();
            } else {
                t.scroll_to_bottom().unwrap();
            }
            let images = capture(&t, &mut state);
            assert_eq!(images.len(), 1, "width {cols}, viewport {:?}, wanted row {row}", t.scrollbar());
            let p = images[0];
            assert_eq!((p.image_id, p.viewport_row, p.grid_rows), (9, row, 3));
        }
    }
}

#[test]
fn kitty_placeholder_follows_the_cell_across_a_soft_wrap() {
    let (mut t, mut state) = screen();
    t.vt_write(b"\x1b_Ga=T,q=2,f=24,s=1,v=1,i=42,U=1,c=1,r=1;ESIz\x1b\\");
    t.vt_write(&[b'x'; 45]);
    // Foreground RGB holds the image ID. Both combining marks encode zero.
    t.vt_write("\x1b[38;2;0;0;42m\u{10eeee}\u{305}\u{305}\x1b[0m".as_bytes());
    for (cols, col, row) in [(80, 45, 0), (38, 7, 1), (110, 45, 0)] {
        t.resize(cols, 24, 8, 16).unwrap();
        let images = capture(&t, &mut state);
        assert_eq!(images.len(), 1, "width {cols}, viewport {:?}", t.scrollbar());
        let p = images[0];
        assert_eq!((p.image_id, p.viewport_col, p.viewport_row), (42, col, row), "width {cols}");
    }
}

#[test]
fn kitty_restores_existing_and_new_placements_after_missing_cell_sizes() {
    let (mut t, mut state) = screen();
    t.vt_write(b"\x1b[2;2H\x1b_Ga=T,q=2,f=24,s=1,v=1,i=11,c=6,r=2,C=1;ESIz\x1b\\");
    let initial = capture(&t, &mut state);
    assert_eq!(initial.len(), 1);

    // An older peer can report the grid alone. The view supplies the
    // dimensions on its next layout, without changing the grid again.
    t.resize(38, 24, 0, 0).unwrap();
    t.vt_write(b"\x1b[6;2H\x1b_Ga=T,q=2,f=24,s=1,v=1,i=12,c=5,r=3,C=1;ESIz\x1b\\");
    let interim = capture(&t, &mut state);
    let pending = state.image_placements_generation();

    for cols in [38, 110] {
        t.resize(cols, 24, 8, 16).unwrap();
        let images = capture(&t, &mut state);
        let generation = state.image_placements_generation();
        if images != interim {
            assert_ne!(generation, pending, "the placement cache needs a new generation");
        }
        let mut geometry = images.iter().map(|p| (p.image_id, p.viewport_col, p.viewport_row, p.pixel_width, p.pixel_height)).collect::<Vec<_>>();
        geometry.sort_unstable();
        assert_eq!(geometry, [(11, 1, 1, 48, 32), (12, 1, 5, 40, 48)], "width {cols} at generation {generation}");
    }
}
