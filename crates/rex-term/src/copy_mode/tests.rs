use super::*;

fn pane(cols: u16, rows: u16, text: &str) -> (GhosttyTerminal, CopyMode) {
    let mut t = GhosttyTerminal::new(cols, rows).unwrap();
    t.vt_write(text.as_bytes());
    let cm = CopyMode::enter(&t, 0, 0);
    (t, cm)
}

fn motion(to: CopyMotion) -> CopyCommand {
    CopyCommand::Move { to, count: None, select: false }
}

fn type_text(cm: &mut CopyMode, term: &mut GhosttyTerminal, text: &str) {
    for ch in text.chars() {
        let typed = ch.to_string();
        assert_eq!(cm.handle_key(term, &typed, Some(&typed), false, ch.is_uppercase()), CopyModeAction::Continue);
    }
}

#[test]
fn counts_and_keyboard_commands_have_the_same_effect() {
    let (mut t, mut cm) = pane(24, 4, "  one-two three");
    cm.col = 6;
    cm.apply(&mut t, CopyCommand::Count(0));
    assert_eq!(cm.col, 0);
    cm.apply(&mut t, CopyCommand::Count(1));
    cm.apply(&mut t, CopyCommand::Count(0));
    cm.apply(&mut t, motion(CopyMotion::Right));
    assert_eq!(cm.col, 10);
    assert!(cm.count_buf.is_empty());
    type_text(&mut cm, &mut t, "02w");
    assert_eq!(cm.col, 5);
    cm.apply(&mut t, motion(CopyMotion::LineFirstNonBlank));
    assert_eq!(cm.col, 2);
    type_text(&mut cm, &mut t, "W");
    assert_eq!(cm.col, 10);
    cm.apply(&mut t, CopyCommand::Move { to: CopyMotion::Left, count: Some(u32::MAX), select: false });
    assert_eq!(cm.col, 0);
}

#[test]
fn selection_and_swap_keep_a_scrolled_out_anchor() {
    let (mut t, mut cm) = pane(12, 3, "one\r\ntwo\r\nthree\r\nfour\r\nfive");
    cm.apply(&mut t, motion(CopyMotion::HistoryTop));
    cm.handle_key(&mut t, "down", None, false, true);
    assert_eq!(cm.visual, Some(VisualKind::Char));
    assert_eq!(cm.anchor, Some((0, 0)));
    cm.apply(&mut t, motion(CopyMotion::HistoryBottom));
    cm.apply(&mut t, motion(CopyMotion::LineEnd));
    let txt = t.selection_text().unwrap().unwrap();
    assert_eq!(txt.trim_end(), "one\ntwo\nthree\nfour\nfive");
    cm.apply(&mut t, CopyCommand::SwapEnds);
    assert_eq!((cm.col, cm.row, t.scrollbar().offset), (0, 0, 0));
    assert_eq!(cm.apply(&mut t, CopyCommand::Yank), CopyModeAction::Yank(txt));
    assert!(!t.has_selection());
}

#[test]
fn the_display_can_acknowledge_a_yank_without_rereading_the_selection() {
    let (mut term, mut cm) = pane(16, 3, "n n");
    type_text(&mut cm, &mut term, "v");
    assert_eq!(cm.handle_key_for_clipboard(&mut term, "y", Some("y"), Default::default()), CopyModeAction::Yank("n".into()));
    let before = term.revision();
    assert!(term.has_selection());
    assert_eq!(term.selection_text().unwrap().as_deref(), Some("n"));
    assert_eq!(term.revision(), before);
    term.set_viewport_selection((2, 0), (2, 0), false).unwrap();
    assert_eq!(term.selection_text().unwrap().as_deref(), Some("n"));
    assert_ne!(term.revision(), before);
    assert_eq!(cm.apply_for_clipboard(&mut term, CopyCommand::CopyToLineEnd), CopyModeAction::Yank("n n".into()));
    assert_eq!(term.selection_text().unwrap().as_deref(), Some("n n"));
    assert_eq!(cm.apply(&mut term, CopyCommand::CopyToLineEnd), CopyModeAction::Yank("n n".into()));
    assert!(!term.has_selection());
}

