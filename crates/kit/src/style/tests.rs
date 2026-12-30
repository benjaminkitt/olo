/// A German "Quit Activity Monitor" cut to a stacked banner's room
/// keeps its verb; one with no space, or whose last word would take
/// more than half the room, is cut at its end. Before, every cut fell
/// at the end, and "Activity Monitor beenden" lost what it does.
#[test]
fn a_cut_label_keeps_its_last_word() {
    let ts = crate::thread_text_system();
    let font = ui_font(FontWeight::NORMAL);
    for scale in [1.0, 1.5, 2.0] {
        let size = PLAIN_SIZE * scale;
        let fit = |text: &str, room: Pixels| fit_last_word_with(&ts, text.to_owned().into(), size, &font, room);
        let text = "Activity Monitor beenden";
        let room = text_width(text, size, font.clone()) * 0.75;
        let cut = fit(text, room);
        assert!(cut.starts_with("Activity") && cut.ends_with("… beenden"), "{cut:?} at {scale}×");
        assert!(text_width(cut.to_string(), size, font.clone()) <= room, "{cut:?} is wider than its room at {scale}×");
        let narrow = text_width("Quit Monitor", size, font.clone());
        assert_eq!(fit("Quit Monitor", narrow * 0.8), fit_with(&ts, "Quit Monitor".into(), size, &font, narrow * 0.8), "a long last word kept at {scale}×");
        let japanese = "アクティビティモニタを終了";
        let room = text_width(japanese, size, font.clone()) * 0.75;
        assert_eq!(fit(japanese, room), fit_with(&ts, japanese.into(), size, &font, room));
    }
}

#[test]
fn locale_figures_stay_together_in_short_and_wrapped_labels() {
    let ts = crate::thread_text_system();
    let font = ui_font(FontWeight::NORMAL);
    let id = ts.resolve_font(&font);
    assert_eq!(cut_short("build123456.log", 8), "build123…");
    assert_eq!(cut_short("Olo 2026.12.17 notes", 9), "Olo…");
    assert_eq!(cut_short("Host 192.168.0.1", 10), "Host…");
    assert_eq!(cut_short("1.234.567", 5), "…");
    assert_eq!(fit_name_overflow_chars("123456789.txt", |s| s.chars().count() <= 9), "12…89.txt");
    for scale in [1.0, 1.5, 2.0] {
        let size = PLAIN_SIZE * scale;
        for space in ['\u{a0}', '\u{202f}'] {
            assert!(ts.glyph_for_char(id, space).is_some(), "{space:?}");
            assert!(ts.advance(id, px(size), space).unwrap().width > px(0.0));
        }
        for figure in ["12 345,6 %", "12 345,6 %", "12,345.6%", "1.206", "120 MB", "100%"] {
            let text = format!("CPU {figure} busy");
            let run = TextRun { len: text.len(), font: font.clone(), color: Hsla::default(), background_color: None, underline: None, strikethrough: None, size: None };
            let width = crate::para::line(figure, size, font.clone(), Hsla::default(), None).w + 1.0;
            let para = crate::para::Para::new(&text, size, &[run], width, None);
            let line = &para.lines[0];
            for b in line.wrap_boundaries() {
                let at = line.unwrapped_layout.runs[b.run_ix].glyphs[b.glyph_ix].index;
                assert!(at <= 4 || at >= 4 + figure.len(), "{text:?} at {at}");
            }
            for w in 1..(width * 2.0) as usize {
                let cut = fit_with(&ts, text.clone().into(), size, &font, px(w as f32));
                assert!(!cut.contains('1') || cut.contains(figure), "{text:?} became {cut:?}");
            }
        }
    }
}

#[test]
fn locale_figures_in_menu_counts() {
    crate::test_language::in_language("de", || {
        for (code, small, large) in [
            ("de", "1.206", "1.234.567"),
            ("es", "1206", "1.234.567"),
            ("it", "1206", "1.234.567"),
            ("hi", "1,206", "12,34,567"),
            ("fr", "1 206", "1 234 567"),
            ("ru", "1 206", "1 234 567"),
            ("ja", "1,206", "1,234,567"),
        ] {
            crate::words::set(code);
            assert_eq!([1206, 1234567].map(thousands), [small, large], "{code}");
        }
    });
}

#[test]
fn decimals_follow_the_language_of_the_window() {
    crate::test_language::in_language("de", || {
        assert_eq!(decimal(2.0), "2,0");
        assert_eq!(decimal(11.48), "11,5");
        crate::words::set("ja");
        assert_eq!(decimal(2.0), "2.0");
        assert_eq!(decimal(11.48), "11.5");
    });
}

