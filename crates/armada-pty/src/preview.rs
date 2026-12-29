//! The host's preview workers sleep until a subscribed terminal changes.
//! The reader never copies output into preview queues.

use super::PtySession;
use olo_armada_proto::helm_preview::{Frame, Ink, Layout, Row, Run};
use olo_rex_vt::GhosttyTerminal;
use olo_rex_vt::{CellWide, ProgramColors, RenderCell, RenderRow, RenderState, UnderlineStyle, VtError};
use olo_sync::Mutex;
use std::sync::{
    Arc, Weak,
    atomic::{AtomicBool, Ordering},
};

/// Registration, change notification and capture share the existing terminal
/// lock. This closes the gap between taking a frame and waiting for a write.
pub(super) struct Screen {
    term: GhosttyTerminal,
    watching: Vec<Weak<Signal>>,
    // Ghostty clears the terminal's dirty rows as it copies them. Every
    // viewer needs that same copy, which the last viewer frees on departure.
    preview: Weak<Mutex<RenderState>>,
    #[cfg(test)]
    pub(super) wakes: std::sync::atomic::AtomicUsize,
}

impl std::ops::Deref for Screen {
    type Target = GhosttyTerminal;
    fn deref(&self) -> &Self::Target {
        &self.term
    }
}

impl std::ops::DerefMut for Screen {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.term
    }
}

impl Screen {
    pub(super) fn new(term: GhosttyTerminal) -> Self {
        Self {
            term,
            watching: Vec::new(),
            preview: Weak::new(),
            #[cfg(test)]
            wakes: Default::default(),
        }
    }

    pub(super) fn changed(&mut self) {
        self.notify(false);
    }

    // A worker waiting for a slow client has already seen the dirty bit.
    // Wake it again so it can clear the tile without waiting for a receipt.
    pub(super) fn ended(&mut self) {
        self.notify(true);
    }

    fn notify(&mut self, ended: bool) {
        self.watching.retain(|watch| {
            let Some(signal) = watch.upgrade() else { return false };
            if !signal.dirty.swap(true, Ordering::Release) || ended {
                #[cfg(test)]
                self.wakes.fetch_add(1, Ordering::Relaxed);
                signal.worker.unpark();
            }
            true
        });
    }
}

struct Signal {
    dirty: AtomicBool,
    worker: std::thread::Thread,
}

/// One subscription on the calling worker. It never keeps the PTY alive.
pub struct Preview {
    session: Weak<PtySession>,
    signal: Arc<Signal>,
    state: Arc<Mutex<RenderState>>,
}

impl Drop for Preview {
    fn drop(&mut self) {
        if let Some(session) = self.session.upgrade() {
            let mine = Arc::downgrade(&self.signal);
            session.term.lock().unwrap_or_else(|e| e.into_inner()).watching.retain(|s| !s.ptr_eq(&mine));
        }
    }
}

impl Preview {
    pub fn subscribe(session: &Arc<PtySession>) -> Result<Self, VtError> {
        let signal = Arc::new(Signal { dirty: AtomicBool::new(true), worker: std::thread::current() });
        let mut term = session.term.lock().unwrap_or_else(|e| e.into_inner());
        let state = match term.preview.upgrade() {
            Some(state) => state,
            None => {
                let state = Arc::new(Mutex::new(RenderState::new()?));
                term.preview = Arc::downgrade(&state);
                state
            }
        };
        term.watching.push(Arc::downgrade(&signal));
        Ok(Self { session: Arc::downgrade(session), signal, state })
    }

    pub fn alive(&self) -> bool {
        self.session.upgrade().is_some_and(|s| s.is_alive())
    }

    pub fn dirty(&self) -> bool {
        self.signal.dirty.load(Ordering::Acquire)
    }

    /// A lost base needs a new complete frame even if the program is idle.
    pub fn refresh(&self) {
        self.signal.dirty.store(true, Ordering::Release);
    }