#[test]
fn a_one_cell_yank_follows_live_output_until_the_row_leaves_history() {
    for evict in [false, true] {
        let (mut term, mut cm) = pane(24, 6, "north");
        term.set_scrollback_lines(128).unwrap();
        type_text(&mut cm, &mut term, "v");
        assert!(term.copy_selection_retained());
        term.vt_write(&b"\r\nreplacement".repeat(if evict { 4096 } else { 8 }));
        assert_eq!(term.copy_selection_retained(), !evict);
        let result = cm.apply(&mut term, CopyCommand::Yank);
        assert_eq!(result, if evict { CopyModeAction::Exit } else { CopyModeAction::Yank("n".into()) });
        assert!(!term.has_selection());
        assert!(!term.copy_selection_retained());
    }
}

#[test]
fn search_uses_grapheme_columns_across_soft_wraps_and_reverses() {
    let (mut t, mut cm) = pane(8, 4, "é界e\u{301} abcdef abc");
    type_text(&mut cm, &mut t, "/abc");
    cm.handle_key(&mut t, "enter", None, false, false);
    assert_eq!((cm.row, cm.col), (0, 5));
    type_text(&mut cm, &mut t, "n");
    assert_eq!((cm.row, cm.col), (1, 4));
    type_text(&mut cm, &mut t, "N");
    assert_eq!((cm.row, cm.col), (0, 5));
    type_text(&mut cm, &mut t, "/cde");
    cm.handle_key(&mut t, "enter", None, false, false);
    assert_eq!((cm.row, cm.col), (0, 7));
    type_text(&mut cm, &mut t, "?e\u{301}");
    cm.handle_key(&mut t, "enter", None, false, false);
    assert_eq!((cm.row, cm.col), (0, 3));
}

#[test]
fn a_soft_wrap_does_not_start_another_word() {
    let (mut t, mut cm) = pane(8, 4, "abcde12345 next");
    type_text(&mut cm, &mut t, "e");
    assert_eq!((cm.row, cm.col), (1, 1));
    type_text(&mut cm, &mut t, "w");
    assert_eq!((cm.row, cm.col), (1, 3));
    type_text(&mut cm, &mut t, "b");
    assert_eq!((cm.row, cm.col), (0, 0));
}

#[test]
fn movement_skips_the_spacer_after_a_wide_character() {
    let (mut t, mut cm) = pane(12, 4, "界x界z");
    type_text(&mut cm, &mut t, "l");
    assert_eq!(cm.col, 2);
    type_text(&mut cm, &mut t, "2l");
    assert_eq!(cm.col, 5);
    type_text(&mut cm, &mut t, "h");
    assert_eq!(cm.col, 3);
    cm.apply(&mut t, CopyCommand::Select(VisualKind::Char));
    type_text(&mut cm, &mut t, "h");
    assert_eq!(cm.apply(&mut t, CopyCommand::Yank), CopyModeAction::Yank("x界".into()));
}

#[test]
fn shifted_percent_and_named_motion_find_the_same_multiline_bracket() {
    let (mut term, mut copy) = pane(16, 4, "界[{x}\r\n[]\r\nz]");
    copy.handle_key(&mut term, "5", Some("%"), false, true);
    assert_eq!((copy.col, copy.row), (1, 2));
    copy.apply(&mut term, CopyCommand::Move { to: CopyMotion::MatchingBracket, count: None, select: false });
    assert_eq!((copy.col, copy.row), (2, 0));
}

