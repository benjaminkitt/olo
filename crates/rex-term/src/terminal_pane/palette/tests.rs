use super::*;

const PAPER: Rgb = Rgb::new(0, 0, 0);
const EXACT: Rgb = Rgb::new(245, 125, 64);
const CLOSE: Rgb = Rgb::new(225, 145, 60);

fn cell(fg: Option<Rgb>, index: Option<u8>) -> RenderCell {
    RenderCell {
        codepoint: 'H' as u32,
        grapheme: String::new(),
        wide: Default::default(),
        fg,
        bg: None,
        style: olo_rex_vt::CellStyle { fg_palette_index: index, ..Default::default() },
        hyperlink: false,
    }
}

#[test]
fn truecolor_and_extended_text_share_the_match_but_program_ansi_and_default_ink_do_not() {
    let mut theme = TerminalTheme::default();
    theme.palette[..16].fill(PAPER);
    theme.palette[1] = EXACT;
    theme.palette[41] = CLOSE;
    let mut active = theme.palette_256();
    active[1] = CLOSE;
    let palette = Palette::new(&active, &theme, true);
    let mut ink = palette.row(1.);
    assert_eq!(palette.ansi[1], CLOSE);
    for (index, expected) in [(Some(41), EXACT), (Some(1), CLOSE), (None, EXACT), (Some(15), CLOSE)] {
        assert_eq!(ink.resolve(&cell(Some(CLOSE), index), 'H', CLOSE, PAPER, false), expected);
    }
    let rgb = cell(Some(CLOSE), None);
    assert_eq!(ink.resolve(&rgb, 'H', CLOSE, PAPER, false), EXACT);
    assert_eq!(ink.resolve(&rgb, 'H', CLOSE, PAPER, true), CLOSE);
    assert_eq!(ink.resolve(&cell(None, None), 'H', CLOSE, PAPER, false), CLOSE);
    assert_eq!(ink.resolve(&rgb, '█', CLOSE, PAPER, false), CLOSE);
    let mut inverted = cell(Some(PAPER), Some(0));
    inverted.style.inverse = true;
    inverted.bg = Some(CLOSE);
    assert_eq!(ink.resolve(&inverted, 'H', CLOSE, PAPER, false), EXACT);
    inverted.style.bg_palette_index = Some(1);
    assert_eq!(ink.resolve(&inverted, 'H', CLOSE, PAPER, false), CLOSE);
}

#[test]
fn contrast_follows_the_match_and_keeps_hidden_text_hidden() {
    let mut theme = TerminalTheme::default();
    theme.palette[..16].fill(PAPER);
    let active = theme.palette_256();
    let low = Rgb::new(8, 12, 10);
    let rgb = cell(Some(low), None);
    let normal = Palette::new(&active, &theme, false);
    assert_eq!(normal.row(1.).resolve(&rgb, 'H', low, PAPER, false), low);
    let forced = Palette::new(&active, &theme, true);
    let adjusted = forced.row(1.).resolve(&rgb, 'H', low, PAPER, false);
    assert!(adjusted.r >= 116 && adjusted.r == adjusted.g && adjusted.r == adjusted.b);
    assert_eq!(forced.row(1.).resolve(&rgb, 'H', low, low, false), low);
    assert_eq!(themes::legible(low, low, settings::MINIMUM_CONTRAST), low);
}

#[test]
fn a_white_status_bullet_stays_visible_on_the_light_terminal() {
    use olo_rex_vt::{GhosttyTerminal, RenderState};

    let white = Rgb::new(255, 255, 255);
    let mut theme = TerminalTheme { background: white, ..Default::default() };
    theme.palette[15] = white;
    let mut term = GhosttyTerminal::new(20, 6).unwrap();
    term.apply_theme(&theme).unwrap();
    term.vt_write("\x1b[97m●\x1b[0m PLUM\r\n\x1b[38;2;255;255;255m●\r\n\x1b[107m●\r\n\x1b[49;8m●\r\n\x1b[28;7m●".as_bytes());
    let mut screen = RenderState::new().unwrap();
    screen.update(&term).unwrap();
    let active = screen.colors().palette;
    let rows = screen.extract_rows(&active, true).unwrap();
    let palette = Palette::new(&active, &theme, false);
    let mut ink = palette.row(settings::MINIMUM_CONTRAST);
    for (i, row) in rows.iter().take(5).enumerate() {
        let mark = &row.cells[0];
        assert_eq!(mark.codepoint, '●' as u32);
        let fg = mark.fg.unwrap_or(theme.foreground);
        let bg = mark.bg.unwrap_or(theme.background);
        assert_eq!((fg, bg), (white, white));
        let shown = ink.resolve(mark, '●', fg, bg, false);
        if i < 2 {
            assert!(shown.contrast(white) >= 4.5, "invisible answer marker on row {i}: {shown:?}");
            assert_eq!(ink.resolve(mark, '●', fg, bg, true), white);
            assert_eq!(palette.row(1.).resolve(mark, '●', fg, bg, false), white);
        } else {
            assert_eq!(shown, white, "explicit background, concealment and reverse video stay unchanged");
        }
    }
}

#[test]
fn changing_only_a_masked_theme_entry_invalidates_forced_rows() {
    let mut theme = TerminalTheme::default();
    let active = theme.palette_256();
    let normal = Palette::new(&active, &theme, false);
    let forced = Palette::new(&active, &theme, true);
    theme.palette[1] = EXACT;
    assert_eq!(normal, Palette::new(&active, &theme, false));
    assert_ne!(forced, Palette::new(&active, &theme, true));
    let mut candidates = [PAPER; 16];
    candidates[7] = Rgb::new(180, 160, 128);
    candidates[9] = Rgb::new(180, 140, 128);
    assert_eq!(nearest(&candidates, Rgb::new(180, 150, 128)), candidates[7]);
}