/// Keys down a menu's column stand in one column whatever the key:
/// the modifiers' right edge as far from the column's right before a
/// drawn key as before a letter (Neon's look, 2026-11-29: ⌘ before −
/// and ↑ a point left of ⌘ before = and 0).
#[test]
fn modifiers_stand_in_one_column() {
    let font = ui_font(FontWeight::NORMAL);
    let from_right = |keys: &str| {
        let (before, key) = combo_split(keys);
        let parts = combo_parts(before);
        let last = parts.last().map(|l| l.as_str());
        key_cell(last, key, &font) + last.map_or(0.0, |l| part_gap(l, "W"))
    };
    let ruled = from_right("⌘=");
    for keys in ["⌘−", "⌘0", "⌥⌘S", "⇧⌘↑", "⇧⌘↓", "⌃⌥⇧⌘F", "⌘,", "⇧⌘/", "⌘W"] {
        assert_eq!(from_right(keys), ruled, "{keys}");
    }
    // (A drawn key keeps its two points after a drawn symbol: its
    // bearing in the cell.)
    assert_eq!(key_bearing(Some("⌥"), "←"), 1.0);
    assert_eq!(key_bearing(Some("⌘"), "S"), 0.0);
    assert_eq!(key_bearing(None, "←"), 0.0);
}

/// ⌘'s loops and the square between them keep two device pixels of
/// room at every scale, a pixel larger at most than its box; the four
/// modifiers share one advance (Neon's and Opus's looks, 2026-11-29).
#[test]
fn command_keeps_its_loops_open() {
    for s in [1.0f32, 1.25, 1.5, 1.75, 2.0] {
        let w = (KeySymbol::Command.width() * s).round();
        let h = (PLAIN_SIZE * CAP_HEIGHT * s).round();
        let t = key_stroke(s);
        let (n, r) = command_box(w.min(h), t, s);
        let hole = 2.0 * r - t;
        let inside = n - 2.0 * (2.0 * r + t);
        assert!(hole >= 2.0 - 1e-3, "{s}×: a loop's hole {hole}");
        assert!(inside >= 2.0 - 1e-3, "{s}×: inside the square {inside}");
        assert!(n - w.min(h) <= 1.0, "{s}×: {n} for a box of {}", w.min(h));
    }
    let advance = KeySymbol::Command.width();
    for k in [KeySymbol::Shift, KeySymbol::Option, KeySymbol::Control] {
        assert_eq!(k.width(), advance, "{k:?}");
    }
}

use super::*;

#[test]
fn a_single_line_caption_can_show_a_filename_or_diagnostic_with_line_breaks() {
    let font = ui_font(FontWeight::NORMAL);
    for (source, shown) in [("April\nnotes.txt", "April notes.txt"), ("Bad range\r\n[ä", "Bad range  [ä")] {
        assert_eq!(text_width(source, PLAIN_SIZE, font.clone()), text_width(shown, PLAIN_SIZE, font.clone()));
    }
}

/// A selection without the keyboard: in a light look six lightness units
/// under its ground (a panel, a white list) and paler than the focused
/// selection on a white list; in a dark look halfway back to its ground.
#[test]
fn a_selection_without_the_keyboard_stands_out_less_but_is_seen() {
    let lightness = |c: olo_theme::Rgba| {
        let y = olo_theme::luminance(c);
        116.0 * if y > 0.008856 { y.cbrt() } else { 7.787 * y + 16.0 / 116.0 } - 16.0
    };
    for theme in ["classic", "platinum", "beos", "aqua"] {
        let light = olo_theme::looks::palette(theme, olo_theme::ThemeMode::Light);
        for ground in [light.panel_background, light.list_background] {
            let step = lightness(ground) - lightness(selection_ground(&light, ground, false));
            assert!((step - UNFOCUSED_STEP).abs() < 0.5, "{theme}: {step}");
        }
        let on_white = selection_ground(&light, light.list_background, false);
        assert!(lightness(on_white) > lightness(light.list_selected_background), "{theme}: paler than the focused one");
        let dark = olo_theme::looks::palette(theme, olo_theme::ThemeMode::Dark);
        assert_eq!(selection_ground(&dark, dark.panel_background, false), olo_theme::mix(dark.list_selected_background, dark.panel_background, 0.5));
        assert_eq!(selection_ground(&dark, dark.panel_background, true), dark.list_selected_background);
    }
}

