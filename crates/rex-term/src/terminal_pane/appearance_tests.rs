use super::*;
use std::time::Duration;

#[test]
fn marks_keep_their_shaped_offsets_when_a_cell_is_centered() {
    let mut anchor = CellAnchor::default();
    let at = |x, y| point(px(x), px(y));
    assert_eq!(anchor.place(0, at(12., 0.), || 29.), at(29., 0.));
    assert_eq!(anchor.place(0, at(18., 0.), || panic!("recentered the first mark")), at(35., 0.));
    assert_eq!(anchor.place(0, at(18., -4.5), || panic!("recentered the upper mark")), at(35., -4.5));
    assert_eq!(anchor.place(0, at(16., 3.), || panic!("recentered the lower mark")), at(33., 3.));
    assert_eq!(anchor.place(7, at(24., 0.), || 44.), at(44., 0.));
}

#[test]
fn ideographic_spaces_go_through_the_selected_fonts() {
    assert!(!wants_color_emoji("\u{3000}"));
    assert!(!wants_color_emoji("\u{2003}"));
    assert!(wants_color_emoji("😃"));
}

#[test]
fn wide_letters_use_the_selected_fallback_and_keycaps_stay_together() {
    for text in ["界", "한", "ア", "Ａ", "か\u{3099}"] {
        assert!(!wants_color_emoji(text), "sent {text:?} past the selected fonts");
    }
    for text in ["👩🏽‍💻", "🇯🇵", "1\u{20e3}", "1\u{fe0f}\u{20e3}", "✌🏽", "✌\u{fe0f}"] {
        assert!(wants_color_emoji(text), "split {text:?} from its emoji sequence");
    }
    assert!(!wants_color_emoji("✌"));
    assert!(!wants_color_emoji("1"));
}

fn edge_metrics(scale: f32) -> Metrics {
    Metrics {
        font_family: None,
        size: 12.,
        line_height: 1.,
        char_spacing: 0.,
        padding: (16., 6.),
        below_header: true,
        minimum_contrast: settings::MINIMUM_CONTRAST,
        bold_is_bright: false,
        style: PaneStyle::default(),
        cell: (10. / scale, 22. / scale),
        advance: 10. / scale,
        baseline: 17. / scale,
        row: 22. / scale,
        scale,
    }
}

#[test]
fn a_shifted_split_gives_the_tui_every_complete_cell_and_no_more() {
    for scale in [1.5, 1., 1.25, 1.75, 2.] {
        let mut m = edge_metrics(scale);
        for header in [true, false] {
            m.below_header = header;
            let inset = if header { m.padding.1 } else { 2. * m.padding.1 };
            for left in [722., 0., 366., 997.] {
                let width = |delta: f32| (left + 32. * scale + 800. + delta) / scale - left / scale;
                let height = |delta: f32| ((inset * scale).ceil() + 902. + delta) / scale;
                let grid = |dx, dy| m.grid_size(width(dx), height(dy), m.padding);
                assert_eq!(grid(0., 0.), (80, 41), "{scale}×, left {left}, header {header}");
                assert_eq!(grid(-1., -1.), (79, 40));
                assert_eq!(grid(1., 1.), (80, 41));
            }
        }
    }
}

#[test]
fn the_mouse_and_selection_agree_on_each_side_of_every_cell_edge() {
    for scale in [1., 1.25, 1.5, 1.75, 2.] {
        let m = edge_metrics(scale);
        let rect = Bounds::new(point(px(722. / scale), px(103. / scale)), size(px(848. / scale), px(911. / scale)));
        for i in 1_u16..40 {
            let offset = (10. * f32::from(i), 22. * f32::from(i));
            let x = (722. + 16. * scale + offset.0) / scale;
            let y = (103. + offset.1) / scale;
            for (p, expected, cell) in [(point(px(x), px(y)), offset, i), (point(px(x.next_down()), px(y.next_down())), (offset.0 - 1., offset.1 - 1.), i - 1)] {
                assert_eq!(m.pointer_pixels(rect, m.padding, p, -m.padding.1), expected, "{scale}×, {i}");
                assert_eq!(m.cell_at(rect, m.padding, p, -m.padding.1), (cell, cell));
            }
        }
    }
}