    pub fn capture(&mut self, watch: u64, tile: u16, revision: u64, cols: u16, rows: u16, detailed: bool) -> Result<Option<Frame>, VtError> {
        let session = self.session.upgrade().ok_or(VtError::InvalidValue)?;
        // Only viewers take this lock. Release it before building a viewer's
        // tile, keeping the cursor and dimensions from the same frame.
        let mut state = self.state.lock().map_err(|_| VtError::InvalidValue)?;
        let Some(screen) = read_with(&session, &mut state, &self.signal.dirty, detailed)? else { return Ok(None) };
        let (source_cols, source_rows) = state.size();
        let cursor = state.cursor();
        drop(state);
        let (cols, rows) = (cols.min(source_cols), rows.min(source_rows));
        // Keep a fresh prompt near the top visible until the screen fills.
        let cursor_bottom = cursor.viewport_pos.map_or(0, |(_, y)| y + 1);
        let used = screen.rows.iter().rposition(|r| r.cells.iter().any(|c| c.codepoint != 0 || c.bg.is_some())).map_or(0, |i| i as u16 + 1);
        let top = used.max(cursor_bottom).min(source_rows).saturating_sub(rows);
        let layout = (cols == source_cols && rows == source_rows).then(|| {
            let wrapped = screen
                .rows
                .iter()
                .enumerate()
                .filter(|(_, r)| r.wrap)
                .map(|(y, r)| {
                    let spacer = r.cells.last().is_some_and(|c| c.wide == CellWide::SpacerHead);
                    (y as u16, cols - u16::from(spacer && cols > 1))
                })
                .collect();
            let appearance = screen.own.as_ref().map(|own| {
                use olo_rex_vt::CursorStyle;
                let rgb = |c: olo_rex_vt::Rgb| [c.r, c.g, c.b];
                olo_armada_proto::helm_preview::Appearance {
                    own_colors: true,
                    foreground: own.foreground.map(rgb),
                    background: own.background.map(rgb),
                    cursor: own.cursor.map(rgb),
                    shape: match cursor.style {
                        CursorStyle::Bar => 1,
                        CursorStyle::Block => 2,
                        CursorStyle::Underline => 3,
                        CursorStyle::BlockHollow => 4,
                    },
                    wide: cursor.wide_tail,
                    blinking: cursor.blinking,
                    password: cursor.password_input,
                }
            });
            Layout { wrapped, cursor: cursor.viewport_pos.filter(|_| cursor.visible), alternate: screen.alternate, appearance }
        });
        let own = screen.own.as_ref().map(|own| &own.palette);
        let changed = screen.rows.into_iter().skip(top.into()).take(rows.into()).enumerate().map(|(y, row)| Row { y: y as u16, runs: runs(row.cells, cols, own) }).collect();
        Ok(Some(Frame { watch, tile, revision, frame_base: None, seq: screen.seq, source_cols, source_rows, top, cols, rows, omitted_right: cols < source_cols, layout, changed }))
    }
}

pub(super) struct Capture {
    alternate: bool,
    pub(super) seq: u64,
    pub(super) rows: Vec<RenderRow>,
    /// For a detailed picture.
    own: Option<ProgramColors>,
}

/// The screen as a plain picture has it, for the session's tests.
#[cfg(test)]
pub(super) fn read(session: &PtySession, state: &mut RenderState, dirty: &AtomicBool) -> Result<Option<Capture>, VtError> {
    read_with(session, state, dirty, false)
}

