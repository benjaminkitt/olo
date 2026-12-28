use super::*;

#[test]
fn the_last_status_row_can_reach_the_top() {
    let page = Stops::new(51, 156, &[(0, 38), (44, 82), (88, 126), (132, 156)]);
    assert_eq!(&*page.starts, &[0, 44, 88, 132]);
    assert_eq!(page.extra, 27);
    assert_eq!(page.cut(0), 13);
    assert_eq!(page.cut(44), 13);
    assert_eq!(page.cut(45), 0);
    assert_eq!(page.cut(132), 0);
    assert_eq!(page.reveal(0, 51, (44, 82)), Some(44));
    assert_eq!(page.reveal(132, 51, (88, 126)), Some(88));
}

#[test]
fn a_wrapped_row_changes_the_cut_only_at_its_own_stop() {
    let page = Stops::new(64, 154, &[(0, 38), (44, 104), (110, 126), (132, 154)]);
    assert_eq!(&*page.starts, &[0, 44, 110]);
    assert_eq!(page.cut(0), 26);
    assert_eq!(page.cut(44), 0);
    assert_eq!(page.reveal(44, 64, (44, 104)), None);
    assert_eq!(page.reveal(44, 64, (132, 154)), Some(110));
    assert_eq!(page.reveal(110, 64, (0, 38)), Some(0));
}

#[test]
fn resizing_can_clamp_the_old_offset_between_two_rows() {
    let rows = [(0, 38), (44, 82), (88, 126), (132, 156)];
    let before = Stops::new(51, 156, &rows);
    let next = Stops::new(105, 156, &rows);
    // Layout can clamp the offset before measuring the new spacer.
    let clamped = 156 + before.extra - 105;
    assert_eq!(clamped, 78);
    assert_eq!(next.reveal(clamped, 105, rows[2]), Some(88));
    assert_eq!(next.reveal(45, 105, rows[2]), Some(44));
    assert_eq!(next.reveal(44, 105, rows[2]), None);
}

#[test]
fn a_tall_or_unmeasured_row_leaves_the_track_free() {
    for rows in [&[(0, 24), (30, 100)][..], &[(0, 24), (0, 0)], &[(0, 24), (20, 60)], &[]] {
        let page = Stops::new(52, 100, rows);
        assert!(page.starts.is_empty());
        assert_eq!(page.extra, 0);
        assert_eq!(page.cut(0), 0);
    }
    let page = Stops::new(160, 100, &[(0, 24), (30, 100)]);
    assert!(page.starts.is_empty());
    assert_eq!(page.extra, 0);
}