#[test]
fn find_again_skips_the_previous_till_and_brackets_nest() {
    let (mut t, mut cm) = pane(24, 4, "(界(a)a(a)a)\r\nx");
    type_text(&mut cm, &mut t, "%");
    assert_eq!(cm.col, 11);
    type_text(&mut cm, &mut t, "%");
    assert_eq!(cm.col, 0);
    type_text(&mut cm, &mut t, "ta;");
    assert_eq!(cm.col, 5);
    type_text(&mut cm, &mut t, ";");
    assert_eq!(cm.col, 7);
    type_text(&mut cm, &mut t, ",");
    assert_eq!(cm.col, 5);
    type_text(&mut cm, &mut t, "02fa");
    assert_eq!(cm.col, 6);
    cm.col = 1;
    assert_eq!(cm.apply(&mut t, CopyCommand::CopyToLineEnd), CopyModeAction::Yank("界(a)a(a)a)".into()));
}

#[test]
fn fractional_pages_and_control_scroll_move_the_viewport_by_rows() {
    let (mut t, mut cm) = pane(12, 4, "one\r\ntwo\r\nthree\r\nfour\r\nfive\r\nsix\r\nseven\r\neight");
    let bottom = t.scrollbar().offset;
    assert_eq!(bottom, 4);
    cm.handle_key(&mut t, "y", None, true, false);
    assert_eq!(t.scrollbar().offset, bottom - 1);
    t.scroll_pages(-0.5).unwrap();
    assert_eq!(t.scrollbar().offset, bottom - 3);
    cm.handle_key(&mut t, "e", None, true, false);
    t.scroll_pages(0.5).unwrap();
    assert_eq!(t.scrollbar().offset, bottom);
    assert!(t.scroll_pages(f64::NAN).is_err());
    t.scroll_delta(isize::MIN).unwrap();
    assert_eq!(t.scrollbar().offset, 0);
    t.scroll_pages(f64::MAX).unwrap();
    assert_eq!(t.scrollbar().offset, bottom);
}

#[test]
fn word_selection_extends_on_shift_without_replacing_the_anchor() {
    let (mut t, mut cm) = pane(20, 3, "first second");
    let mods = olo_kit::Modifiers { alt: true, shift: true, ..Default::default() };
    cm.handle_key_with_modifiers(&mut t, "right", None, mods);
    assert_eq!(cm.col, 6);
    let mods = olo_kit::Modifiers { platform: true, shift: true, ..Default::default() };
    cm.handle_key_with_modifiers(&mut t, "right", None, mods);
    assert_eq!(cm.col, 11);
    assert_eq!(cm.anchor, Some((0, 0)));
    assert_eq!(cm.apply(&mut t, CopyCommand::Yank), CopyModeAction::Yank("first second".into()));
}

fn scan(t: &mut GhosttyTerminal, cm: &mut CopyMode, plan: history::Plan) {
    let view = t.scrollbar();
    let result = plan.scan(|row, line| line.read(t, row)).unwrap();
    assert_eq!(t.scrollbar(), view, "scanning must not disturb the visible rows");
    assert!(result.apply(cm, t));
}

fn move_on_screen_or_in_history(term: &mut GhosttyTerminal, mode: &mut CopyMode, command: CopyCommand) {
    if let Some(plan) = mode.history_command(term, command) {
        scan(term, mode, plan);
    } else {
        assert_eq!(mode.apply(term, command), CopyModeAction::Continue);
    }
}

#[test]
fn word_jumps_and_shift_selection_cross_lines_before_history_exists() {
    let (mut term, mut mode) = pane(12, 4, "one\r\ntwo\r\nthree");
    assert_eq!(term.scrollbar().history_rows(), 0);
    mode.handle_key_with_modifiers(&mut term, "right", None, Modifiers { alt: true, shift: true, ..Default::default() });
    assert_eq!((mode.row, mode.col, mode.anchor), (1, 0, Some((0, 0))));
    mode.apply(&mut term, motion(CopyMotion::WordEnd));
    assert_eq!(mode.apply(&mut term, CopyCommand::Yank), CopyModeAction::Yank("one\ntwo".into()));

    let mut mode = CopyMode::enter(&term, 0, 0);
    type_text(&mut mode, &mut term, "2W");
    assert_eq!((mode.row, mode.col), (2, 0));
    mode.apply(&mut term, CopyCommand::Move { to: CopyMotion::WordBackward, count: Some(2), select: false });
    assert_eq!((mode.row, mode.col), (0, 0));
}