/// Asking for the program's colours marks the terminal's palette as changed, so a plain
/// picture, which has no place for them, doesn't.
fn read_with(session: &PtySession, state: &mut RenderState, dirty: &AtomicBool, detailed: bool) -> Result<Option<Capture>, VtError> {
    let (seq, alternate, own) = {
        // Only the worker waits for a busy lock. It wakes on release, with
        // no retries or timer. Ground includes both VT and UTF-8 boundaries.
        let term = session.term.lock().map_err(|_| VtError::InvalidValue)?;
        dirty.store(false, Ordering::Release);
        use olo_rex_vt::ffi;
        let mut stop = ffi::GhosttyTerminalWriteStop { size: std::mem::size_of::<ffi::GhosttyTerminalWriteStop>(), ..Default::default() };
        // SAFETY: the session lock guards this unshared terminal. A null
        // buffer of length zero probes the boundary without consuming input.
        let result = unsafe { ffi::ghostty_terminal_vt_write_until(term.raw(), std::ptr::null(), 0, ffi::GHOSTTY_TERMINAL_BOUNDARY_GROUND, &mut stop) };
        if result == ffi::GHOSTTY_NO_VALUE {
            return Ok(None);
        }
        if result != ffi::GHOSTTY_SUCCESS || stop.reached != ffi::GHOSTTY_TERMINAL_BOUNDARY_GROUND || !term.is_viewport_at_bottom() {
            return Err(VtError::InvalidValue);
        }
        state.begin_update(&term)?;
        let own = if detailed { Some(ProgramColors::of(&term)?) } else { None };
        (session.seq.load(Ordering::Acquire), term.active_screen() == olo_rex_vt::ScreenKind::Alternate, own)
    };
    state.end_update()?;
    let mut rows = state.extract_rows(&state.colors().palette, false)?;
    for row in &mut rows {
        row.raw = Default::default();
        for cell in &mut row.cells {
            if cell.style.invisible {
                *cell = RenderCell { codepoint: 0, grapheme: String::new(), wide: CellWide::Narrow, fg: None, bg: None, style: Default::default(), hyperlink: false };
            }
        }
    }
    Ok(Some(Capture { seq, rows, alternate, own }))
}