#[test]
fn a_custom_dark_look_keeps_dark_text_readable_on_a_pale_selection() {
    use olo_theme::{ThemeMode, contrast, looks};

    let mut custom = looks::Custom::default();
    for (role, color) in [("ink", "#102030"), ("panel", "#efefef"), ("document", "#ffffff"), ("highlight", "#b6d2f0")] {
        custom.dark.insert(role.into(), color.into());
    }
    let p = looks::customized("classic", &custom, ThemeMode::Dark);
    let ink = selection_text(&p, p.list_item_text, true);
    for ground in [p.list_selected_background, selection_ground(&p, p.list_background, true), selection_ground(&p, p.panel_background, true)] {
        let ratio = contrast(ink, ground);
        assert!(ratio >= 4.5, "{ink:?} on {ground:?} reads at {ratio:.2} to 1");
    }
}

/// A card's quiet words (a caption under a figure, a label beside its
/// value) read at 4.5 to 1 on the card, on the card under the pointer
/// and in the gutter, and are quieter than its text, in every look,
/// light and dark. (Fault: 3.56 to 1 on Classic's white card, and under
/// 4.5 on a card in 54 of the 56.)
#[test]
fn a_cards_quiet_words_read_in_every_look() {
    use olo_theme::{ThemeMode, contrast, mix};
    let rgba = |c: Hsla| {
        let c = olo_interface::Rgba::from(c);
        [c.r, c.g, c.b, c.a].map(|v| (v * 255.0).round() as u8)
    };
    let mut faults = Vec::new();
    for theme in olo_theme::looks::THEMES {
        for mode in [ThemeMode::Light, ThemeMode::Dark] {
            let ink = card_ink(&olo_theme::looks::palette(theme.id, mode));
            for (on, ground) in [("a card", ink.card), ("the card under the pointer", ink.hover), ("the gutter", ink.gutter)] {
                let (ground, [r, g, b, a]) = (rgba(ground), rgba(ink.dim));
                let (reads, text) = (contrast(mix(ground, [r, g, b, 255], f32::from(a) / 255.0), ground), contrast(rgba(ink.text), ground));
                if reads < 4.5 || reads >= text {
                    faults.push(format!("{} {mode:?}, {on}: {reads:.2} (its text {text:.2})", theme.id));
                }
            }
        }
    }
    assert!(faults.is_empty(), "{}", faults.join("\n"));
}

/// `ink` as it shows on `ground`, and how well it reads there.
fn reads(ink: Hsla, ground: olo_theme::Rgba) -> (olo_theme::Rgba, f32) {
    let ink = olo_interface::Rgba::from(ink);
    let [r, g, b, a] = [ink.r, ink.g, ink.b, ink.a].map(|v| (v * 255.0).round() as u8);
    let shown = olo_theme::mix(ground, [r, g, b, 255], f32::from(a) / 255.0);
    (shown, olo_theme::contrast(shown, ground))
}

/// In light AmigaOS a password error read at 2.94 to 1 on the panel
/// and the Failed status in Rex's menu at 4.08 to 1.
#[test]
fn error_text_reads_on_password_prompts_menus_and_save_all_lists() {
    use olo_theme::{ThemeMode, contrast};
    for theme in olo_theme::looks::THEMES {
        for mode in [ThemeMode::Light, ThemeMode::Dark] {
            let p = olo_theme::looks::palette(theme.id, mode);
            for (place, ground) in [("prompt", p.panel_background), ("menu", crate::menu::menu_ground(&p)), ("list", p.list_background)] {
                let (ink, ratio) = reads(failure_ink(&p, ground), ground);
                assert!(ratio >= 4.5, "{} {mode:?} {place} error text reads at {ratio:.2} to 1", theme.id);
                if contrast(p.failure, ground) >= 4.5 {
                    assert_eq!(ink, p.failure, "{} {mode:?} {place}", theme.id);
                }
            }
        }
    }
}

/// A day heading's words ("Today") read at 4.5 to 1 on their pill in a
/// conversation, in every look, light and dark. Classic's light pill
/// keeps its grey. (Fault: under 4.5 in 21 of the 28 light looks, 3.15 in
/// Tomorrow.)
#[test]
fn a_day_headings_words_read_in_every_look() {
    use olo_theme::ThemeMode;
    let mut faults = Vec::new();
    for theme in olo_theme::looks::THEMES {
        for mode in [ThemeMode::Light, ThemeMode::Dark] {
            let p = olo_theme::looks::palette(theme.id, mode);
            let (pill, words) = day_pill(&p);
            let (ground, _) = reads(pill, card_paper(&p).0);
            let (_, ratio) = reads(words, ground);
            if ratio < 4.5 {
                faults.push(format!("{} {mode:?}: {ratio:.2}", theme.id));
            }
            if theme.id == "classic" && mode == ThemeMode::Light {
                assert_eq!(ground, [0x6d, 0x71, 0x79, 0xff], "Classic's light pill");
            }
        }
    }
    assert!(faults.is_empty(), "{}", faults.join("\n"));
}