#[test]
fn the_first_bracket_can_be_on_a_continuation_but_not_the_next_line() {
    for rows in [2, 5] {
        let (mut term, mut mode) = pane(8, rows, "abcdefgh[x]\r\nother\r\n(a)");
        mode.apply(&mut term, motion(CopyMotion::HistoryTop));
        move_on_screen_or_in_history(&mut term, &mut mode, motion(CopyMotion::MatchingBracket));
        assert_eq!((mode.abs_row(&term), mode.col), (1, 2));
        mode.apply(&mut term, motion(CopyMotion::Down));
        mode.apply(&mut term, motion(CopyMotion::LineStart));
        move_on_screen_or_in_history(&mut term, &mut mode, motion(CopyMotion::MatchingBracket));
        assert_eq!((mode.abs_row(&term), mode.col), (2, 0));
    }
}

#[test]
fn repeated_searches_find_overlapping_hits_on_both_sides_of_a_soft_wrap() {
    for rows in [2, 6] {
        let (mut term, mut mode) = pane(8, rows, "    banana\r\nabcde界語x\r\nlast");
        mode.apply(&mut term, motion(CopyMotion::HistoryTop));
        type_text(&mut mode, &mut term, "/ana");
        if let Some(plan) = mode.history_key(&term, "enter", None, Modifiers::default()) {
            scan(&mut term, &mut mode, plan);
        } else {
            mode.handle_key(&mut term, "enter", None, false, false);
        }
        assert_eq!((mode.abs_row(&term), mode.col), (0, 5));
        for (opposite, target) in [(false, 7), (true, 5), (true, 7)] {
            move_on_screen_or_in_history(&mut term, &mut mode, CopyCommand::SearchAgain { opposite });
            assert_eq!((mode.abs_row(&term), mode.col), (0, target));
        }
        mode.last_search = Some((true, "界語x".into()));
        move_on_screen_or_in_history(&mut term, &mut mode, CopyCommand::SearchAgain { opposite: false });
        assert_eq!((mode.abs_row(&term), mode.col), (2, 5));
    }
}

#[test]
fn a_vertical_move_lands_on_the_character_and_can_yank_it() {
    let (mut term, mut mode) = pane(8, 3, "aa\r\n界x\r\nz");
    assert_eq!(CopyMode::enter(&term, 1, 1).col, 0);
    mode.col = 1;
    mode.apply(&mut term, motion(CopyMotion::Down));
    assert_eq!((mode.row, mode.col), (1, 0));
    mode.apply(&mut term, CopyCommand::Select(VisualKind::Char));
    assert_eq!(mode.apply(&mut term, CopyCommand::Yank), CopyModeAction::Yank("界".into()));
}

#[test]
fn history_search_keeps_graphemes_and_crosses_only_soft_wraps() {
    let (mut term, mut mode) = pane(8, 3, "abc界e\u{301}fgh\r\nmiddle\r\nlast\r\nend");
    let old = term.scrollbar().offset;
    assert!(old >= 2);
    mode.search_prompt = Some((false, "E\u{301}fgh".into()));
    let plan = mode.history_key(&term, "enter", None, Default::default()).unwrap();
    scan(&mut term, &mut mode, plan);
    assert_eq!((mode.abs_row(&term), mode.col), (0, 5));
    assert_eq!(mode.search_prompt, None);
    mode.search_prompt = Some((true, "middlelast".into()));
    let plan = mode.history_key(&term, "enter", None, Default::default()).unwrap();
    scan(&mut term, &mut mode, plan);
    assert_eq!((mode.abs_row(&term), mode.col), (0, 5));
}