/// A row's runs. For a detailed picture, with which entries of the palette the program set
/// itself (`own`): a colour from one of those has no index, so it is drawn as it is.
fn runs(cells: Vec<RenderCell>, cols: u16, own: Option<&[bool; 256]>) -> Vec<Run> {
    let mut runs: Vec<Run> = Vec::new();
    for (x, cell) in cells.into_iter().take(cols.into()).enumerate() {
        let x = x as u16;
        let width = match cell.wide {
            CellWide::Wide if x + 1 < cols => 2,
            CellWide::Narrow => 1,
            _ => continue,
        };
        let ch = char::from_u32(cell.codepoint).filter(|c| !c.is_control()).unwrap_or(' ');
        let s = cell.style;
        if ch == ' ' && cell.grapheme.is_empty() && cell.bg.is_none() && !s.inverse && !s.strikethrough && !s.overline && s.underline == UnderlineStyle::None {
            continue;
        }
        let rgb = |c: olo_rex_vt::Rgb| [c.r, c.g, c.b];
        let marks = ((s.bold as u8) * Ink::BOLD)
            | ((s.faint as u8) * Ink::FAINT)
            | ((s.italic as u8) * Ink::ITALIC)
            | (((s.underline != UnderlineStyle::None) as u8) * Ink::UNDERLINE)
            | ((s.strikethrough as u8) * Ink::STRIKE)
            | ((s.inverse as u8) * Ink::INVERSE)
            | ((s.overline as u8) * Ink::OVERLINE);
        let mut ink = Ink { fg: cell.fg.map(rgb), bg: cell.bg.map(rgb), marks, ..Default::default() };
        if let Some(own) = own {
            let shared = |index: Option<u8>| index.filter(|&i| !own[usize::from(i)]);
            ink.palette = shared(s.fg_palette_index);
            ink.bg_palette = shared(s.bg_palette_index);
            ink.underline = match s.underline {
                UnderlineStyle::None | UnderlineStyle::Single => None,
                UnderlineStyle::Double => Some(2),
                UnderlineStyle::Curly => Some(3),
                UnderlineStyle::Dotted => Some(4),
                UnderlineStyle::Dashed => Some(5),
            };
            ink.underline_color = s.underline_color.map(rgb);
            ink.underline_palette = shared(s.underline_palette_index);
        }
        if width == 1
            && ch.is_ascii()
            && cell.grapheme.is_empty()
            && let Some(last) = runs.last_mut()
            && last.ink == ink
            && last.x + last.width == x
            && last.text.is_ascii()
            && last.text.len() == last.width as usize
        {
            last.text.push(ch);
            last.width += 1;
        } else {
            let text = if cell.grapheme.is_empty() { ch.to_string() } else { cell.grapheme };
            runs.push(Run { x, width, text, ink });
        }
    }
    runs
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{PtyEvent, PtyManager, PtySpawnConfig};
    use serde_json::{Value, json};
    use std::time::Duration;

    struct Live(Arc<PtySession>);

    impl Drop for Live {
        fn drop(&mut self) {
            self.0.terminate(Duration::from_millis(300));
        }
    }

    /// A picture says which colours are the palette's, letters and grounds alike, so a viewer
    /// draws them in its own scheme, and which ones the program set itself (OSC 4, 10, 11
    /// and 12), which every viewer draws as they are, also where the program set what the
    /// client's scheme already had: the next viewer's scheme has another. The scheme itself is
    /// not the program's, and is still the terminal's after its pictures are taken. A program
    /// that changes colours and writes no text is told of.
    #[test]
    fn a_picture_tells_the_palettes_colours_from_the_programs_own() {
        let script = "stty -echo; \
            printf '\\033[44mA\\033[0m\\033[48;5;214mB\\033[0m\\033[48;2;4;5;6mC\\033[0m\\r\\n\\033[41m\\033[K\\033[0m\\r\\n\\033[32mgreen\\033[0m\\033[4;58:5:9mU\\033[0m!'; read a; \
            printf '\\033]4;2;#010203\\033\\\\\\033]10;#e0e1e2\\033\\\\\\033]11;#101112\\033\\\\\\033]12;#aabbcc\\033\\\\'; read b; \
            printf '\\033]4;2;#0264c8;9;#0964c8\\033\\\\\\033]10;#010101\\033\\\\\\033]11;#fefefe\\033\\\\\\033]12;#090909\\033\\\\'; read c; \
            printf '\\033]104\\033\\\\\\033]110\\033\\\\\\033]111\\033\\\\\\033]112\\033\\\\'; read d";
        let (tx, events) = std::sync::mpsc::channel();
        let run = PtySpawnConfig {
            argv: vec!["/bin/sh".into(), "-c".into(), script.into()],
            cwd: std::env::temp_dir(),
            cols: 20,
            rows: 4,
            env: Default::default(),
            env_strip: Vec::new(),
            allow_token_pool: false,
            init: None,
            supervise: None,
            run: 0,
            personal: false,
            inherit: Default::default(),
            job: None,
            gate: None,
        };
        let session = Live(PtyManager::new().spawn("site".into(), "lead".into(), &run, Some(tx)).unwrap());
        // (Each write ends in what the one before didn't.)
        let through = |suffix: &[u8]| {
            let mut seen = Vec::new();
            while !seen.ends_with(suffix) {
                let PtyEvent::Output { bytes, .. } = events.recv_timeout(Duration::from_secs(60)).expect("the program's output, at its hang guard") else { panic!("not output") };
                seen.extend(bytes);
            }
        };
        let mut watch = Preview::subscribe(&session.0).unwrap();
        let mut picture = |revision| -> (Frame, Value) {
            assert!(watch.dirty(), "nothing said the colours changed");
            let frame = watch.capture(1, 0, revision, 500, 300, true).unwrap().unwrap();
            let value = serde_json::to_value(&frame).unwrap();
            (frame, value)
        };
        let ink = |picture: &Value, y: usize, run: usize| picture["changed"][y]["runs"][run]["ink"].clone();
        let own = |picture: &Value| ["foreground", "background", "cursor"].map(|k| picture["layout"]["appearance"][k].clone());
        // The underlined letter's colour, and the palette's entry it is.
        let line = |picture: &Value| ["underline_color", "underline_palette"].map(|k| ink(picture, 2, 1)[k].clone());
        let mut wrong = Vec::new();
        let mut same = |what: &str, got: Value, want: Value| {
            if got != want {
                wrong.push(format!("{what}: {got}, not {want}"));
            }
        };

        // The client's scheme first, as the project view gives it.
        through(b"!");
        let scheme: Vec<[u8; 3]> = (0..16).map(|i| [i, 100, 200]).collect();
        session.0.set_colors([1, 1, 1], [254, 254, 254], Some([9, 9, 9]), &scheme).unwrap();
        let (first, said) = picture(1);
        assert_eq!([ink(&said, 0, 0)["bg_palette"].clone(), ink(&said, 0, 1)["bg_palette"].clone(), ink(&said, 0, 2)["bg_palette"].clone()], [json!(4), json!(214), Value::Null]);
        assert_eq!(ink(&said, 0, 2)["bg"], json!([4, 5, 6]));
        let erased = &said["changed"][1]["runs"];
        assert_eq!((erased[0]["width"].clone(), ink(&said, 1, 0)["bg_palette"].clone()), (json!(20), json!(1)), "a line erased in red: {erased}");
        assert_eq!(ink(&said, 2, 0)["palette"], json!(2));
        assert_eq!(own(&said), [Value::Null, Value::Null, Value::Null], "the client's scheme was said to be the program's");
        same("a line in the palette's colour", json!(line(&said)), json!([[9, 100, 200], 9]));
        same("the host's word that indices leave out the program's own", said["layout"]["appearance"]["own_colors"].clone(), json!(true));

        // The program's own, no letter written.
        session.0.write_input(b"\n".to_vec()).unwrap();
        through(b"cc\x1b\\");
        let (second, said) = picture(2);
        assert_eq!((ink(&said, 2, 0)["fg"].clone(), ink(&said, 2, 0)["palette"].clone()), (json!([1, 2, 3]), Value::Null), "green as the program changed it");
        assert_eq!(own(&said), [json!([0xe0, 0xe1, 0xe2]), json!([0x10, 0x11, 0x12]), json!([0xaa, 0xbb, 0xcc])]);
        let change = second.changes(Some(&first)).expect("a change of colours alone is sent");
        assert_eq!(change.changed.iter().map(|r| r.y).collect::<Vec<_>>(), [2], "only the row in the changed colour");

        // The same colours as the client's scheme has, and as much the program's.
        session.0.write_input(b"\n".to_vec()).unwrap();
        through(b"0909\x1b\\");
        let (_, said) = picture(3);
        same("the program's own, as the scheme has them", json!(own(&said)), json!([[1, 1, 1], [254, 254, 254], [9, 9, 9]]));
        same("green, set to what it was", json!([ink(&said, 2, 0)["fg"], ink(&said, 2, 0)["palette"]]), json!([[2, 100, 200], null]));
        same("a line in an entry set to what it was", json!(line(&said)), json!([[9, 100, 200], null]));

        // And given back: the client's scheme again, none of it lost to taking the pictures.
        session.0.write_input(b"\n".to_vec()).unwrap();
        through(b"112\x1b\\");
        let (_, said) = picture(4);
        assert_eq!(ink(&said, 2, 0)["palette"], json!(2));
        assert_eq!(own(&said), [Value::Null, Value::Null, Value::Null]);
        same("the line given back", json!(line(&said)), json!([[9, 100, 200], 9]));
        let mut state = RenderState::new().unwrap();
        state.update(&session.0.term.lock().unwrap()).unwrap();
        let left = state.colors();
        let rgb = |c: olo_rex_vt::Rgb| [c.r, c.g, c.b];
        assert_eq!([left.foreground, left.background, left.cursor.unwrap()].map(rgb), [[1, 1, 1], [254, 254, 254], [9, 9, 9]]);
        assert_eq!(left.palette[..16].iter().map(|&c| rgb(c)).collect::<Vec<_>>(), scheme);

        // A viewer from before v3 hears none of it, and its pictures don't mark the terminal as
        // changed: the next one of the same screen has no row to read again.
        let plain = watch.capture(1, 0, 5, 500, 300, false).unwrap().unwrap();
        let plain = serde_json::to_string(&plain).unwrap();
        assert!(!plain.contains("palette") && !plain.contains("appearance"), "{plain}");
        watch.state.lock().unwrap().clean().unwrap();
        watch.capture(1, 0, 6, 500, 300, false).unwrap().unwrap();
        assert_eq!(watch.state.lock().unwrap().dirty(), olo_rex_vt::DirtyState::Clean, "a plain picture marked the terminal as changed");
        assert!(wrong.is_empty(), "{}", wrong.join("\n"));
    }
}