/// Words of warning read at 4.5 to 1 on a panel, in every look, light and
/// dark. (Fault: under 4.5 in 26 of the 28 light looks, 3.94 in Classic
/// and 2.19 in Amiga, and in Solarized's dark one.)
#[test]
fn a_warnings_words_read_on_a_panel_in_every_look() {
    use olo_theme::ThemeMode;
    let mut faults = Vec::new();
    for theme in olo_theme::looks::THEMES {
        for mode in [ThemeMode::Light, ThemeMode::Dark] {
            let p = olo_theme::looks::palette(theme.id, mode);
            let (_, ratio) = reads(warning_text(&p), p.panel_background);
            if ratio < 4.5 {
                faults.push(format!("{} {mode:?}: {ratio:.2}", theme.id));
            }
        }
    }
    assert!(faults.is_empty(), "{}", faults.join("\n"));
}

/// What it costs a selected row's drawing: `cargo test --release -p
/// olo-kit selection_ground_cost -- --ignored --nocapture`.
#[test]
#[ignore]
fn selection_ground_cost() {
    let light = olo_theme::looks::palette("classic", olo_theme::ThemeMode::Light);
    let n = 100_000;
    let t = std::time::Instant::now();
    for _ in 0..n {
        std::hint::black_box(selection_ground(std::hint::black_box(&light), std::hint::black_box(light.panel_background), false));
    }
    println!("selection_ground, light, without the keyboard: {:?} a row", t.elapsed() / n);
}

#[test]
fn keys_split_at_their_last_key() {
    assert_eq!(combo_split("⌘M"), ("⌘", "M"));
    assert_eq!(combo_split("⌃⌥←"), ("⌃⌥", "←"));
    assert_eq!(combo_split("⌃⌥⌘Z  V"), ("⌃⌥⌘Z  ", "V"));
    assert_eq!(combo_split("⌃⌥⌘ Space"), ("⌃⌥⌘ ", "Space"));
    assert_eq!(combo_split("Win+Ctrl+Alt+Z  V"), ("Win+Ctrl+Alt+Z  ", "V"));
    assert_eq!(combo_split("Ctrl+Q"), ("Ctrl+", "Q"));
    assert_eq!(combo_split("Ctrl++"), ("Ctrl+", "+"));
    assert_eq!(combo_split("F3"), ("", "F3"));
    assert_eq!(combo_split("⌃⌥↵,   ⌃⌥⌘Z  Z"), ("⌃⌥↵,   ⌃⌥⌘Z  ", "Z"));
    assert_eq!(combo_split(""), ("", ""));
    // A combination's parts, as `key_combo` draws them, the key a
    // symbol of its own as in a menu's column: "Ctrl+-"'s minus.
    assert_eq!(combo_parts("Ctrl+-"), ["Ctrl+", "-"]);
    assert_eq!(combo_parts("Alt+-"), ["Alt+", "-"]);
    assert_eq!(combo_parts("⌘-"), ["⌘", "-"]);
    assert_eq!(combo_parts("Ctrl+Q"), ["Ctrl+Q"]);
    assert_eq!(combo_parts("⌥⌘S"), ["⌥", "⌘", "S"]);
    // Room between two drawn symbols, less beside letters, none within
    // a run of letters.
    assert_eq!(part_gap("⇧", "⌘"), 2.0);
    assert_eq!((part_gap("⌘", "M"), part_gap("⌃", "↵")), (1.0, 1.0));
    assert_eq!((part_gap("Z  ", "V"), part_gap("Ctrl+", "Q")), (0.0, 0.0));
}

/// A drawn key symbol's strokes are as heavy as a letter's stem at
/// every scale, within a twentieth of a point: whole pixels at whole
/// scales, the stem's own width between (rounded to whole pixels
/// they were 1.33 points at 1.5× and 0.8 at 1.25×: Opus's look,
/// 2026-11-28).
#[test]
fn key_symbols_are_as_heavy_as_the_letters_at_every_scale() {
    for s in [1.0f32, 1.25, 1.5, 1.75, 2.0] {
        let points = key_stroke(s) / s;
        assert!((points - KEY_STEM).abs() <= 0.051, "{points} points at {s}×");
    }
    assert_eq!([key_stroke(1.0), key_stroke(2.0)], [1.0, 2.0], "whole pixels at whole scales");
}

