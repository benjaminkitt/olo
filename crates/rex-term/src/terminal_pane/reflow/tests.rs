use super::*;

#[test]
fn row_travel_tracks_the_wrap_and_keeps_the_selected_edge_fixed() {
    let wide = Grid { cols: 57, rows: 39 };
    let narrow = Grid { cols: 47, rows: 33 };
    assert_eq!(wide.destination(narrow, 0, false), Some(0));
    assert_eq!(wide.destination(narrow, 38, false), None);
    assert_eq!(wide.destination(narrow, 0, true), None);
    assert_eq!(wide.destination(narrow, 38, true), Some(32));
    assert_eq!(narrow.destination(wide, 0, true), Some(6));
    assert_eq!(wide.shift(narrow, false), 0.);
    assert_eq!(wide.shift(narrow, true), 2.);
    assert_eq!(narrow.shift(wide, true), -2.);
    let ms = Duration::from_millis;
    assert_eq!(phase(ms(0), ms(200)), Some(0.));
    assert_eq!(phase(ms(100), ms(200)), Some(0.75));
    assert_eq!(phase(ms(200), ms(200)), None);
    assert_eq!(phase(ms(0), ms(0)), None);
}

#[test]
fn only_changed_rows_survive_in_a_blend_and_fresh_output_replaces_it() {
    let mut cache = RowCache::default();
    let mut term = olo_rex_vt::GhosttyTerminal::new(57, 8).unwrap();
    let mut state = olo_rex_vt::RenderState::new().unwrap();
    let mut frame = Frame::new();
    let style = PaneStyle { smooth_resize: true, resize_motion: Some(Duration::from_millis(200)), ..Default::default() };
    term.vt_write(&[b'X'; 54]);
    frame.capture(&mut state, &term).unwrap();
    cache.begin_reflow(&frame, &style, true, true);
    let fill = |cache: &mut RowCache, frame: &Frame, changed| {
        cache.revision = frame.revision;
        cache.order.clear();
        for (index, &id) in frame.order.iter().enumerate() {
            let mut row =
                CachedRow { continued: frame.rows[&id].row.wrap_continuation, revision: frame.rows[&id].revision, bgs: vec![], glyphs: vec![], emoji: false, run: Default::default(), shapes: vec![] };
            if changed && index == 1 {
                row.shapes.push(super::super::Shape::Rect(0., 0., 4., 8., Hsla::default()));
            }
            cache.order.push(Some(id));
            cache.by_id.insert(id, row);
        }
    };
    fill(&mut cache, &frame, false);
    term.resize(47, 8, 10, 22).unwrap();
    frame.capture(&mut state, &term).unwrap();
    cache.begin_reflow(&frame, &style, true, false);
    fill(&mut cache, &frame, true);
    cache.finish_reflow();
    let rows = &cache.blend.as_ref().unwrap().rows;
    assert_eq!(rows.len(), 1);
    assert_eq!((rows[0].at, rows[0].shift), (1, 2.));
    term.vt_write(b"X");
    frame.capture(&mut state, &term).unwrap();
    cache.begin_reflow(&frame, &style, true, false);
    assert!(cache.blend.is_none());
    cache.begin_reflow(&frame, &style, false, false);
    assert!(cache.grid.is_none());
}