#[test]
fn selecting_from_the_first_pixel_after_a_border_excludes_the_border() {
    let m = edge_metrics(1.5);
    let rect = Bounds::new(point(px(722. / m.scale), px(0.)), size(px(848. / m.scale), px(911. / m.scale)));
    let at = |x: f32| m.cell_at(rect, m.padding, point(px(x), px(22. / m.scale)), -m.padding.1);
    // The first text cell starts at device pixel 722 + 24 + 10.
    let (col, row) = at(504.);
    assert_eq!(at(504_f32.next_down()), (0, 1));
    assert_eq!((col, row), (1, 1));
    let mut term = GhosttyTerminal::new(80, 41).unwrap();
    term.vt_write(format!("\x1b[?1049h\x1b[?2026h╭{}╮\r\n│Agent{}│\x1b[?2026l", "─".repeat(78), " ".repeat(73)).as_bytes());
    let mut state = olo_rex_vt::RenderState::new().unwrap();
    let mut frame = crate::frame::Frame::new();
    frame.capture(&mut state, &term).unwrap();
    assert_eq!(frame.rows[&frame.order[0]].row.cells[79].codepoint, u32::from('╮'));
    assert_eq!(frame.rows[&frame.order[1]].row.cells[79].codepoint, u32::from('│'));
    term.set_viewport_selection((col, u32::from(row)), (5, 1), false).unwrap();
    assert_eq!(term.selection_text().unwrap().as_deref(), Some("Agent"));
}

#[test]
fn kitty_animation_waits_for_the_remaining_interval_and_paints_the_last_change() {
    let view = PaneVisualState::default();
    let start = 1_803_912_000_000;
    assert_eq!(view.kitty_delay(1, start, Some(start + 80)), Some(80));
    assert_eq!(view.kitty_delay(1, start + 79, Some(start + 80)), Some(1));
    // The captured frame predates the tick. Request one fresh capture.
    assert_eq!(view.kitty_delay(1, start + 81, Some(start + 161)), Some(0));
    assert_eq!(view.kitty_delay(1, start + 82, Some(start + 161)), Some(79));
    assert_eq!(view.kitty_delay(1, start + 161, None), Some(0));
    assert_eq!(view.kitty_delay(1, start + 162, None), None);
    assert_eq!(view.kitty_delay(1, start + 200, Some(start + 240)), Some(40));
    assert_eq!(view.kitty_delay(2, start + 250, None), None);
    assert_eq!(view.kitty_delay(2, start + 300, Some(start + 290)), Some(0));
}

#[test]
fn rounded_fills_keep_the_same_straight_edges_as_flat_cells() {
    for scale in [1.0_f32, 1.25, 1.5, 1.75, 2.0] {
        for origin in [263., 73., -17., 0.] {
            let first = cell_start(origin, scale);
            let cell = (10. * scale).ceil() / scale;
            for offset in [0., 1., 3., 74., 77., 79.] {
                let start = (first + offset * cell) * scale;
                let flat = (origin + offset * cell) * scale;
                assert!((start - start.round()).abs() < 0.001);
                assert!(start.round() + 0.5 >= flat - 0.001 && start.round() - 0.5 < flat);
            }
        }
    }
    // At the color change in a five-cell selection on a 1.5× grid.
    assert_eq!(cell_start(263., 1.5) * 1.5 + 77. * 15., 1549.);
}

#[test]
fn isolated_edge_backgrounds_end_at_the_grid_boundary() {
    for scale in [1.0_f32, 1.25, 1.5, 1.75, 2.0] {
        let cw = (7.0 * scale).ceil() / scale;
        for (col, span) in [(0, 1), (79, 1), (78, 2), (79, 2)] {
            let (x, width) = background_span(col, span, 80, cw);
            assert_eq!((x * scale).round(), col as f32 * (7.0 * scale).ceil());
            assert_eq!(((x + width) * scale).round(), (col + span).min(80) as f32 * (7.0 * scale).ceil());
        }
    }
}

#[test]
fn cursor_strokes_follow_device_pixels_and_default_to_the_existing_shape() {
    let native = CursorLook::default();
    assert_eq!(native.radius(8., 17.), px(0.));
    for scale in [1., 1.25, 1.5, 1.75, 2.] {
        let line = 1. / scale;
        assert_eq!(native.stroke(line, 2.), (2., 1.));
        for width in [0.5, 1., 1.5, 2., 2.5, 3.] {
            let look = CursorLook { thickness: Some(width), rounded: true, ..native };
            let (drawn, alpha) = look.stroke(line, 2.);
            assert!((drawn * alpha * scale - width).abs() < 0.001);
            assert!(look.radius(drawn, 17.) <= px(drawn * 0.5));
        }
    }
}