/// A stroke between whole pixels is drawn on them: the pixels it covers
/// whole, and the one its far edge crosses as much as it covers.
#[test]
fn a_stroke_between_pixels_is_drawn_on_whole_ones() {
    let stem = covered_spans(10.0, 11.575);
    assert_eq!((stem.len(), stem[0], (stem[1].0, stem[1].1)), (2, (10.0, 11.0, 1.0), (11.0, 12.0)));
    assert!((stem[1].2 - 0.575).abs() < 1e-4, "{stem:?}");
    assert_eq!(covered_spans(10.0, 12.0), vec![(10.0, 12.0, 1.0)]);
    assert_eq!(covered_spans(9.5, 10.25), vec![(9.0, 10.0, 0.5), (10.0, 11.0, 0.25)]);
    assert_eq!(covered_spans(3.25, 3.75), vec![(3.0, 4.0, 0.5)]);
    // (Every span on whole pixels.)
    for (a, z) in [(0.3f32, 7.9f32), (2.0, 3.6), (5.5, 5.75)] {
        assert!(covered_spans(a, z).iter().all(|&(f, t, k)| f.fract() == 0.0 && t.fract() == 0.0 && k > 0.0 && k <= 1.0));
    }
}

/// A pixel ×: each row's pixels on its two diagonals, the middle row's
/// one run, mirrored top to bottom and side to side, each pixel once.
#[test]
fn a_cross_on_whole_pixels() {
    let runs = cross_runs(7, 0);
    assert_eq!(runs.iter().filter(|r| r.0 == 0).copied().collect::<Vec<_>>(), [(0, 0, 1), (0, 6, 7)]);
    assert_eq!(runs.iter().filter(|r| r.0 == 3).copied().collect::<Vec<_>>(), [(3, 3, 4)]);
    assert_eq!(runs.iter().map(|r| r.2 - r.1).sum::<i32>(), 13);
    // (At 2×: three pixels a row across each diagonal, fourteen
    // square, the same either way up and either way round.)
    let runs = cross_runs(14, 1);
    let pixels: std::collections::HashSet<(i32, i32)> = runs.iter().flat_map(|&(y, a, b)| (a..b).map(move |x| (x, y))).collect();
    assert_eq!(pixels.len(), runs.iter().map(|r| (r.2 - r.1) as usize).sum::<usize>(), "no pixel twice");
    for &(x, y) in &pixels {
        assert!(pixels.contains(&(13 - x, y)) && pixels.contains(&(x, 13 - y)), "({x}, {y}) mirrored");
    }
    assert!(runs.iter().filter(|r| r.0 == 0).all(|r| r.2 - r.1 == 2), "{runs:?}");
}

/// The symbols the kit draws itself, and those it takes from the face.
#[test]
fn the_key_symbols_drawn() {
    for (part, symbol) in
        [("⌘", KeySymbol::Command), ("⇧", KeySymbol::Shift), ("⌥", KeySymbol::Option), ("⌃", KeySymbol::Control), ("←", KeySymbol::Left), ("↓", KeySymbol::Down), ("-", KeySymbol::Minus)]
    {
        assert_eq!(KeySymbol::of(part), Some(symbol), "{part}");
    }
    for part in ["⌫", "↵", "M", "F3", "Ctrl+"] {
        assert_eq!(KeySymbol::of(part), None, "{part}");
    }
}

/// An outline's inner edge: each side moved in, its corners where
/// they meet (a square either way round); a line drawn wide: its two
/// sides, square ends, a mitre at its corner.
#[test]
fn outlines_moved_in_and_lines_drawn_wide() {
    let square = [(0.0, 0.0), (10.0, 0.0), (10.0, 10.0), (0.0, 10.0)];
    let close = |a: (f32, f32), b: (f32, f32)| (a.0 - b.0).abs() < 1e-4 && (a.1 - b.1).abs() < 1e-4;
    let inner = inset_polygon(&square, 1.0);
    assert!(inner.iter().zip([(1.0, 1.0), (9.0, 1.0), (9.0, 9.0), (1.0, 9.0)]).all(|(a, b)| close(*a, b)), "{inner:?}");
    let mut backwards = square;
    backwards.reverse();
    assert!(inset_polygon(&backwards, 1.0).iter().all(|p| p.0 > 0.5 && p.0 < 9.5 && p.1 > 0.5 && p.1 < 9.5));
    let corner = stroked(&[(0.0, 0.0), (10.0, 0.0), (10.0, 10.0)], 2.0);
    assert_eq!(corner.len(), 6);
    assert!(close(corner[0], (0.0, 1.0)) && close(corner[1], (9.0, 1.0)) && close(corner[4], (11.0, -1.0)) && close(corner[5], (0.0, -1.0)), "{corner:?}");
}

