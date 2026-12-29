use olo_rex_term::frame::Frame;
use olo_rex_vt::{GhosttyTerminal, RenderState, Rgb, TerminalTheme};

#[test]
fn changing_only_the_program_background_updates_the_saved_frame() {
    let theme = TerminalTheme::default();
    let mut term = GhosttyTerminal::new(40, 12).unwrap();
    term.apply_theme(&theme).unwrap();
    let mut state = RenderState::new().unwrap();
    let mut frame = Frame::new();
    for (bytes, expected) in [(b"\x1b[2J".as_slice(), theme.background), (b"\x1b]11;#721f53\x07", Rgb::new(114, 31, 83)), (b"\x1b]111\x07", theme.background)] {
        term.vt_write(bytes);
        frame.capture(&mut state, &term).unwrap();
        assert_eq!(state.colors().background, expected, "render state after {bytes:?}");
        assert_eq!(frame.header.as_ref().unwrap().0.background, expected, "saved frame after {bytes:?}");
        let revision = frame.revision;
        frame.capture(&mut state, &term).unwrap();
        assert_eq!(frame.revision, revision);
    }
}

#[test]
fn default_ink_cursor_and_palette_changes_reach_the_saved_frame_without_grid_writes() {
    let mut term = GhosttyTerminal::new(40, 12).unwrap();
    term.apply_theme(&TerminalTheme::default()).unwrap();
    let mut state = RenderState::new().unwrap();
    let mut frame = Frame::new();
    frame.capture(&mut state, &term).unwrap();
    let mut stale = vec![];
    for instruction in ["10;#197c72", "110", "12;#ee7371", "112", "4;41;#f5c65a", "104;41"] {
        let before = state.colors();
        term.vt_write(format!("\x1b]{instruction}\x07").as_bytes());
        frame.capture(&mut state, &term).unwrap();
        let current = state.colors();
        assert_ne!(before, current, "Expected OSC {instruction} to change colors");
        if frame.header.as_ref().unwrap().0 != current {
            stale.push(instruction);
        }
    }
    assert!(stale.is_empty(), "The saved frame missed {stale:?}");
}