#[test]
fn a_held_resize_quiets_the_trail_then_typing_starts_it_again() {
    let mut term = GhosttyTerminal::new(47, 39).unwrap();
    let mut state = olo_rex_vt::RenderState::new().unwrap();
    let mut frame = crate::frame::Frame::new();
    term.vt_write(&[b'X'; 52]);
    frame.capture(&mut state, &term).unwrap();
    let cursor = |frame: &crate::frame::Frame, term: &GhosttyTerminal, smooth| cursor_motion_at(frame.header.as_ref().unwrap().1.viewport_pos, smooth, frame, term);
    let track = effects::Track::default();
    let owner = frame.owner;
    let choice = Some((settings::CursorEffect::Comet, Duration::from_millis(180)));
    let trail = |ms, at| track.step(Duration::from_millis(ms), owner, at, choice, None).is_some();
    assert_eq!(cursor(&frame, &term, true), Some((5, 1)));
    assert!(!trail(0, cursor(&frame, &term, true)));
    term.resize(57, 39, 10, 22).unwrap();
    assert_eq!(cursor(&frame, &term, false), Some((5, 1)));
    assert_eq!(cursor(&frame, &term, true), None);
    assert!(!trail(1, cursor(&frame, &term, true)));

    frame.capture(&mut state, &term).unwrap();
    assert_eq!(cursor(&frame, &term, true), Some((52, 0)));
    assert!(!trail(151, cursor(&frame, &term, true)));
    term.vt_write(b"Y");
    frame.capture(&mut state, &term).unwrap();
    assert!(trail(152, cursor(&frame, &term, true)));
    term.resize(57, 40, 10, 22).unwrap();
    assert_eq!(cursor(&frame, &term, true), None);
}

#[test]
fn blink_stops_at_blur_and_restarts_visible_at_focus_or_after_motion() {
    let visual = PaneVisualState::default();
    let style = PaneStyle::default();
    assert_eq!(style.blink_ms, None);
    assert_eq!(style.cursor_effect, None);
    assert!(!style.smooth_resize && !style.display_p3);
    let at = Duration::from_millis;
    let caret = Some(((3, 2), 500));
    assert_eq!(visual.blink_at(at(0), None), None);
    assert_eq!(visual.blink_at(at(30), caret), Some((true, 0.5)));
    assert_eq!(visual.blink_at(at(530), caret), Some((false, 0.5)));
    assert_eq!(visual.blink_at(at(625), None), None);
    assert_eq!(visual.blink_at(at(640), caret), Some((true, 0.5)));
    assert_eq!(visual.blink_at(at(1140), caret), Some((false, 0.5)));
    assert_eq!(visual.blink_at(at(1150), Some(((4, 2), 500))), Some((true, 0.5)));
}

#[test]
fn changing_the_blink_interval_starts_a_full_visible_period() {
    let visual = PaneVisualState::default();
    let at = Duration::from_millis;
    let bar = |ms| Some(((2, 5), ms));
    assert_eq!(visual.blink_at(at(0), bar(500)), Some((true, 0.5)));
    assert_eq!(visual.blink_at(at(720), bar(500)), Some((false, 0.28)));
    assert_eq!(visual.blink_at(at(750), bar(700)), Some((true, 0.7)));
    assert_eq!(visual.blink_at(at(1450), bar(700)), Some((false, 0.7)));
}

#[test]
fn rounding_only_changes_the_outer_ends_of_a_selection() {
    let selected = Some((2, 6));
    assert_eq!(selection_ends(selected, false, 2, 1), (false, false));
    assert_eq!(selection_ends(selected, true, 2, 1), (true, false));
    assert_eq!(selection_ends(selected, true, 3, 1), (false, false));
    assert_eq!(selection_ends(selected, true, 5, 2), (false, true));
    assert_eq!(selection_ends(Some((3, 3)), true, 2, 2), (true, true));
}

#[test]
fn both_selection_colors_come_from_the_original_cell() {
    let (ink, paper, accent) = (Rgb::new(1, 2, 3), Rgb::new(4, 5, 6), Rgb::new(7, 8, 9));
    assert_eq!(selected_colors(&PaneStyle::default(), ink, paper, None, accent), (ink, accent));
    let invert = PaneStyle { selection_fg: SelectionColor::CellBackground, selection_bg: SelectionColor::CellForeground, ..Default::default() };
    assert_eq!(selected_colors(&invert, ink, paper, Some(accent), accent), (paper, ink));
}

#[test]
fn pane_synthesis_respects_the_selected_emphasis() {
    assert_eq!(pane_raster(&PaneStyle::default(), true, true), olo_kit::FontRaster::default());
    let mut style = PaneStyle { synthesize: true, smoothing: false, ..Default::default() };
    let raster = pane_raster(&style, true, true);
    assert!(raster.no_smoothing && raster.synthesize_italic && raster.synthesize_bold);
    style.bold = false;
    style.smoothing = true;
    let raster = pane_raster(&style, true, true);
    assert!(!raster.no_smoothing && raster.synthesize_italic && !raster.synthesize_bold);
    assert_eq!(pane_raster(&style, false, false), olo_kit::FontRaster::default());
}