/// Cut short, a text ends at a word, never at the space, dash or stop
/// before what was cut off.
#[test]
fn a_sentence_is_cut_where_a_word_ends_and_before_a_bracket_left_open() {
    let t = "Permission denied: the host rejected all the keys your SSH agent offered (ed25519 SHA256:demo, rsa SHA256:demo), and it takes no passwords.";
    let cut = |upto: &str| cut_short(t, end_at_a_word(t, upto.len()));
    // (Inside the fingerprint: back past the bracket it is in.)
    assert_eq!(cut("Permission denied: the host rejected all the keys your SSH agent offered (ed25519 SHA256:d"), "Permission denied: the host rejected all the keys your SSH agent offered…");
    // (Inside a word: back to the word before it.)
    assert_eq!(cut("Permission denied: the host rej"), "Permission denied: the host…");
    // (At a word's end already: kept; a separator it came to goes, as ever.)
    assert_eq!(cut("Permission denied: the host"), "Permission denied: the host…");
    assert_eq!(cut("Permission denied: "), "Permission denied…");
    // (Past the bracket's close: the bracket is whole.)
    assert_eq!(
        cut("Permission denied: the host rejected all the keys your SSH agent offered (ed25519 SHA256:demo, rsa SHA256:demo), and it ta"),
        "Permission denied: the host rejected all the keys your SSH agent offered (ed25519 SHA256:demo, rsa SHA256:demo), and it…"
    );
    // (One long word, or nothing before the bracket: cut where it stops fitting.)
    assert_eq!(end_at_a_word("/a/very/long/path/of/one/word", 10), 10);
    assert_eq!(end_at_a_word("(all of it in brackets", 12), 12);
    assert_eq!(end_at_a_word("née Zoë", "née Zo".len() + 1), "née".len());
}

/// Two screenshots taken one after the other read as two on a card
/// too narrow for their names (Deskbar's Inbox, beside the picture):
/// each keeps the number its stem ends with and its kind. (Cut in the
/// middle of the whole, "screenshot1.png" came to "screens….png" at
/// 1.5×, its number gone.) A name with no extension, and one whose
/// extension leaves no room, are cut as any name is.
#[test]
fn a_files_name_keeps_the_end_of_its_stem_and_its_kind() {
    let twelve = |s: &str| s.chars().count() <= 12;
    assert_eq!(fit_name_overflow_chars("screenshot470.png", twelve), "scre…470.png");
    assert_eq!(fit_name_overflow_chars("screenshot471.png", twelve), "scre…471.png");
    assert_eq!(fit_name_overflow_chars("a long name without a kind", twelve), fit_middle_overflow_chars("a long name without a kind", twelve));
    let four = |s: &str| s.chars().count() <= 4;
    assert_eq!(fit_name_overflow_chars("screenshot471.png", four), fit_middle_overflow_chars("screenshot471.png", four));
}

/// A name cut at any width keeps each letter with its marks: what
/// shows before "…" and after it are whole clusters of the name (a
/// decomposed "é", as macOS names its files; Hindi's vowel signs and
/// conjuncts; an emoji and its skin tone), never a mark alone on a
/// dotted circle after the ellipsis.
#[test]
fn a_names_cut_never_parts_a_letter_from_its_marks() {
    use unicode_segmentation::UnicodeSegmentation as _;
    for name in ["Re\u{301}sume\u{301} de\u{301}finitif du projet.pdf", "परियोजना की अंतिम रिपोर्ट.pdf", "\u{1F44D}\u{1F3FD}\u{1F44D}\u{1F3FD}\u{1F44D}\u{1F3FD} notes.txt"]
    {
        let bounds: Vec<usize> = name.grapheme_indices(true).map(|(at, _)| at).chain([name.len()]).collect();
        for most in 2..name.chars().count() {
            let cut = fit_name_overflow_chars(name, |s| s.chars().count() <= most);
            let Some((head, tail)) = cut.split_once('…') else { panic!("{name} in {most}: {cut}") };
            assert!(name.starts_with(head) && name.ends_with(tail), "{name} in {most}: {cut}");
            assert!(bounds.contains(&head.len()) && bounds.contains(&(name.len() - tail.len())), "{name} in {most}: {cut} parts a letter from its marks");
        }
    }
}