#[test]
fn repeating_a_history_search_wraps_in_both_directions() {
    let (mut term, mut mode) = pane(16, 2, "a match\r\none\r\nxxMATCH\r\ntwo\r\nlast match");
    mode.search_prompt = Some((false, "match".into()));
    let plan = mode.history_key(&term, "enter", None, Default::default()).unwrap();
    scan(&mut term, &mut mode, plan);
    assert_eq!((mode.abs_row(&term), mode.col), (2, 2));
    for (opposite, target) in [(false, (0, 2)), (false, (4, 5)), (true, (0, 2)), (true, (2, 2))] {
        let plan = mode.history_command(&term, CopyCommand::SearchAgain { opposite }).unwrap();
        scan(&mut term, &mut mode, plan);
        assert_eq!((mode.abs_row(&term), mode.col), target);
    }
}

#[test]
fn bracket_selection_and_paragraph_counts_reach_offscreen_rows() {
    let (mut term, mut mode) = pane(16, 2, "prefix (a\r\n\r\n [x] (b)\r\n\r\nlast )\r\nend");
    mode.col = 5;
    let plan = mode.history_command(&term, CopyCommand::Move { to: CopyMotion::MatchingBracket, count: None, select: true }).unwrap();
    scan(&mut term, &mut mode, plan);
    assert_eq!((mode.abs_row(&term), mode.col), (0, 7));
    assert_eq!(mode.anchor, Some((5, 4)));
    assert_eq!(term.selection_text().unwrap().as_deref(), Some("(a\n\n [x] (b)\n\nlast )"));
    let plan = mode.history_key(&term, "5", Some("%"), olo_kit::Modifiers { shift: true, ..Default::default() }).unwrap();
    scan(&mut term, &mut mode, plan);
    assert_eq!((mode.abs_row(&term), mode.col), (4, 5));
    mode.apply(&mut term, CopyCommand::Count(2));
    let plan = mode.history_command(&term, motion(CopyMotion::ParagraphBackward)).unwrap();
    scan(&mut term, &mut mode, plan);
    assert_eq!((mode.abs_row(&term), mode.col), (1, 0));
    assert!(mode.count_buf.is_empty());
}

#[test]
fn word_motion_treats_soft_wraps_as_continuations_and_hard_breaks_as_separators() {
    let (mut term, mut mode) = pane(8, 2, "abc123456\r\nnext\r\nb-c\r\nend");
    mode.apply(&mut term, motion(CopyMotion::HistoryTop));
    for (to, point) in [
        (CopyMotion::WordEnd, (1, 0)),
        (CopyMotion::WordForward, (2, 0)),
        (CopyMotion::BigWordEnd, (2, 3)),
        (CopyMotion::WordForward, (3, 0)),
        (CopyMotion::WordForward, (3, 1)),
        (CopyMotion::BigWordBackward, (3, 0)),
        (CopyMotion::WordBackward, (2, 0)),
        (CopyMotion::WordBackward, (0, 0)),
    ] {
        let plan = mode.history_command(&term, motion(to)).unwrap();
        scan(&mut term, &mut mode, plan);
        assert_eq!((mode.abs_row(&term), mode.col), point, "{to:?}");
    }
}

#[test]
fn a_cancelled_or_reflowed_history_scan_cannot_replace_the_current_selection() {
    let (mut term, mut mode) = pane(16, 2, "target\r\nold\r\nrecent\r\nlive");
    let request = motion(CopyMotion::WordBackward);
    let initial = term.scrollbar();
    let plan = mode.history_command(&term, request).unwrap();
    assert!(plan.scan(|_, _| false).is_none());
    assert_eq!(term.scrollbar(), initial);
    let plan = mode.history_command(&term, request).unwrap();
    let result = plan.scan(|row, line| line.read(&term, row)).unwrap();
    term.resize(14, 2, 8, 16).unwrap();
    assert!(!result.apply(&mut mode, &mut term));
    mode.search_prompt = Some((false, "target".into()));
    let plan = mode.history_key(&term, "enter", None, Default::default()).unwrap();
    let result = plan.scan(|row, line| line.read(&term, row)).unwrap();
    term.vt_write(b"\r\nfresh");
    assert!(result.apply(&mut mode, &mut term));
    assert_eq!((mode.abs_row(&term), mode.col), (0, 0));
    term.scroll_to_bottom().unwrap();
    assert_eq!(term.viewport_row_text(1).trim_end(), "fresh");
}