#[test]
fn the_terminal_fallback_stays_with_a_custom_family_across_emphasis() {
    let family = "Unavailable Studio Family";
    assert!(pane_font(&PaneStyle::default(), Some(family), false, false).fallbacks.is_none());
    let choices = PaneStyle { mono_fallback: true, ..Default::default() };
    for (bold, italic) in [(false, false), (true, false), (false, true), (true, true)] {
        let font = pane_font(&choices, Some(family), bold, italic);
        assert_eq!(font.family.as_str(), family);
        assert_eq!(font.fallbacks.unwrap().fallback_list(), olo_theme::fonts::MONO);
    }
}

#[test]
fn the_selected_face_can_disable_emphasis_and_ligatures() {
    let choices = PaneStyle { face: Some("Medium".into()), bold: false, italic: false, ..Default::default() };
    let font = pane_font(&choices, Some("Example Mono"), true, true);
    assert_eq!(font.weight, FontWeight::NORMAL);
    assert_eq!(font.style, FontStyle::Normal);
    assert_eq!(font.face_style.as_ref().map(AsRef::<str>::as_ref), Some("Medium"));
    assert_eq!(font.features.is_calt_enabled(), Some(false));
}

#[test]
fn kitty_one_pixel_placements_align_the_sprite_and_its_clip() {
    let mut terminal = GhosttyTerminal::new(40, 8).unwrap();
    terminal.resize(40, 8, 8, 16).unwrap();
    terminal.vt_write(b"\x1b_Ga=T,f=24,s=1,v=1,i=7;ESIz\x1b\\");
    let mut state = olo_rex_vt::RenderState::new().unwrap();
    state.update(&terminal).unwrap();
    let [mut p] = state.extract_image_placements().unwrap()[..] else { panic!("expected one Kitty placement") };
    assert_eq!((p.pixel_width, p.pixel_height), (1, 1));
    for scale in [1_f32, 1.25, 1.5, 1.75, 2.] {
        for origin in [7., 8., 9., 77.] {
            // The first sample in a cell is the first pixel center on or beyond its edge.
            let edge = (origin * scale - 0.5).ceil();
            for column in [0, 31] {
                p.viewport_col = column;
                p.viewport_row = 1;
                let clip = image_rect(&p, (origin, origin), (8. / scale, 16. / scale), scale);
                let sprite = image_texture_bounds(&p, clip, 1., 1.).unwrap();
                assert_eq!(sprite, clip);
                for (start, end, at) in [(clip.left(), clip.right(), edge + column as f32 * 8.), (clip.top(), clip.bottom(), edge + 16.)] {
                    assert!((f32::from(start) * scale - at).abs() < 0.001, "scale {scale}, origin {origin}, {clip:?}");
                    assert!((f32::from(end) * scale - (at + 1.)).abs() < 0.001);
                }
            }
        }
    }
}

#[test]
fn a_block_cursor_keeps_the_suggestion_legible_and_covers_the_whole_wide_letter() {
    let mut term = GhosttyTerminal::new(24, 4).unwrap();
    let mut state = olo_rex_vt::RenderState::new().unwrap();
    let mut frame = crate::frame::Frame::new();
    let theme = themes::from_olo_terminal(olo_theme::Palette::light().terminal_in(olo_theme::ThemeMode::Light));
    term.apply_theme(&theme).unwrap();
    term.vt_write("$ git \x1b[2mstatus\x1b[0m\r\n$ git 界Z".as_bytes());
    for (line, column) in [(1, 7), (2, 7), (2, 8)] {
        term.vt_write(format!("\x1b[{line};{column}H").as_bytes());
        frame.capture(&mut state, &term).unwrap();
        let (colors, cursor) = frame.header.as_ref().unwrap();
        let (x, y) = cursor.viewport_pos.unwrap();
        let cell = &frame.rows[&frame.order[y as usize]].row.cells[x as usize];
        if line == 1 {
            assert!(cell.style.faint);
        }
        let rect = Bounds::new(point(px(f32::from(x) * 9.), px(f32::from(y) * 19.)), size(px(9.), px(19.)));
        let block = block::Block::new(rect, cell.wide, colors.cursor.or(theme.cursor).unwrap(), colors.background, settings::MINIMUM_CONTRAST, CursorLook::default());
        assert_eq!(block.fill.background, olo_kit::solid_background(hsla(colors.cursor.or(theme.cursor).unwrap())));
        assert_eq!(block.ink, hsla(colors.background));
        assert_eq!((block.fill.bounds.left(), block.fill.bounds.right()), (px(54.), px(if line == 1 { 63. } else { 72. })));
    }
}