#[test]
fn fit_middle_preserves_distinguishing_suffixes() {
    let fits = |max_chars: usize| move |s: &str| s.chars().count() <= max_chars;
    assert_eq!(fit_middle_chars("dev-box", fits(12)), "dev-box");
    let host = fit_middle_chars("prod-eu-west-runner-04.internal", fits(20));
    assert!(host.starts_with("prod-eu-") && host.ends_with(".internal") && host.contains('…'), "{host}");
    assert!(host.chars().count() <= 20, "{host}");
    let screen = fit_middle_chars("Checkout Payment Regression Suite v2", fits(20));
    assert!(screen.starts_with("Checkout") && screen.ends_with("Suite v2") && screen.contains('…'), "{screen}");
    assert!(screen.chars().count() <= 20, "{screen}");
    assert_eq!(fit_middle_chars("abcdef", fits(1)), "…");
}

#[test]
fn fit_middle_bounded_shapings_on_space_heavy_4k_title() {
    use std::cell::Cell;
    // 4 KiB title with a huge interior run of spaces before the distinguishing suffix
    // (previously triggered >4,000 greedy trim/shape calls).
    let title = format!("prod-eu-west-{}runner-04.internal", " ".repeat(4096));
    let calls = Cell::new(0usize);
    let out = fit_middle_chars(&title, |s| {
        calls.set(calls.get() + 1);
        s.chars().count() <= 24
    });
    assert!(out.chars().count() <= 24, "must fit: {out:?}");
    assert!(out.starts_with("prod-") && out.ends_with(".internal") && out.contains('…'), "got: {out:?}");
    assert!(calls.get() <= 32, "expected O(log N) <= 32 shapings on 4 KiB space-heavy title, got {}", calls.get());

    // Also check 4 KiB dense variable-width text remains strictly O(log N).
    let dense = format!("{}{}", "i".repeat(2048), "W".repeat(2048));
    let dense_calls = Cell::new(0usize);
    let out_dense = fit_middle_chars(&dense, |s| {
        dense_calls.set(dense_calls.get() + 1);
        let width: usize = s.chars().map(|c| if c == 'W' { 3 } else { 1 }).sum();
        width <= 40
    });
    assert!(out_dense.contains('…'));
    assert!(dense_calls.get() <= 48, "expected O(log N) <= 48 shapings on 4 KiB dense text, got {}", dense_calls.get());
}

#[test]
fn fit_middle_keeps_one_char_on_two_char_overflow_and_skips_redundant_full_shape() {
    use std::cell::Cell;
    // 2-char wide CJK string: each CJK char is width 2, "…" is width 1; max width 3
    // cannot fit "開発" (4) but comfortably fits "…発" (3).
    let wide_fits = |max: usize| {
        move |s: &str| {
            let w: usize = s.chars().map(|c| if c == '…' || c.is_ascii() { 1 } else { 2 }).sum();
            w <= max
        }
    };
    assert_eq!(fit_middle_chars("開発", wide_fits(3)), "…発");
    assert_eq!(fit_middle_chars("開発", wide_fits(2)), "…");
    // Width-4 string with trailing ideographic space overflows max=3 and keeps the visible head char.
    assert_eq!(fit_middle_chars("開\u{3000}", wide_fits(3)), "開…");
    assert_eq!(fit_middle_chars("開 ", wide_fits(3)), "開 ");

    // `fit_middle_overflow_chars` must never re-measure the full overflowing input string.
    let full = "prod-eu-west-runner-04.internal";
    let saw_full = Cell::new(false);
    let out = fit_middle_overflow_chars(full, |cand| {
        if cand == full {
            saw_full.set(true);
        }
        cand.chars().count() <= 16
    });
    assert!(!saw_full.get(), "overflow path must not re-shape full input");
    assert!(out.contains('…') && out.chars().count() <= 16, "got: {out:?}");
}

#[test]
fn cut_short_at_a_word() {
    let t = "Token Manager — capture clients";
    assert_eq!(cut_short(t, "Token Manager —".len()), "Token Manager…");
    assert_eq!(cut_short(t, "Token Manager — ".len()), "Token Manager…");
    assert_eq!(cut_short(t, "Token Ma".len()), "Token Ma…");
    assert_eq!(cut_short("a, b", 2), "a…");
    assert_eq!(cut_short("Downloading… 62%", "Downloading… ".len()), "Downloading…");
    assert_eq!(cut_short("— x", "—".len()), "—…");
}

#[test]
#[cfg(feature = "lint")]
fn the_counts_and_segmented_labels_keep_their_column_at_fractional_scales() {
    use crate::{Cx, Element, ParentElement as _, Styled as _, View, WindowOptions, div, lint, metrics as m, open_window, review, widgets::StringView};
    const LABELS: [&str; 15] = [
        "Beside a name", "In a segment", "In a menu field", "On an icon", "Beside buttons", "Beside small ones",
        "Marks and a count", "The other chosen", "In a 224-point sidebar", "In a 204-point one", "Names only", "Three", "Three, the middle", "Four", "Not enabled",
    ];
    struct Labels;
    impl View for Labels {
        type Message = ();
        fn body(&mut self, _: &mut Cx<Self>) -> Element {
            div().size_full().p(px(m::WINDOW_INSET)).flex().flex_col().children(LABELS.map(|name| div().w(px(120.)).child(StringView::new(name).dim(true))))
        }
    }
    let _lint = lint::Lint::new();
    let window = open_window(WindowOptions::new("Labels", 300., 420.), |_| Labels);
    let mut shifted = Vec::new();
    for scale in [1., 1.25, 1.5, 1.75, 2.] {
        lint::drawn(&window, move |cx| cx.set_headless_scale(scale));
        lint::until_drawn(&window, "the scaled labels", move |_, cx| cx.scale_factor() == scale);
        let lines = lint::drawn(&window, review::drawn_text);
        assert_eq!(lines.len(), LABELS.len(), "a clipped label at {scale}×");
        for line in lines {
            if (line.left * scale).round() != (m::WINDOW_INSET * scale).round() {
                shifted.push((scale, line.label, line.left));
            }
        }
    }
    window.close();
    assert!(shifted.is_empty(), "labels off the left edge of their column {shifted:?}");
}

#[test]
fn mixed_language_sentences_keep_the_words_that_fit_before_the_ellipsis() {
    let ts = crate::thread_text_system();
    let font = ui_font(FontWeight::NORMAL);
    let width = |line: &str| text_width(line.to_owned(), PLAIN_SIZE, font.clone());
    let check = |message: &str, through: &str, expected: &str| {
        let room = width(&format!("{through}…")) + px(0.25);
        let shown = fit_words_with(&ts, message.to_owned().into(), PLAIN_SIZE, &font, room);
        assert_eq!(shown.as_ref(), expected, "{message}");
        assert!(width(&shown) <= room);
    };
    check("Token Managerがアップロードしたファイルは開けません。", "Token Managerがアップロードした", "Token Managerがアップロードした…");
    check("Token Manager上传的文件已损坏，请重新下载。", "Token Manager上传的文件已损坏，", "Token Manager上传的文件已损坏…");
    check("Token Managerは「請求書」をアップロードできません。", "Token Managerは「", "Token Managerは…");
    check("Token Managerの残りは12\u{202f}345\u{a0}MBです。", "Token Managerの残りは12\u{202f}3", "Token Managerの残りは…");
    check("Der Upload von „Rechnung“ ist fehlgeschlagen.", "Der Upload von „Rechnung“ ist fehlge", "Der Upload von „Rechnung“ ist…");
}

/// A sentence cut where there is no painter is whole where it fits,
/// else ends with the last word that fits, and before a bracket the
/// cut would leave open. Token Manager's footer cuts its notes with
/// this call, and its tests read what a note shows through it.
#[test]
fn a_sentence_is_cut_where_a_word_ends_without_a_painter() {
    let ts = crate::thread_text_system();
    let font = ui_font(FontWeight::NORMAL);
    let width = |t: &str| text_width(t.to_owned(), SMALL_SIZE, font.clone());
    let said: SharedString = "Codex uses Token Manager now (its service restarted).".into();
    assert_eq!(fit_words_with(&ts, said.clone(), SMALL_SIZE, &font, width(&said)), said);
    assert_eq!(fit_words_with(&ts, said.clone(), SMALL_SIZE, &font, width("Codex uses Token Manager no")).as_ref(), "Codex uses Token Manager…");
    assert_eq!(fit_words_with(&ts, said.clone(), SMALL_SIZE, &font, width("Codex uses Token Manager now (its serv")).as_ref(), "Codex uses Token Manager now…");

    let note: SharedString = "The accent color of “Cédar Market Customers” is blue.".into();
    for last in ["Céd", "Cédar Market Custo"] {
        let expected = format!("The accent color of “{last}…”");
        let shown = fit_words_with(&ts, note.clone(), SMALL_SIZE, &font, width(&expected));
        assert_eq!(shown.as_ref(), expected);
    }
    assert_eq!(fit_words_with(&ts, note, SMALL_SIZE, &font, width("The accent color of “Cé…”")).as_ref(), "The accent color of…");
    let name: SharedString = "“Ce\u{301}dar Market Customers” is blue.".into();
    assert_eq!(fit_words_with(&ts, name.clone(), SMALL_SIZE, &font, width("“Cé…”")).as_ref(), "…");
    let kept = "“Ce\u{301}d…”";
    assert_eq!(fit_words_with(&ts, name, SMALL_SIZE, &font, width(kept)).as_ref(), kept);
}
