//! Safe Rust wrapper around `GhosttyTerminal`, plus Kitty image pixel access,
//! selection helpers, OSC 133 prompt navigation, formatting, and the `VtEngine` trait.

use std::{ffi::c_void, mem, ptr, slice, sync::Arc};

use crate::limits::{self, Budget};
use olo_sync::{Mutex, MutexGuard};

use crate::{
    color::TerminalTheme,
    error::{VtError, check},
    ffi,
    render::CursorStyle,
};

/// Active screen buffer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScreenKind {
    Primary,
    Alternate,
}

impl ScreenKind {
    pub fn from_ffi(v: ffi::GhosttyTerminalScreen) -> Self {
        match v {
            ffi::GHOSTTY_TERMINAL_SCREEN_ALTERNATE => Self::Alternate,
            _ => Self::Primary,
        }
    }
}

/// Scrollbar geometry reported by the terminal.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ScrollbarState {
    pub total: u64,
    pub offset: u64,
    pub len: u64,
}

impl ScrollbarState {
    /// Rows scrolled up from the live bottom (`0` = at the bottom).
    pub fn display_offset_from_bottom(&self) -> u64 {
        self.total.saturating_sub(self.offset.saturating_add(self.len))
    }

    /// Total scrollback history rows above the active screen.
    pub fn history_rows(&self) -> u64 {
        self.total.saturating_sub(self.len)
    }
}

/// What a program asked its terminal to copy ([`GhosttyTerminal::vt_write_answering`]): its
/// text, or how many bytes it was where that is more than the terminal takes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Copied {
    Text(Vec<u8>),
    TooLong(usize),
}

/// What a write to a program's terminal gave back: the terminal's answers to what it asked,
/// to write back to it in order, and the newest thing it asked to have copied.
#[derive(Debug, Default)]
pub struct Answered {
    pub answers: Vec<u8>,
    pub copied: Option<Copied>,
}

/// A style's faint (dim) flag, `GHOSTTY_STYLE_FLAG_FAINT` (a macro bindgen leaves out).
const FAINT: ffi::GhosttyStyleFlags = 1 << 2;

/// Formatted screen output kind.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FormatKind {
    Plain,
    Vt,
    Html,
}

/// Decoded RGBA8 Kitty graphics image pixels ready for GPU texture upload.
#[derive(Debug, Clone)]
pub struct DecodedKittyImage {
    pub id: u32,
    pub generation: u64,
    pub width: u32,
    pub height: u32,
    /// Tightly packed RGBA8 (`width * height * 4` bytes).
    pub rgba: Vec<u8>,
}

/// Memory usage breakdown reported by `libghostty-vt`.
#[derive(Debug, Clone, Copy, Default)]
pub struct TerminalMemoryUsage {
    pub compression_supported: bool,
    /// Physical grid-page bytes, including compressed pages.
    pub resident_bytes: u64,
    /// Address space reserved for pages, including spare pages.
    pub virtual_bytes: u64,
    /// Allocations charged to the pane heap (including images and attached searches).
    /// This overlaps image_bytes; it excludes grid page mappings and Rust-side render data.
    pub heap_bytes: usize,
    pub compressed_bytes: u64,
    pub image_bytes: u64,
    pub pages: u64,
    pub compressed_pages: u64,
}

/// Clean trait boundary abstracting the terminal engine.
pub trait VtEngine: Send {
    fn vt_write(&mut self, bytes: &[u8]);
    fn resize(&mut self, cols: u16, rows: u16, cell_width_px: u32, cell_height_px: u32) -> Result<(), VtError>;
    fn reset(&mut self);
    fn size(&self) -> (u16, u16);
    fn active_screen(&self) -> ScreenKind;
    fn scrollbar(&self) -> ScrollbarState;
    fn scroll_delta(&mut self, delta: isize) -> Result<(), VtError>;
    fn scroll_to_top(&mut self) -> Result<(), VtError>;
    fn scroll_to_bottom(&mut self) -> Result<(), VtError>;
    fn scroll_to_row(&mut self, row: usize) -> Result<(), VtError>;
    fn scroll_prompt_delta(&mut self, delta_prompts: isize) -> Result<(), VtError>;
    fn apply_theme(&mut self, theme: &TerminalTheme) -> Result<(), VtError>;
}

/// Safe owned wrapper around `GhosttyTerminal`.
pub struct GhosttyTerminal {
    owner: Arc<OwnedTerminal>,
}

pub(crate) struct Shared {
    revision: Mutex<u64>,
    pub budget: Budget,
}
impl Shared {
    pub fn new() -> Arc<Self> {
        Arc::new(Self { revision: Mutex::new(0), budget: Budget::new() })
    }
    pub fn change(&self) -> MutexGuard<'_, u64> {
        let mut revision = self.lock();
        *revision = revision.wrapping_add(1);
        revision
    }
    pub fn lock(&self) -> MutexGuard<'_, u64> {
        self.revision.lock().unwrap_or_else(|e| e.into_inner())
    }
}

struct OwnedTerminal {
    raw: ffi::GhosttyTerminal,
    shared: Arc<Shared>,
    // Only a visual Copy Mode selection owns a reference. Always take
    // the terminal lock before the slot and free it before the terminal.
    copy_start: Mutex<Option<ffi::GhosttyTrackedGridRef>>,
}

impl OwnedTerminal {
    fn clear_copy_start_locked(&self) {
        if let Some(cell) = self.copy_start.lock().unwrap_or_else(|e| e.into_inner()).take() {
            // SAFETY: Removing the owned handle transfers it to this call once.
            unsafe { ffi::ghostty_tracked_grid_ref_free(cell) };
        }
    }
}
// SAFETY: all wrapper access, including native destruction and dependent search
// or snapshot operations, takes shared.access. The allocator has no thread affinity.
unsafe impl Send for OwnedTerminal {}
// SAFETY: the immutable pointer is only used behind the same per-terminal lock.
unsafe impl Sync for OwnedTerminal {}

impl GhosttyTerminal {
    /// Create a grid of up to 262,144 cells with at most 4096 on either axis. It keeps
    /// [`limits::DEFAULT_SCROLLBACK_LINES`] lines of history, not the library's own 10,000
    /// bytes (a single page, about a thousand lines at 80 columns).
    pub fn new(cols: u16, rows: u16) -> Result<Self, VtError> {
        limits::grid(cols, rows)?;
        crate::sys::init()?;
        let shared = Shared::new();
        let mut raw = ptr::null_mut();
        // SAFETY: the grid is bounded, raw is writable, and shared keeps the
        // allocator alive until the last native terminal or decoder is freed.
        check(unsafe { ffi::ghostty_terminal_new(shared.budget.raw(), &mut raw, cols, rows) })?;
        let mut terminal = Self::owned(raw, shared)?;
        terminal.set_scrollback_lines(limits::DEFAULT_SCROLLBACK_LINES)?;
        Ok(terminal)
    }

    /// Keep at most `lines` lines of history, and at most [`limits::HISTORY_BYTES`] of it,
    /// whichever comes first. The library keeps whole pages, so it is about that many
    /// lines: a page holds a few hundred. Fewer than it has now: the oldest go at once.
    pub fn set_scrollback_lines(&mut self, lines: usize) -> Result<(), VtError> {
        let _access = self.shared().change();
        // SAFETY: each option copies one size_t from a live local, under the terminal's lock.
        unsafe {
            check(ffi::ghostty_terminal_set(self.raw(), ffi::GHOSTTY_TERMINAL_OPT_SCROLLBACK_MAX_BYTES, ptr::from_ref(&limits::HISTORY_BYTES).cast::<c_void>()))?;
            check(ffi::ghostty_terminal_set(self.raw(), ffi::GHOSTTY_TERMINAL_OPT_SCROLLBACK_MAX_LINES, ptr::from_ref(&lines).cast::<c_void>()))
        }
    }

    // Called only on successful native construction, with the originating allocator.
    pub(crate) fn owned(raw: ffi::GhosttyTerminal, shared: Arc<Shared>) -> Result<Self, VtError> {
        if raw.is_null() {
            return Err(VtError::InvalidValue);
        }
        Ok(Self { owner: Arc::new(OwnedTerminal { raw, shared, copy_start: Mutex::new(None) }) })
    }

    /// Adopt a native terminal.
    ///
    /// # Safety
    /// The caller transfers exclusive ownership of a live non-null terminal.
    /// Any custom allocator or callbacks must outlive it, support calls on
    /// any thread, and already be registered. There must be no
    /// outstanding search, decoder or other unsynchronized user of the handle.
    pub unsafe fn from_raw(raw: ffi::GhosttyTerminal) -> Self {
        Self { owner: Arc::new(OwnedTerminal { raw, shared: Shared::new(), copy_start: Mutex::new(None) }) }
    }

    pub(crate) fn shared(&self) -> &Arc<Shared> {
        &self.owner.shared
    }
    pub(crate) fn lock(&self) -> MutexGuard<'_, u64> {
        self.shared().lock()
    }
    pub(crate) fn retain_for_decoder(&self) -> Self {
        Self { owner: self.owner.clone() }
    }
    /// Borrowed handle. Any external native call must satisfy Ghostty's
    /// synchronization and lifetime rules, including access by a bound search.
    pub fn raw(&self) -> ffi::GhosttyTerminal {
        self.owner.raw
    }

    /// Feed raw VT bytes as [`Self::vt_write`] does, and say what the terminal answers to
    /// what they ask of it (where the cursor is, what the terminal is, what a mode or a
    /// colour is set to): the bytes to write back to the program, in order. And what the
    /// program asked to have copied (OSC 52, iTerm2's OSC 1337 Copy, kitty's OSC 5522), the
    /// newest of the write, to the standard clipboard alone: its text, where it is no
    /// longer than `most_copied` bytes, else how long it was. A program asking what is on
    /// the clipboard is never told it: OSC 52's `?` goes unanswered, OSC 5522's read is
    /// refused (EPERM). Nothing here can read one, and nothing of a person's clipboard is
    /// a program's to know. (A 5522 write is answered with how it went: DONE, or EPERM
    /// for what isn't the standard clipboard's text, and EFBIG past [`Self::limit_copies`].)
    ///
    /// For the terminal a program's PTY belongs to, which is the one that answers; a
    /// mirror of one (what an app draws) asks nothing answered, with `vt_write`. (Nobody
    /// answered on an Agent Armada host: a shell that asks where the cursor is before it
    /// draws its prompt waited, gave up and drew it at the foot of the screen, and a
    /// program that asks what the terminal can do was told nothing; 2026-12-04.)
    pub fn vt_write_answering(&mut self, bytes: &[u8], most_copied: usize) -> Answered {
        unsafe extern "C" fn answered(_terminal: ffi::GhosttyTerminal, userdata: *mut c_void, data: *const u8, len: usize) {
            if userdata.is_null() || data.is_null() || len == 0 {
                return;
            }
            // SAFETY: `userdata` is the `Effects` below, set for the length of the one call
            // that can reach here; `data` is readable for `len` bytes in the call.
            unsafe { (*userdata.cast::<Effects>()).answered.answers.extend_from_slice(std::slice::from_raw_parts(data, len)) };
        }
        unsafe extern "C" fn copied(_terminal: ffi::GhosttyTerminal, userdata: *mut c_void, write: *const ffi::GhosttyClipboardWrite) {
            if write.is_null() {
                return;
            }
            // SAFETY: `write` is libghostty's request, valid until this returns.
            let request = unsafe { &*write };
            let mut result = ffi::GHOSTTY_CLIPBOARD_WRITE_RESULT_UNSUPPORTED;
            // (The standard clipboard's alone, and never cleared: a program that asks to
            // empty the clipboard, or to set the selection's, is refused.)
            if !userdata.is_null() && request.location == ffi::GHOSTTY_CLIPBOARD_LOCATION_STANDARD && request.contents_len > 0 && !request.contents.is_null() {
                // SAFETY: `userdata` is the `Effects` below, set for this write alone; the
                // contents are `contents_len` entries, borrowed until this returns.
                let (effects, contents) = unsafe { (&mut *userdata.cast::<Effects>(), slice::from_raw_parts(request.contents, request.contents_len)) };
                let read = |s: &ffi::GhosttyString| -> &[u8] {
                    // SAFETY: a borrowed string of `len` bytes, valid until this returns.
                    if s.ptr.is_null() || s.len == 0 { &[] } else { unsafe { slice::from_raw_parts(s.ptr, s.len) } }
                };
                if let Some(text) = contents.iter().find(|c| read(&c.mime).starts_with(b"text/plain")) {
                    let data = read(&text.data);
                    if data.len() > effects.most_copied {
                        effects.answered.copied = Some(Copied::TooLong(data.len()));
                        result = ffi::GHOSTTY_CLIPBOARD_WRITE_RESULT_DENIED;
                    } else {
                        effects.answered.copied = Some(Copied::Text(data.to_vec()));
                        result = ffi::GHOSTTY_CLIPBOARD_WRITE_RESULT_SUCCESS;
                    }
                }
            }
            if let Some(reply) = request.reply {
                let said = ffi::GhosttyClipboardWriteReply { size: mem::size_of::<ffi::GhosttyClipboardWriteReply>(), result, remember: false };
                // SAFETY: the reply function libghostty gave, with its own request, within the callback.
                unsafe { reply(write, &said) };
            }
        }
        struct Effects {
            answered: Answered,
            most_copied: usize,
        }
        let mut effects = Effects { answered: Answered::default(), most_copied };
        let _access = self.shared().change();
        if bytes.is_empty() {
            return effects.answered;
        }
        let take: ffi::GhosttyTerminalWritePtyFn = Some(answered);
        let copy: ffi::GhosttyTerminalClipboardWriteFn = Some(copied);
        // SAFETY: the terminal is locked for all of this; the callbacks and their userdata
        // are set for this write alone and taken off before `effects` is let go, and the
        // options take their pointers as their values (as vt.h's own example does).
        unsafe {
            let raw = self.raw();
            let set = ffi::ghostty_terminal_set(raw, ffi::GHOSTTY_TERMINAL_OPT_USERDATA, ptr::from_mut(&mut effects).cast::<c_void>()) == ffi::GHOSTTY_SUCCESS;
            let answers = set && ffi::ghostty_terminal_set(raw, ffi::GHOSTTY_TERMINAL_OPT_WRITE_PTY, take.map_or(ptr::null(), |f| f as *const c_void)) == ffi::GHOSTTY_SUCCESS;
            let copies = set && ffi::ghostty_terminal_set(raw, ffi::GHOSTTY_TERMINAL_OPT_CLIPBOARD_WRITE, copy.map_or(ptr::null(), |f| f as *const c_void)) == ffi::GHOSTTY_SUCCESS;
            ffi::ghostty_terminal_vt_write(raw, bytes.as_ptr(), bytes.len());
            if copies {
                ffi::ghostty_terminal_set(raw, ffi::GHOSTTY_TERMINAL_OPT_CLIPBOARD_WRITE, ptr::null());
            }
            if answers {
                ffi::ghostty_terminal_set(raw, ffi::GHOSTTY_TERMINAL_OPT_WRITE_PTY, ptr::null());
            }
            ffi::ghostty_terminal_set(raw, ffi::GHOSTTY_TERMINAL_OPT_USERDATA, ptr::null());
        }
        effects.answered
    }

    /// The most a program's copy by kitty's clipboard protocol (OSC 5522) may hold, which
    /// the terminal keeps in memory as it comes (its own default is 64 MiB): one longer is
    /// refused whole (EFBIG, to the program), and never reaches [`Self::vt_write_answering`].
    /// (OSC 52's is bounded by how long an escape sequence may be.)
    pub fn limit_copies(&mut self, most: usize) {
        let _access = self.shared().change();
        // SAFETY: the option copies one size_t from a live local, under the terminal's lock.
        unsafe { ffi::ghostty_terminal_set(self.raw(), ffi::GHOSTTY_TERMINAL_OPT_CLIPBOARD_WRITE_MAX_BYTES, ptr::from_ref(&most).cast::<c_void>()) };
    }

    /// Feed raw VT bytes into the terminal state machine.
    pub fn vt_write(&mut self, bytes: &[u8]) {
        let _access = self.shared().change();
        if !bytes.is_empty() {
            // SAFETY: The terminal is locked and bytes is readable for exactly the supplied length.
            unsafe { ffi::ghostty_terminal_vt_write(self.raw(), bytes.as_ptr(), bytes.len()) };
        }
    }

    /// Resize grid and pixel cell dimensions (triggers reflow on primary screen).
    pub fn resize(&mut self, cols: u16, rows: u16, cell_width_px: u32, cell_height_px: u32) -> Result<(), VtError> {
        let _access = self.shared().change();
        limits::grid(cols, rows)?;
        if cell_width_px.checked_mul(u32::from(cols)).is_none() || cell_height_px.checked_mul(u32::from(rows)).is_none() {
            return Err(VtError::LimitExceeded);
        }
        // SAFETY: The exclusive lock covers reflow; grid and pixel extents fit their native types.
        check(unsafe { ffi::ghostty_terminal_resize(self.raw(), cols, rows, cell_width_px, cell_height_px) })
    }

    /// Full RIS reset preserving dimensions and default colors.
    pub fn reset(&mut self) {
        let _access = self.shared().change();
        // SAFETY: The live terminal is exclusively locked for reset.
        unsafe { ffi::ghostty_terminal_reset(self.raw()) };
    }

    /// The terminal's last directory report, empty until it has one.
    /// OSC 7 reports a URI. The caller must check its host before use.
    pub fn reported_directory(&self, limit: usize) -> Result<String, VtError> {
        let _access = self.lock();
        let mut pwd = ffi::GhosttyString::default();
        // SAFETY: PWD writes a GhosttyString. The terminal stays locked
        // until we have copied the borrowed bytes.
        unsafe {
            check(ffi::ghostty_terminal_get(self.raw(), ffi::GHOSTTY_TERMINAL_DATA_PWD, ptr::from_mut(&mut pwd).cast()))?;
        }
        if pwd.len == 0 {
            return Ok(String::new());
        }
        if pwd.len > limit {
            return Err(VtError::LimitExceeded);
        }
        if pwd.ptr.is_null() {
            return Err(VtError::InvalidValue);
        }
        // SAFETY: the nonempty report remains borrowed under the lock.
        let bytes = unsafe { slice::from_raw_parts(pwd.ptr, pwd.len) };
        std::str::from_utf8(bytes).map(str::to_owned).map_err(|_| VtError::InvalidValue)
    }

    /// Current `(cols, rows)`.
    pub fn size(&self) -> (u16, u16) {
        let _access = self.lock();
        self.size_locked()
    }

    pub(crate) fn size_locked(&self) -> (u16, u16) {
        let mut cols = 0u16;
        let mut rows = 0u16;
        // SAFETY: The terminal lock spans both getters; COLS and ROWS each write uint16_t.
        unsafe {
            if ffi::ghostty_terminal_get(self.raw(), ffi::GHOSTTY_TERMINAL_DATA_COLS, ptr::from_mut(&mut cols).cast::<c_void>()) != ffi::GHOSTTY_SUCCESS {
                return (0, 0);
            }
            if ffi::ghostty_terminal_get(self.raw(), ffi::GHOSTTY_TERMINAL_DATA_ROWS, ptr::from_mut(&mut rows).cast::<c_void>()) != ffi::GHOSTTY_SUCCESS {
                return (0, 0);
            }
        }
        (cols, rows)
    }

    pub fn active_screen(&self) -> ScreenKind {
        let _access = self.lock();
        let mut s = ffi::GHOSTTY_TERMINAL_SCREEN_PRIMARY;
        // SAFETY: ACTIVE_SCREEN writes one GhosttyTerminalScreen to the local output under the lock.
        unsafe {
            if ffi::ghostty_terminal_get(self.raw(), ffi::GHOSTTY_TERMINAL_DATA_ACTIVE_SCREEN, ptr::from_mut(&mut s).cast::<c_void>()) != ffi::GHOSTTY_SUCCESS {
                return ScreenKind::Primary;
            }
        }
        ScreenKind::from_ffi(s)
    }

    pub fn scrollbar(&self) -> ScrollbarState {
        let _access = self.lock();
        self.scrollbar_locked()
    }

    fn scrollbar_locked(&self) -> ScrollbarState {
        let mut sb = ffi::GhosttyTerminalScrollbar::default();
        // SAFETY: SCROLLBAR writes the fixed-layout GhosttyTerminalScrollbar to the local output.
        unsafe {
            if ffi::ghostty_terminal_get(self.raw(), ffi::GHOSTTY_TERMINAL_DATA_SCROLLBAR, ptr::from_mut(&mut sb).cast::<c_void>()) != ffi::GHOSTTY_SUCCESS {
                return ScrollbarState::default();
            }
        }
        ScrollbarState { total: sb.total, offset: sb.offset, len: sb.len }
    }

    pub fn is_viewport_at_bottom(&self) -> bool {
        let _access = self.lock();
        let mut at_bottom = true;
        // SAFETY: The locked terminal writes one bool for this data key.
        unsafe {
            if ffi::ghostty_terminal_get(self.raw(), ffi::GHOSTTY_TERMINAL_DATA_VIEWPORT_ACTIVE, ptr::from_mut(&mut at_bottom).cast::<c_void>()) != ffi::GHOSTTY_SUCCESS {
                return true;
            }
        }
        at_bottom
    }

    /// Pointer requested by the program, before the host applies a link or selection override.
    pub fn mouse_shape(&self) -> ffi::GhosttyMouseShape {
        let _access = self.lock();
        let mut shape = ffi::GHOSTTY_MOUSE_SHAPE_TEXT;
        // SAFETY: The locked terminal writes a GhosttyMouseShape for this key.
        let result = unsafe { ffi::ghostty_terminal_get(self.raw(), ffi::GHOSTTY_TERMINAL_DATA_MOUSE_SHAPE, ptr::from_mut(&mut shape).cast::<c_void>()) };
        if result == ffi::GHOSTTY_SUCCESS { shape } else { ffi::GHOSTTY_MOUSE_SHAPE_TEXT }
    }

    pub fn mouse_tracking(&self) -> bool {
        let _access = self.lock();
        let mut on = false;
        // SAFETY: The locked terminal writes one bool for this data key.
        unsafe {
            if ffi::ghostty_terminal_get(self.raw(), ffi::GHOSTTY_TERMINAL_DATA_MOUSE_TRACKING, ptr::from_mut(&mut on).cast::<c_void>()) != ffi::GHOSTTY_SUCCESS {
                return false;
            }
        }
        on
    }

    pub fn kitty_keyboard_flags(&self) -> u8 {
        let _access = self.lock();
        let mut flags = 0u8;
        // SAFETY: KITTY_KEYBOARD_FLAGS takes a uint8_t output.
        unsafe {
            if ffi::ghostty_terminal_get(self.raw(), ffi::GHOSTTY_TERMINAL_DATA_KITTY_KEYBOARD_FLAGS, ptr::from_mut(&mut flags).cast::<c_void>()) != ffi::GHOSTTY_SUCCESS {
                return 0;
            }
        }
        flags
    }

    /// Check whether a DEC private mode (e.g. `2004` bracketed paste, `1004` focus events) is set.
    pub fn dec_mode(&self, mode: u16) -> bool {
        let _access = self.lock();
        if mode > 0x7fff {
            return false;
        }
        let mut val = ffi::GhosttyTerminalModeConfig { mode, value: false };
        // SAFETY: MODE takes an initialized GhosttyTerminalModeConfig for both input and output.
        let res = unsafe { ffi::ghostty_terminal_get(self.raw(), ffi::GHOSTTY_TERMINAL_DATA_MODE, ptr::from_mut(&mut val).cast::<c_void>()) };
        res == ffi::GHOSTTY_SUCCESS && val.value
    }

    pub fn bracketed_paste_mode(&self) -> bool {
        self.dec_mode(2004)
    }

    pub fn focus_reporting_mode(&self) -> bool {
        self.dec_mode(1004)
    }

    pub fn set_default_cursor_style(&mut self, style: CursorStyle, blink: bool) -> Result<(), VtError> {
        let _access = self.shared().change();
        let st = style.to_ffi();
        // SAFETY: The setter copies the correctly typed cursor option while the terminal is locked.
        check(unsafe { ffi::ghostty_terminal_set(self.raw(), ffi::GHOSTTY_TERMINAL_OPT_DEFAULT_CURSOR_STYLE, ptr::from_ref(&st).cast::<c_void>()) })?;
        // SAFETY: The setter copies the correctly typed cursor option while the terminal is locked.
        check(unsafe { ffi::ghostty_terminal_set(self.raw(), ffi::GHOSTTY_TERMINAL_OPT_DEFAULT_CURSOR_BLINK, ptr::from_ref(&blink).cast::<c_void>()) })
    }

    /// Apply default foreground, background, cursor, and 256-color palette.
    pub fn apply_theme(&mut self, theme: &TerminalTheme) -> Result<(), VtError> {
        let _access = self.shared().change();
        let fg = theme.foreground.to_ffi();
        let bg = theme.background.to_ffi();
        let pal: [ffi::GhosttyColorRgb; 256] = theme.palette_256().map(|color| color.to_ffi());
        // SAFETY: All RGB values and the full 256-entry palette live through the setters; NULL resets cursor color.
        unsafe {
            check(ffi::ghostty_terminal_set(self.raw(), ffi::GHOSTTY_TERMINAL_OPT_COLOR_FOREGROUND, ptr::from_ref(&fg).cast::<c_void>()))?;
            check(ffi::ghostty_terminal_set(self.raw(), ffi::GHOSTTY_TERMINAL_OPT_COLOR_BACKGROUND, ptr::from_ref(&bg).cast::<c_void>()))?;
            if let Some(cur) = theme.cursor {
                let c = cur.to_ffi();
                check(ffi::ghostty_terminal_set(self.raw(), ffi::GHOSTTY_TERMINAL_OPT_COLOR_CURSOR, ptr::from_ref(&c).cast::<c_void>()))?;
            } else {
                check(ffi::ghostty_terminal_set(self.raw(), ffi::GHOSTTY_TERMINAL_OPT_COLOR_CURSOR, ptr::null()))?;
            }
            check(ffi::ghostty_terminal_set(self.raw(), ffi::GHOSTTY_TERMINAL_OPT_COLOR_PALETTE, pal.as_ptr().cast::<c_void>()))?;
        }
        Ok(())
    }

    pub fn scroll_delta(&mut self, delta: isize) -> Result<(), VtError> {
        // The entire bounded history fits in an i32. Avoid adding a user-supplied
        // isize::MAX to a nonzero viewport offset in the native scroll routine.
        if delta >= i32::MAX as isize {
            return self.scroll_to_bottom();
        }
        if delta <= i32::MIN as isize {
            return self.scroll_to_top();
        }
        let _access = self.shared().change();
        let mut behavior = ffi::GhosttyTerminalScrollViewport { tag: ffi::GHOSTTY_TERMINAL_SCROLL_VIEWPORT_DELTA, ..Default::default() };
        behavior.value.delta = delta;
        // SAFETY: The viewport tag selects the initialized union field (or no field) in this by-value argument.
        check(unsafe { ffi::ghostty_terminal_scroll_viewport(self.raw(), behavior) })
    }

    /// Negative pages move toward history. Round to a row only after scaling the whole count.
    pub fn scroll_pages(&mut self, pages: f64) -> Result<(), VtError> {
        if !pages.is_finite() {
            return Err(VtError::InvalidValue);
        }
        let lines = (pages * f64::from(self.size().1)).round();
        self.scroll_delta(lines as isize)
    }

    pub fn scroll_to_top(&mut self) -> Result<(), VtError> {
        let _access = self.shared().change();
        let behavior = ffi::GhosttyTerminalScrollViewport { tag: ffi::GHOSTTY_TERMINAL_SCROLL_VIEWPORT_TOP, ..Default::default() };
        // SAFETY: The viewport tag selects the initialized union field (or no field) in this by-value argument.
        check(unsafe { ffi::ghostty_terminal_scroll_viewport(self.raw(), behavior) })
    }

    pub fn scroll_to_bottom(&mut self) -> Result<(), VtError> {
        let _access = self.shared().change();
        let behavior = ffi::GhosttyTerminalScrollViewport { tag: ffi::GHOSTTY_TERMINAL_SCROLL_VIEWPORT_BOTTOM, ..Default::default() };
        // SAFETY: The viewport tag selects the initialized union field (or no field) in this by-value argument.
        check(unsafe { ffi::ghostty_terminal_scroll_viewport(self.raw(), behavior) })
    }

    pub fn scroll_to_row(&mut self, row: usize) -> Result<(), VtError> {
        let _access = self.shared().change();
        let mut behavior = ffi::GhosttyTerminalScrollViewport { tag: ffi::GHOSTTY_TERMINAL_SCROLL_VIEWPORT_ROW, ..Default::default() };
        behavior.value.row = row;
        // SAFETY: The viewport tag selects the initialized union field (or no field) in this by-value argument.
        check(unsafe { ffi::ghostty_terminal_scroll_viewport(self.raw(), behavior) })
    }

    /// Jump forward/backward by `delta_prompts` OSC 133 semantic prompts.
    pub fn scroll_prompt_delta(&mut self, delta_prompts: isize) -> Result<(), VtError> {
        let _access = self.shared().change();
        let mut behavior = ffi::GhosttyTerminalScrollViewport { tag: ffi::GHOSTTY_TERMINAL_SCROLL_VIEWPORT_DELTA_PROMPT, ..Default::default() };
        behavior.value.delta_prompt = delta_prompts;
        // SAFETY: The viewport tag selects the initialized union field (or no field) in this by-value argument.
        check(unsafe { ffi::ghostty_terminal_scroll_viewport(self.raw(), behavior) })
    }

    /// Look up the OSC 8 hyperlink URI at viewport `(col, row)`, if any.
    pub fn hyperlink_at_viewport(&self, col: u16, row: u32) -> Option<String> {
        let _access = self.lock();
        let mut pt = ffi::GhosttyPoint { tag: ffi::GHOSTTY_POINT_TAG_VIEWPORT, ..Default::default() };
        pt.value.coordinate = ffi::GhosttyPointCoordinate { x: col, y: row };
        let mut gref = ffi::GhosttyGridRef::default();
        // SAFETY: The VIEWPORT tag selects coordinate; the output is used only on success under this lock.
        if unsafe { ffi::ghostty_terminal_grid_ref(self.raw(), pt, &mut gref) } != ffi::GHOSTTY_SUCCESS {
            return None;
        }
        let mut needed = 0usize;
        // SAFETY: A live grid reference and NULL with zero capacity request only the required length.
        let res = unsafe { ffi::ghostty_grid_ref_hyperlink_uri(&gref, ptr::null_mut(), 0, &mut needed) };
        if res == ffi::GHOSTTY_SUCCESS && needed == 0 {
            return None;
        }
        if res != ffi::GHOSTTY_OUT_OF_SPACE || needed == 0 || needed > 1 << 20 {
            return None;
        }
        let mut buf = vec![0u8; needed];
        let mut written = 0usize;
        // SAFETY: The grid reference is still valid and the URI buffer is writable for its full length.
        if unsafe { ffi::ghostty_grid_ref_hyperlink_uri(&gref, buf.as_mut_ptr(), buf.len(), &mut written) } != ffi::GHOSTTY_SUCCESS {
            return None;
        }
        if written > buf.len() {
            return None;
        }
        buf.truncate(written);
        String::from_utf8(buf).ok()
    }

    /// Clear any active terminal selection.
    pub fn clear_selection(&mut self) -> Result<(), VtError> {
        let _access = self.shared().change();
        self.owner.clear_copy_start_locked();
        // SAFETY: NULL is the documented request to clear the selection on the locked terminal.
        check(unsafe { ffi::ghostty_terminal_set(self.raw(), ffi::GHOSTTY_TERMINAL_OPT_SELECTION, ptr::null()) })
    }

    /// Set a selection between two viewport cell coordinates (inclusive).
    pub fn set_viewport_selection(&mut self, start: (u16, u32), end: (u16, u32), rectangle: bool) -> Result<(), VtError> {
        self.select_cells(ffi::GHOSTTY_POINT_TAG_VIEWPORT, start, end, rectangle)
    }

    /// Inclusive selection in the full screen, with row zero at the start of scrollback.
    pub fn set_screen_selection(&mut self, start: (u16, u32), end: (u16, u32), rectangle: bool) -> Result<(), VtError> {
        self.select_cells(ffi::GHOSTTY_POINT_TAG_SCREEN, start, end, rectangle)
    }

    /// Pin the earliest selected cell. Ghostty can clip the display highlight
    /// to the new first row when all the selected rows have left history.
    pub fn set_copy_selection(&mut self, start: (u16, u32), end: (u16, u32), rectangle: bool) -> Result<(), VtError> {
        self.set_screen_selection(start, end, rectangle)?;
        let (x, y) = if start.1 <= end.1 { start } else { end };
        let mut point = ffi::GhosttyPoint { tag: ffi::GHOSTTY_POINT_TAG_SCREEN, ..Default::default() };
        point.value.coordinate = ffi::GhosttyPointCoordinate { x, y };
        let _access = self.lock();
        let mut saved = self.owner.copy_start.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(cell) = *saved {
            // SAFETY: This handle belongs to this terminal. The lock excludes both writes and destruction.
            check(unsafe { ffi::ghostty_tracked_grid_ref_set(cell, self.raw(), point) })
        } else {
            let mut cell = ptr::null_mut();
            // SAFETY: The selected screen coordinate was validated above and the output is writable.
            check(unsafe { ffi::ghostty_terminal_grid_ref_track(self.raw(), point, &mut cell) })?;
            *saved = Some(cell);
            Ok(())
        }
    }

    pub fn copy_selection_retained(&self) -> bool {
        let _access = self.lock();
        let Some(cell) = *self.owner.copy_start.lock().unwrap_or_else(|e| e.into_inner()) else { return false };
        // SAFETY: The terminal and its tracked reference are held under the same lock.
        unsafe { ffi::ghostty_tracked_grid_ref_has_value(cell) }
    }

    fn select_cells(&mut self, tag: ffi::GhosttyPointTag, start: (u16, u32), end: (u16, u32), rectangle: bool) -> Result<(), VtError> {
        let _access = self.shared().change();
        let sel = self.selection_locked(tag, start, end, rectangle)?;
        // SAFETY: The selection contains endpoints obtained from this same terminal without an intervening mutation.
        check(unsafe { ffi::ghostty_terminal_set(self.raw(), ffi::GHOSTTY_TERMINAL_OPT_SELECTION, ptr::from_ref(&sel).cast::<c_void>()) })
    }

    /// Keep the terminal locked until the formatter or selection setter has copied the endpoints.
    fn selection_locked(&self, tag: ffi::GhosttyPointTag, start: (u16, u32), end: (u16, u32), rectangle: bool) -> Result<ffi::GhosttySelection, VtError> {
        let mut s_pt = ffi::GhosttyPoint { tag, ..Default::default() };
        s_pt.value.coordinate = ffi::GhosttyPointCoordinate { x: start.0, y: start.1 };
        let mut e_pt = ffi::GhosttyPoint { tag, ..Default::default() };
        e_pt.value.coordinate = ffi::GhosttyPointCoordinate { x: end.0, y: end.1 };
        let mut sel = ffi::GhosttySelection { rectangle, ..Default::default() };
        // SAFETY: Both point tags select the coordinate member. The locked terminal owns each returned reference.
        check(unsafe { ffi::ghostty_terminal_grid_ref(self.raw(), s_pt, &mut sel.start) })?;
        // SAFETY: The second point has the same coordinate system and owner.
        check(unsafe { ffi::ghostty_terminal_grid_ref(self.raw(), e_pt, &mut sel.end) })?;
        Ok(sel)
    }

    /// Select the word under viewport `(col, row)`.
    pub fn select_word_at_viewport(&mut self, col: u16, row: u32) -> Result<bool, VtError> {
        let _access = self.shared().change();
        let mut pt = ffi::GhosttyPoint { tag: ffi::GHOSTTY_POINT_TAG_VIEWPORT, ..Default::default() };
        pt.value.coordinate = ffi::GhosttyPointCoordinate { x: col, y: row };
        let mut gref = ffi::GhosttyGridRef::default();
        // SAFETY: The VIEWPORT tag selects coordinate; the output is used only on success under this lock.
        let result = unsafe { ffi::ghostty_terminal_grid_ref(self.raw(), pt, &mut gref) };
        if matches!(result, ffi::GHOSTTY_INVALID_VALUE | ffi::GHOSTTY_NO_VALUE) {
            return Ok(false);
        }
        check(result)?;
        let opts = ffi::GhosttyTerminalSelectWordOptions { size: mem::size_of::<ffi::GhosttyTerminalSelectWordOptions>(), ref_: gref, boundary_codepoints: ptr::null(), boundary_codepoints_len: 0 };
        let mut sel = ffi::GhosttySelection::default();
        // SAFETY: The sized options borrow a current grid reference; NULL/zero requests default boundaries.
        let res = unsafe { ffi::ghostty_terminal_select_word(self.raw(), &opts, &mut sel) };
        if res == ffi::GHOSTTY_NO_VALUE {
            return Ok(false);
        }
        check(res)?;
        // SAFETY: The selection contains endpoints obtained from this same terminal without an intervening mutation.
        check(unsafe { ffi::ghostty_terminal_set(self.raw(), ffi::GHOSTTY_TERMINAL_OPT_SELECTION, ptr::from_ref(&sel).cast::<c_void>()) })?;
        Ok(true)
    }

    /// Select the logical line under viewport `(col, row)`.
    pub fn select_line_at_viewport(&mut self, col: u16, row: u32) -> Result<bool, VtError> {
        let _access = self.shared().change();
        let mut pt = ffi::GhosttyPoint { tag: ffi::GHOSTTY_POINT_TAG_VIEWPORT, ..Default::default() };
        pt.value.coordinate = ffi::GhosttyPointCoordinate { x: col, y: row };
        let mut gref = ffi::GhosttyGridRef::default();
        // SAFETY: The VIEWPORT tag selects coordinate; the output is used only on success under this lock.
        let result = unsafe { ffi::ghostty_terminal_grid_ref(self.raw(), pt, &mut gref) };
        if matches!(result, ffi::GHOSTTY_INVALID_VALUE | ffi::GHOSTTY_NO_VALUE) {
            return Ok(false);
        }
        check(result)?;
        let opts = ffi::GhosttyTerminalSelectLineOptions {
            size: mem::size_of::<ffi::GhosttyTerminalSelectLineOptions>(),
            ref_: gref,
            whitespace: ptr::null(),
            whitespace_len: 0,
            semantic_prompt_boundary: true,
        };
        let mut sel = ffi::GhosttySelection::default();
        // SAFETY: The sized options borrow a current grid reference; NULL/zero requests default boundaries.
        let res = unsafe { ffi::ghostty_terminal_select_line(self.raw(), &opts, &mut sel) };
        if res == ffi::GHOSTTY_NO_VALUE {
            return Ok(false);
        }
        check(res)?;
        // SAFETY: The selection contains endpoints obtained from this same terminal without an intervening mutation.
        check(unsafe { ffi::ghostty_terminal_set(self.raw(), ffi::GHOSTTY_TERMINAL_OPT_SELECTION, ptr::from_ref(&sel).cast::<c_void>()) })?;
        Ok(true)
    }

    /// Select the semantic OSC 133 command output block containing viewport `(col, row)`.
    pub fn select_output_at_viewport(&mut self, col: u16, row: u32) -> Result<bool, VtError> {
        let _access = self.shared().change();
        let mut pt = ffi::GhosttyPoint { tag: ffi::GHOSTTY_POINT_TAG_VIEWPORT, ..Default::default() };
        pt.value.coordinate = ffi::GhosttyPointCoordinate { x: col, y: row };
        let mut gref = ffi::GhosttyGridRef::default();
        // SAFETY: The VIEWPORT tag selects coordinate; the output is used only on success under this lock.
        let result = unsafe { ffi::ghostty_terminal_grid_ref(self.raw(), pt, &mut gref) };
        if matches!(result, ffi::GHOSTTY_INVALID_VALUE | ffi::GHOSTTY_NO_VALUE) {
            return Ok(false);
        }
        check(result)?;
        let mut sel = ffi::GhosttySelection::default();
        // SAFETY: The grid reference belongs to the locked terminal and sel is a writable output.
        let res = unsafe { ffi::ghostty_terminal_select_output(self.raw(), &gref, &mut sel) };
        if res == ffi::GHOSTTY_NO_VALUE {
            return Ok(false);
        }
        check(res)?;
        // SAFETY: The selection contains endpoints obtained from this same terminal without an intervening mutation.
        check(unsafe { ffi::ghostty_terminal_set(self.raw(), ffi::GHOSTTY_TERMINAL_OPT_SELECTION, ptr::from_ref(&sel).cast::<c_void>()) })?;
        Ok(true)
    }

    /// Select all content on the active screen + scrollback.
    pub fn select_all(&mut self) -> Result<bool, VtError> {
        let _access = self.shared().change();
        let mut sel = ffi::GhosttySelection::default();
        // SAFETY: The live locked terminal supplies both endpoints in sel on success.
        let res = unsafe { ffi::ghostty_terminal_select_all(self.raw(), &mut sel) };
        if res == ffi::GHOSTTY_NO_VALUE {
            return Ok(false);
        }
        check(res)?;
        // SAFETY: The selection contains endpoints obtained from this same terminal without an intervening mutation.
        check(unsafe { ffi::ghostty_terminal_set(self.raw(), ffi::GHOSTTY_TERMINAL_OPT_SELECTION, ptr::from_ref(&sel).cast::<c_void>()) })?;
        Ok(true)
    }

    /// Compare on the same terminal to discard delayed selection updates
    /// after a write, resize or new selection.
    pub fn revision(&self) -> u64 {
        *self.lock()
    }

    /// Whether anything is selected, asked without reading it out (a
    /// menu's Copy is enabled by it at every key that might be its
    /// shortcut: the text itself can be all of the scrollback).
    pub fn has_selection(&self) -> bool {
        let _access = self.lock();
        let mut sel = ffi::GhosttySelection::default();
        // SAFETY: The output is a GhosttySelection of this locked terminal, read and dropped here.
        let res = unsafe { ffi::ghostty_terminal_get(self.raw(), ffi::GHOSTTY_TERMINAL_DATA_SELECTION, ptr::from_mut(&mut sel).cast::<c_void>()) };
        res != ffi::GHOSTTY_NO_VALUE && check(res).is_ok()
    }

    /// Extract the currently selected text (unwrapped and trimmed like Ghostty).
    pub fn selection_text(&self) -> Result<Option<String>, VtError> {
        let _access = self.lock();
        let mut sel = ffi::GhosttySelection::default();
        // SAFETY: The output is a GhosttySelection; format_inner consumes its grid references before unlocking.
        let res = unsafe { ffi::ghostty_terminal_get(self.raw(), ffi::GHOSTTY_TERMINAL_DATA_SELECTION, ptr::from_mut(&mut sel).cast::<c_void>()) };
        if res == ffi::GHOSTTY_NO_VALUE {
            return Ok(None);
        }
        check(res)?;
        Ok(Some(self.format_inner(FormatKind::Plain, true, true, Some(&sel))?))
    }

    /// Format the active screen & scrollback as plain text, VT, or HTML.
    pub fn format(&self, kind: FormatKind, unwrap: bool, trim: bool) -> Result<String, VtError> {
        let _access = self.lock();
        self.format_inner(kind, unwrap, trim, None)
    }

    /// The last `lines` physical lines of plain text, including scrollback.
    /// Zero requests all of it. Reading leaves the viewport and selection alone.
    pub fn plain_text_tail(&self, lines: usize) -> Result<String, VtError> {
        let _access = self.lock();
        let mut end = u32::try_from(self.scrollbar_locked().total).map_err(|_| VtError::LimitExceeded)?;
        if lines == 0 || lines >= end as usize {
            return self.format_inner(FormatKind::Plain, false, true, None);
        }
        let last_col = self.size_locked().0.checked_sub(1).ok_or(VtError::InvalidValue)?;
        let lines = lines as u32;
        loop {
            let start = end.saturating_sub(lines);
            let selection = self.selection_locked(ffi::GHOSTTY_POINT_TAG_SCREEN, (0, start), (last_col, end - 1), false)?;
            let text = self.format_inner(FormatKind::Plain, false, true, Some(&selection))?;
            // The formatter omits empty rows at the end. Move the window up
            // by exactly that many rows, keeping blank lines within the text.
            let kept = text.lines().count() as u32;
            if start == 0 || kept >= lines {
                return Ok(text);
            }
            end = start + kept;
        }
    }

    fn format_inner(&self, kind: FormatKind, unwrap: bool, trim: bool, selection: Option<&ffi::GhosttySelection>) -> Result<String, VtError> {
        let mut fmt: ffi::GhosttyFormatter = ptr::null_mut();
        // SAFETY: The allocator and locked terminal outlive the scoped formatter and its guard.
        check(unsafe { ffi::ghostty_formatter_terminal_new(self.shared().budget.raw(), &mut fmt, self.raw()) })?;
        if fmt.is_null() {
            return Err(VtError::InvalidValue);
        }
        struct Guard(ffi::GhosttyFormatter);
        impl Drop for Guard {
            fn drop(&mut self) {
                // SAFETY: This guard has sole ownership of the formatter and runs while its terminal is still locked.
                unsafe { ffi::ghostty_formatter_free(self.0) };
            }
        }
        let guard = Guard(fmt);

        let emit = match kind {
            FormatKind::Plain => ffi::GHOSTTY_FORMATTER_FORMAT_PLAIN,
            FormatKind::Vt => ffi::GHOSTTY_FORMATTER_FORMAT_VT,
            FormatKind::Html => ffi::GHOSTTY_FORMATTER_FORMAT_HTML,
        };
        // SAFETY: The typed formatter options are copied, and any selected endpoints remain valid under the lock.
        unsafe {
            check(ffi::ghostty_formatter_set(guard.0, ffi::GHOSTTY_FORMATTER_OPT_EMIT, ptr::from_ref(&emit).cast::<c_void>()))?;
            check(ffi::ghostty_formatter_set(guard.0, ffi::GHOSTTY_FORMATTER_OPT_UNWRAP, ptr::from_ref(&unwrap).cast::<c_void>()))?;
            check(ffi::ghostty_formatter_set(guard.0, ffi::GHOSTTY_FORMATTER_OPT_TRIM, ptr::from_ref(&trim).cast::<c_void>()))?;
            if let Some(sel) = selection {
                check(ffi::ghostty_formatter_set(guard.0, ffi::GHOSTTY_FORMATTER_OPT_SELECTION, (sel as *const ffi::GhosttySelection).cast::<c_void>()))?;
            }
        }

        let bytes = collect_output(|writer| {
            // SAFETY: guard owns the formatter, its terminal remains locked,
            // and collect_output keeps the writer valid through the call.
            unsafe { ffi::ghostty_formatter_format(guard.0, writer) }
        })?;
        match String::from_utf8(bytes) {
            Ok(text) => Ok(text),
            Err(err) => Ok(String::from_utf8_lossy(err.as_bytes()).into_owned()),
        }
    }

    /// Retain unfinished input for snapshots taken in the middle of a VT or UTF-8 sequence.
    /// Call before writing the first byte of the sequence. Zero disables tracking.
    pub fn set_snapshot_continuation_limit(&mut self, bytes: usize) -> Result<(), VtError> {
        if bytes > limits::SNAPSHOT_BYTES {
            return Err(VtError::LimitExceeded);
        }
        let _access = self.shared().change();
        // SAFETY: The terminal is exclusively locked and the option copies one size_t.
        check(unsafe { ffi::ghostty_terminal_set(self.raw(), ffi::GHOSTTY_TERMINAL_OPT_CONTINUATION_MAX_BYTES, ptr::from_ref(&bytes).cast()) })
    }

    /// Encode this terminal to a `GHOSTSNP` binary snapshot (useful for testing and local state).
    pub fn encode_snapshot(&self) -> Result<Vec<u8>, VtError> {
        let _access = self.lock();
        collect_output(|writer| {
            // SAFETY: the terminal remains locked and the writer is live until encode returns.
            unsafe { ffi::ghostty_snapshot_encode(self.raw(), writer) }
        })
    }

    /// Compress idle scrollback pages (`incremental = true` does bounded work per call).
    pub fn compress_scrollback(&mut self, incremental: bool) -> bool {
        let _access = self.shared().change();
        let mode = if incremental { ffi::GHOSTTY_TERMINAL_COMPRESSION_MODE_INCREMENTAL } else { ffi::GHOSTTY_TERMINAL_COMPRESSION_MODE_FULL };
        let mut result = ffi::GHOSTTY_TERMINAL_COMPRESSION_RESULT_COMPLETE;
        // SAFETY: The exclusive lock covers page compression and result is the documented enum output.
        let code = unsafe { ffi::ghostty_terminal_compress(self.raw(), mode, &mut result) };
        code == ffi::GHOSTTY_SUCCESS && result == ffi::GHOSTTY_TERMINAL_COMPRESSION_RESULT_PENDING
    }

    /// Query the grid pages, image storage and native heap without decompressing history.
    /// RenderState, Rust-owned pixel copies, graphics textures and allocator overhead are separate.
    pub fn memory_usage(&self) -> TerminalMemoryUsage {
        let _access = self.lock();
        let mut m = ffi::GhosttyTerminalMemoryUsage { size: mem::size_of::<ffi::GhosttyTerminalMemoryUsage>(), ..Default::default() };
        // SAFETY: The output has the size and layout required by terminal.h; it contains only copied statistics.
        let result = unsafe { ffi::ghostty_terminal_get(self.raw(), ffi::GHOSTTY_TERMINAL_DATA_MEMORY_USAGE, ptr::from_mut(&mut m).cast::<c_void>()) };
        if result != ffi::GHOSTTY_SUCCESS {
            return TerminalMemoryUsage { heap_bytes: self.shared().budget.used(), ..Default::default() };
        }
        TerminalMemoryUsage {
            compression_supported: m.compression_supported,
            heap_bytes: self.shared().budget.used(),
            virtual_bytes: m.primary_virtual_bytes.saturating_add(m.alternate_virtual_bytes),
            resident_bytes: m.primary_resident_bytes.saturating_add(m.alternate_resident_bytes),
            compressed_bytes: m.primary_compressed_bytes.saturating_add(m.alternate_compressed_bytes),
            image_bytes: m.primary_image_bytes.saturating_add(m.alternate_image_bytes),
            pages: m.primary_pages.saturating_add(m.alternate_pages),
            compressed_pages: m.primary_compressed_pages.saturating_add(m.alternate_compressed_pages),
        }
    }

    /// The active screen's Kitty storage changes when deferred pixels arrive,
    /// even if the image ID, pixel generation and placement stay the same.
    pub fn kitty_storage_generation(&self) -> Option<u64> {
        let _access = self.lock();
        let mut storage: ffi::GhosttyKittyGraphics = ptr::null_mut();
        let mut generation = 0u64;
        // SAFETY: The terminal lock covers the borrowed handle. The generation
        // query writes a uint64_t as specified in kitty_graphics.h.
        unsafe {
            check(ffi::ghostty_terminal_get(self.raw(), ffi::GHOSTTY_TERMINAL_DATA_KITTY_GRAPHICS, ptr::from_mut(&mut storage).cast::<c_void>())).ok()?;
            if storage.is_null() {
                return None;
            }
            check(ffi::ghostty_kitty_graphics_get(storage, ffi::GHOSTTY_KITTY_GRAPHICS_DATA_GENERATION, ptr::from_mut(&mut generation).cast::<c_void>())).ok()?;
        }
        Some(generation)
    }

    /// Fetch decoded RGBA8 pixels for a Kitty graphics image by `image_id`.
    pub fn kitty_image_rgba(&self, image_id: u32) -> Option<DecodedKittyImage> {
        let _access = self.lock();
        let mut storage: ffi::GhosttyKittyGraphics = ptr::null_mut();
        // SAFETY: KITTY_GRAPHICS writes a borrowed handle; the lock covers its full use.
        if unsafe { ffi::ghostty_terminal_get(self.raw(), ffi::GHOSTTY_TERMINAL_DATA_KITTY_GRAPHICS, ptr::from_mut(&mut storage).cast::<c_void>()) } != ffi::GHOSTTY_SUCCESS || storage.is_null() {
            return None;
        }
        // SAFETY: The storage belongs to this locked terminal and the borrowed image is checked before use.
        let img = unsafe { ffi::ghostty_kitty_graphics_image(storage, image_id) };
        if img.is_null() {
            return None;
        }
        let mut width = 0u32;
        let mut height = 0u32;
        let mut generation = 0u64;
        let mut format = ffi::GHOSTTY_KITTY_IMAGE_FORMAT_RGBA;
        let mut pixels = ffi::GhosttyString::default();
        // SAFETY: The image stays live under the terminal lock; each output has the type required by kitty_graphics.h.
        unsafe {
            if ffi::ghostty_kitty_graphics_image_get(img, ffi::GHOSTTY_KITTY_GRAPHICS_IMAGE_DATA_PIXELS, ptr::from_mut(&mut pixels).cast::<c_void>()) != ffi::GHOSTTY_SUCCESS
                || pixels.ptr.is_null()
                || pixels.len == 0
            {
                return None;
            }
            check(ffi::ghostty_kitty_graphics_image_get(img, ffi::GHOSTTY_KITTY_GRAPHICS_IMAGE_DATA_WIDTH, ptr::from_mut(&mut width).cast::<c_void>())).ok()?;
            check(ffi::ghostty_kitty_graphics_image_get(img, ffi::GHOSTTY_KITTY_GRAPHICS_IMAGE_DATA_HEIGHT, ptr::from_mut(&mut height).cast::<c_void>())).ok()?;
            check(ffi::ghostty_kitty_graphics_image_get(img, ffi::GHOSTTY_KITTY_GRAPHICS_IMAGE_DATA_GENERATION, ptr::from_mut(&mut generation).cast::<c_void>())).ok()?;
            check(ffi::ghostty_kitty_graphics_image_get(img, ffi::GHOSTTY_KITTY_GRAPHICS_IMAGE_DATA_FORMAT, ptr::from_mut(&mut format).cast::<c_void>())).ok()?;
        }
        let len = limits::rgba_len(width, height)?;
        let channels = match format {
            ffi::GHOSTTY_KITTY_IMAGE_FORMAT_RGBA => 4,
            ffi::GHOSTTY_KITTY_IMAGE_FORMAT_RGB => 3,
            ffi::GHOSTTY_KITTY_IMAGE_FORMAT_GRAY_ALPHA => 2,
            ffi::GHOSTTY_KITTY_IMAGE_FORMAT_GRAY => 1,
            _ => return None,
        };
        if pixels.len != len / 4 * channels {
            return None;
        }
        // SAFETY: PIXELS returned a non-null pointer and the checked length matches the entire bounded image.
        let raw = unsafe { slice::from_raw_parts(pixels.ptr, pixels.len) };
        let rgba = match format {
            ffi::GHOSTTY_KITTY_IMAGE_FORMAT_RGBA => raw.to_vec(),
            ffi::GHOSTTY_KITTY_IMAGE_FORMAT_RGB => {
                let mut out = Vec::with_capacity(len);
                for &[red, green, blue] in raw.as_chunks::<3>().0 {
                    out.extend_from_slice(&[red, green, blue, 255]);
                }
                out
            }
            ffi::GHOSTTY_KITTY_IMAGE_FORMAT_GRAY_ALPHA => {
                let mut out = Vec::with_capacity(len);
                for &[gray, alpha] in raw.as_chunks::<2>().0 {
                    out.extend_from_slice(&[gray, gray, gray, alpha]);
                }
                out
            }
            ffi::GHOSTTY_KITTY_IMAGE_FORMAT_GRAY => {
                let mut out = Vec::with_capacity(len);
                for &v in raw {
                    out.extend_from_slice(&[v, v, v, 255]);
                }
                out
            }
            _ => return None,
        };
        Some(DecodedKittyImage { id: image_id, generation, width, height, rgba })
    }

    /// Advance playing Kitty graphics animations at monotonic clock `now_ms`.
    /// Returns `Some(next_ms)` when another animation frame is scheduled.
    pub fn kitty_animation_tick(&mut self, now_ms: u64) -> Option<u64> {
        let _access = self.shared().change();
        let mut storage: ffi::GhosttyKittyGraphics = ptr::null_mut();
        // SAFETY: KITTY_GRAPHICS writes a borrowed handle; the lock covers its full use.
        if unsafe { ffi::ghostty_terminal_get(self.raw(), ffi::GHOSTTY_TERMINAL_DATA_KITTY_GRAPHICS, ptr::from_mut(&mut storage).cast::<c_void>()) } != ffi::GHOSTTY_SUCCESS || storage.is_null() {
            return None;
        }
        let mut next_ms = 0u64;
        // SAFETY: The borrowed storage is exclusively locked; next_ms receives a uint64_t.
        let res = unsafe { ffi::ghostty_kitty_graphics_animation_tick(storage, now_ms, &mut next_ms) };
        (res == ffi::GHOSTTY_SUCCESS).then_some(next_ms)
    }

    /// Move across visible characters, with zero steps to align a cursor
    /// after changing rows. Walk only the necessary cells, skipping both
    /// the second column of a wide glyph and padding before a soft wrap.
    pub fn shift_viewport_column(&self, row: u32, col: u16, steps: isize) -> u16 {
        let _access = self.lock();
        let (cols, rows) = self.size_locked();
        let mut target = col.min(cols.saturating_sub(1));
        if row >= u32::from(rows) {
            return target;
        }
        let spacer =
            |x| self.grid_cell_locked(ffi::GHOSTTY_POINT_TAG_VIEWPORT, row, x).is_some_and(|(_, width)| matches!(width, ffi::GHOSTTY_CELL_WIDE_SPACER_TAIL | ffi::GHOSTTY_CELL_WIDE_SPACER_HEAD));
        while target > 0 && spacer(target) {
            target -= 1;
        }
        let mut at = target;
        let mut left = steps.unsigned_abs();
        while left > 0 {
            let Some(next) = (if steps < 0 { at.checked_sub(1) } else { at.checked_add(1).filter(|&x| x < cols) }) else { break };
            at = next;
            if !spacer(at) {
                target = at;
                left -= 1;
            }
        }
        target
    }

    /// Viewport row `row` cell by cell: a character for each column
    /// (the first of a cell's cluster; a space for an empty cell;
    /// `'\0'` for the second half of a wide character), and whether the
    /// row is wrapped onto the next (one line of the program's, over two
    /// rows). For what is looked for across rows by its place on each:
    /// a link under the pointer.
    pub fn viewport_row_cells(&self, row: u32) -> (Vec<char>, bool) {
        let _access = self.lock();
        let (cols, rows) = self.size_locked();
        if row >= rows as u32 {
            return (Vec::new(), false);
        }
        let mut out = Vec::with_capacity(cols as usize);
        let wrap = self.row_clusters_locked(ffi::GHOSTTY_POINT_TAG_VIEWPORT, row, cols, false, |_, chars| {
            out.push(chars.map_or('\0', |cp| cp.first().copied().and_then(char::from_u32).filter(|&c| c != '\0').unwrap_or(' ')));
        });
        (out, wrap)
    }

    /// Append the row to a search string. Each non-spacer cell contributes its byte offset and grid column.
    pub fn append_viewport_row(&self, row: u32, text: &mut String, columns: &mut Vec<(usize, u32, u16)>) -> bool {
        let _access = self.lock();
        let (cols, rows) = self.size_locked();
        if row >= u32::from(rows) {
            return false;
        }
        self.append_row_locked(ffi::GHOSTTY_POINT_TAG_VIEWPORT, row, cols, text, columns)
    }

    /// Read one row in absolute screen coordinates without moving the viewport.
    /// Each appended cluster records its UTF-8 offset, screen row and column.
    pub fn append_screen_row(&self, row: u32, text: &mut String, columns: &mut Vec<(usize, u32, u16)>) -> Option<bool> {
        if u64::from(row) >= self.scrollbar().total {
            return None;
        }
        let _access = self.lock();
        let (cols, _) = self.size_locked();
        Some(self.append_row_locked(ffi::GHOSTTY_POINT_TAG_SCREEN, row, cols, text, columns))
    }

    fn append_row_locked(&self, tag: ffi::GhosttyPointTag, row: u32, cols: u16, text: &mut String, columns: &mut Vec<(usize, u32, u16)>) -> bool {
        self.row_clusters_locked(tag, row, cols, true, |col, chars| {
            let Some(chars) = chars else { return };
            let start = text.len();
            columns.push((start, row, col));
            text.extend(chars.iter().copied().filter_map(char::from_u32).filter(|&ch| ch != '\0'));
            if text.len() == start {
                text.push(' ');
            }
        })
    }

    fn grid_cell_locked(&self, tag: ffi::GhosttyPointTag, row: u32, col: u16) -> Option<(ffi::GhosttyGridRef, ffi::GhosttyCellWide)> {
        let mut pt = ffi::GhosttyPoint { tag, ..Default::default() };
        pt.value.coordinate = ffi::GhosttyPointCoordinate { x: col, y: row };
        let mut gref = ffi::GhosttyGridRef::default();
        // SAFETY: The caller holds the terminal lock. Both tags use coordinates.
        if unsafe { ffi::ghostty_terminal_grid_ref(self.raw(), pt, &mut gref) } != ffi::GHOSTTY_SUCCESS {
            return None;
        }
        let mut raw: ffi::GhosttyCell = 0;
        let mut width = ffi::GHOSTTY_CELL_WIDE_NARROW;
        // SAFETY: The grid reference is current. These getters write a cell
        // and the width enum respectively, both under the same lock.
        unsafe {
            if ffi::ghostty_grid_ref_cell(&gref, &mut raw) == ffi::GHOSTTY_SUCCESS {
                let _ = ffi::ghostty_cell_get(raw, ffi::GHOSTTY_CELL_DATA_WIDE, ptr::from_mut(&mut width).cast());
            }
        }
        Some((gref, width))
    }

    fn row_clusters_locked(&self, tag: ffi::GhosttyPointTag, row: u32, cols: u16, skip_wrap_pad: bool, mut visit: impl FnMut(u16, Option<&[u32]>)) -> bool {
        let mut wrap = false;
        for col in 0..cols {
            let Some((gref, width)) = self.grid_cell_locked(tag, row, col) else {
                visit(col, Some(&[]));
                continue;
            };
            if col == 0 {
                let mut raw_row: ffi::GhosttyRow = 0;
                // SAFETY: The grid reference is current; the row getter writes one bool.
                unsafe {
                    if ffi::ghostty_grid_ref_row(&gref, &mut raw_row) == ffi::GHOSTTY_SUCCESS {
                        let _ = ffi::ghostty_row_get(raw_row, ffi::GHOSTTY_ROW_DATA_WRAP, ptr::from_mut(&mut wrap).cast());
                    }
                }
            }
            // A grid view keeps one entry per column. Search joins the
            // actual text on either side of the unused last column.
            if width == ffi::GHOSTTY_CELL_WIDE_SPACER_TAIL || (skip_wrap_pad && width == ffi::GHOSTTY_CELL_WIDE_SPACER_HEAD) {
                visit(col, None);
                continue;
            }
            let mut cp = [0u32; 8];
            let mut written = 0usize;
            // SAFETY: The grid reference remains current; the destination has the supplied number of uint32_t entries.
            let res = unsafe { ffi::ghostty_grid_ref_graphemes(&gref, cp.as_mut_ptr(), cp.len(), &mut written) };
            match res {
                ffi::GHOSTTY_SUCCESS if written <= cp.len() => visit(col, Some(&cp[..written])),
                ffi::GHOSTTY_OUT_OF_SPACE if written <= 1 << 18 => {
                    let mut long = vec![0u32; written];
                    // SAFETY: The grid reference is still locked and the buffer holds the requested number of codepoints.
                    if unsafe { ffi::ghostty_grid_ref_graphemes(&gref, long.as_mut_ptr(), long.len(), &mut written) } == ffi::GHOSTTY_SUCCESS && written <= long.len() {
                        visit(col, Some(&long[..written]));
                    } else {
                        visit(col, Some(&[0xfffd]));
                    }
                }
                ffi::GHOSTTY_OUT_OF_SPACE => visit(col, Some(&[0xfffd])),
                _ => visit(col, Some(&[])),
            }
        }
        wrap
    }

    /// Extract visible plain text of viewport row `row` (0-indexed from top of viewport).
    pub fn viewport_row_text(&self, row: u32) -> String {
        let _access = self.lock();
        self.row_text_locked(ffi::GHOSTTY_POINT_TAG_VIEWPORT, row)
    }

    /// Plain text of the *active* screen's row `row` (0-indexed from its
    /// top): where the program draws now, whether or not the pane is
    /// scrolled up into its history. What is read of an agent's screen
    /// (its prompt, its question, its state): a pane left scrolled up had
    /// no question as far as Auto Approve, Keep It Going and Activity could
    /// tell, its viewport's rows being history (`viewport_row_text`; the
    /// investigator of the Auto Approve report, 2026-11-27). On the
    /// alternate screen, which has no history, the two are one.
    pub fn active_row_text(&self, row: u32) -> String {
        let _access = self.lock();
        self.row_text_locked(ffi::GHOSTTY_POINT_TAG_ACTIVE, row)
    }

    /// The active screen's last `rows` rows, a line each, as [`Self::active_bottom_text`]
    /// reads them, and again with what is drawn faint (SGR 2) left out as blanks: one
    /// screen, read under one lock. A program's own hint in its input field is drawn faint (Claude Code's
    /// `Try "…"` is `ESC[2m … ESC[22m`, 2.1.339), a person's typed words are not: so whether
    /// a field holds a person's words is told by how they are drawn, never by what they
    /// say (a person who types the hint's own words has typed something).
    ///
    /// Returned with the same rows as read plainly, from the same screen: `(plain,
    /// unfaint)`, a row of one the row of the other.
    pub fn active_bottom_text_unfaint(&self, rows: u16) -> (String, String) {
        let _access = self.lock();
        let (_, all) = self.size_locked();
        let rows = all.saturating_sub(rows)..all;
        let read = |faint_blank: bool| rows.clone().map(|r| self.row_text_drawn_locked(ffi::GHOSTTY_POINT_TAG_ACTIVE, u32::from(r), faint_blank)).collect::<Vec<_>>().join("\n");
        (read(false), read(true))
    }

    /// The visible cursor's column and row in the active screen.
    pub fn active_cursor(&self) -> Option<(u16, u16)> {
        let _access = self.lock();
        let (mut x, mut y, mut visible) = (0_u16, 0_u16, false);
        // SAFETY: These queries take pointers to two u16s and a bool, respectively.
        unsafe {
            check(ffi::ghostty_terminal_get(self.raw(), ffi::GHOSTTY_TERMINAL_DATA_CURSOR_X, ptr::from_mut(&mut x).cast::<c_void>())).ok()?;
            check(ffi::ghostty_terminal_get(self.raw(), ffi::GHOSTTY_TERMINAL_DATA_CURSOR_Y, ptr::from_mut(&mut y).cast::<c_void>())).ok()?;
            check(ffi::ghostty_terminal_get(self.raw(), ffi::GHOSTTY_TERMINAL_DATA_CURSOR_VISIBLE, ptr::from_mut(&mut visible).cast::<c_void>())).ok()?;
        }
        visible.then_some((x, y))
    }

    /// Read the last physical rows of the active screen, joining only
    /// continuations recorded by the terminal. Keep hard line breaks
    /// and exclude scrollback even when the viewport is in history.
    pub fn active_bottom_lines(&self, rows: u16) -> Result<String, VtError> {
        let _access = self.lock();
        let (cols, height) = self.size_locked();
        if rows == 0 || height == 0 {
            return Ok(String::new());
        }
        let start = (0, u32::from(height.saturating_sub(rows)));
        let end = (cols.checked_sub(1).ok_or(VtError::InvalidValue)?, u32::from(height - 1));
        let selection = self.selection_locked(ffi::GHOSTTY_POINT_TAG_ACTIVE, start, end, false)?;
        self.format_inner(FormatKind::Plain, true, true, Some(&selection))
    }

    /// The active screen's last rows as text, a line each, from the
    /// fewest `least` rows back as far as `enough` asks, and never past
    /// the screen's top: for what an agent shows at its foot, where a
    /// question can stand taller than the rows usually read (two wrapped
    /// answers put Claude Code's question 35 rows over its footer in a
    /// 60-row pane, and the 30 rows read held its answers alone: a code
    /// review's 19, 2026-11-27). `enough` is asked of the text read so
    /// far (top row first) and says whether it is all that's wanted
    /// (`olo_agent_screen::question_above` says when it isn't); rows
    /// are read `least` more at a time. One reading where it is enough
    /// at once, as before: nothing is read that isn't asked for.
    pub fn active_bottom_text(&self, least: u16, mut enough: impl FnMut(&str) -> bool) -> String {
        // (`enough` is the caller's, asked with no lock held: one that asked
        // this terminal anything itself, its size, waited on its own lock
        // for ever, and every write and render with it (Astra, round 1).
        // Rows read after it was asked are of the screen it was asked of,
        // its revision unchanged; one changed meanwhile is read again from
        // its foot, four times at most for one that won't hold still.)
        let foot = |rows: u16| -> (std::collections::VecDeque<String>, u16, u16) {
            let step = least.max(1).min(rows.max(1));
            let top = rows.saturating_sub(step);
            ((top..rows).map(|r| self.row_text_locked(ffi::GHOSTTY_POINT_TAG_ACTIVE, u32::from(r))).collect(), top, step)
        };
        let (mut lines, mut top, mut step, mut seen) = {
            let access = self.lock();
            let (lines, top, step) = foot(self.size_locked().1);
            (lines, top, step, *access)
        };
        let mut again = 0;
        loop {
            let text = lines.iter().map(String::as_str).collect::<Vec<_>>().join("\n");
            if top == 0 || enough(&text) {
                return text;
            }
            let access = self.lock();
            if *access != seen && again < 4 {
                again += 1;
                seen = *access;
                (lines, top, step) = foot(self.size_locked().1);
                continue;
            }
            if *access != seen {
                // (A screen that won't hold still: all of it read at once,
                // under the lock, one screen, and the rows asked for found in
                // that, the predicate asked with no lock held. Rows of two
                // screens were joined, a question of one over the answers of
                // another: Astra, round 2.)
                let (_, rows) = self.size_locked();
                let all: Vec<String> = (0..rows).map(|r| self.row_text_locked(ffi::GHOSTTY_POINT_TAG_ACTIVE, u32::from(r))).collect();
                drop(access);
                let step = usize::from(least.max(1).min(rows.max(1)));
                let mut from = all.len().saturating_sub(step);
                loop {
                    let text = all[from..].join("\n");
                    if from == 0 || enough(&text) {
                        return text;
                    }
                    from = from.saturating_sub(step);
                }
            }
            let from = top.saturating_sub(step);
            for r in (from..top).rev() {
                lines.push_front(self.row_text_locked(ffi::GHOSTTY_POINT_TAG_ACTIVE, u32::from(r)));
            }
            top = from;
        }
    }

    /// A row's plain text by the point kind `tag` (viewport or active),
    /// trailing blanks trimmed, under the caller's access lock.
    fn row_text_locked(&self, tag: ffi::GhosttyPointTag, row: u32) -> String {
        self.row_text_drawn_locked(tag, row, false)
    }

    /// [`Self::row_text_locked`], and, `faint_blank`, what is drawn faint (SGR 2) left out
    /// as a blank.
    fn row_text_drawn_locked(&self, tag: ffi::GhosttyPointTag, row: u32, faint_blank: bool) -> String {
        let (cols, rows) = self.size_locked();
        if row >= rows as u32 {
            return String::new();
        }
        let mut out = String::with_capacity(cols as usize);
        let mut cp_buf = [0u32; 8];
        for col in 0..cols {
            let mut pt = ffi::GhosttyPoint { tag, ..Default::default() };
            pt.value.coordinate = ffi::GhosttyPointCoordinate { x: col, y: row };
            let mut gref = ffi::GhosttyGridRef::default();
            // SAFETY: Both tags (viewport, active) select a coordinate; the output is used only on success under the caller's access lock.
            if unsafe { ffi::ghostty_terminal_grid_ref(self.raw(), pt, &mut gref) } != ffi::GHOSTTY_SUCCESS {
                out.push(' ');
                continue;
            }
            if faint_blank {
                let mut style = ffi::GhosttyStyle::default();
                // SAFETY: The grid reference is current under the caller's access lock; the style is a plain struct written in place.
                let read = unsafe { ffi::ghostty_grid_ref_style(&gref, &mut style) } == ffi::GHOSTTY_SUCCESS;
                if read && style.flags & FAINT != 0 {
                    out.push(' ');
                    continue;
                }
            }
            let mut written = 0usize;
            // SAFETY: The grid reference remains current; the destination has the supplied number of uint32_t entries.
            let res = unsafe { ffi::ghostty_grid_ref_graphemes(&gref, cp_buf.as_mut_ptr(), cp_buf.len(), &mut written) };
            if res == ffi::GHOSTTY_SUCCESS && written > 0 && written <= cp_buf.len() {
                for &cp in &cp_buf[..written] {
                    if let Some(ch) = char::from_u32(cp) {
                        out.push(ch);
                    }
                }
            } else if res == ffi::GHOSTTY_OUT_OF_SPACE && written > 0 && written <= 1 << 18 {
                let mut dyn_cp = vec![0u32; written];
                let mut w2 = 0usize;
                // SAFETY: The grid reference remains current; the destination has the supplied number of uint32_t entries.
                if unsafe { ffi::ghostty_grid_ref_graphemes(&gref, dyn_cp.as_mut_ptr(), dyn_cp.len(), &mut w2) } == ffi::GHOSTTY_SUCCESS && w2 <= dyn_cp.len() {
                    for &cp in &dyn_cp[..w2] {
                        if let Some(ch) = char::from_u32(cp) {
                            out.push(ch);
                        }
                    }
                }
            } else {
                out.push(' ');
            }
        }
        out.truncate(out.trim_end().len());
        out
    }
}

/// How many cells a letter takes, by the terminal's own table (0: it
/// takes none of its own, as a combining mark or a control; 2: a wide
/// one). For laying out text the terminal hasn't been given: what is
/// typed and drawn ahead of the host's echo.
pub fn codepoint_width(c: char) -> u8 {
    // SAFETY: A pure function of its argument; no terminal is needed.
    unsafe { ffi::ghostty_unicode_codepoint_width(c as u32) }
}

impl VtEngine for GhosttyTerminal {
    fn vt_write(&mut self, bytes: &[u8]) {
        GhosttyTerminal::vt_write(self, bytes);
    }
    fn resize(&mut self, cols: u16, rows: u16, cell_width_px: u32, cell_height_px: u32) -> Result<(), VtError> {
        GhosttyTerminal::resize(self, cols, rows, cell_width_px, cell_height_px)
    }
    fn reset(&mut self) {
        GhosttyTerminal::reset(self);
    }
    fn size(&self) -> (u16, u16) {
        GhosttyTerminal::size(self)
    }
    fn active_screen(&self) -> ScreenKind {
        GhosttyTerminal::active_screen(self)
    }
    fn scrollbar(&self) -> ScrollbarState {
        GhosttyTerminal::scrollbar(self)
    }
    fn scroll_delta(&mut self, delta: isize) -> Result<(), VtError> {
        GhosttyTerminal::scroll_delta(self, delta)
    }
    fn scroll_to_top(&mut self) -> Result<(), VtError> {
        GhosttyTerminal::scroll_to_top(self)
    }
    fn scroll_to_bottom(&mut self) -> Result<(), VtError> {
        GhosttyTerminal::scroll_to_bottom(self)
    }
    fn scroll_to_row(&mut self, row: usize) -> Result<(), VtError> {
        GhosttyTerminal::scroll_to_row(self, row)
    }
    fn scroll_prompt_delta(&mut self, delta_prompts: isize) -> Result<(), VtError> {
        GhosttyTerminal::scroll_prompt_delta(self, delta_prompts)
    }
    fn apply_theme(&mut self, theme: &TerminalTheme) -> Result<(), VtError> {
        GhosttyTerminal::apply_theme(self, theme)
    }
}

impl Drop for OwnedTerminal {
    fn drop(&mut self) {
        let _access = self.shared.lock();
        self.clear_copy_start_locked();
        // SAFETY: this is the last owner, the allocator is live, and search operations are excluded.
        unsafe { ffi::ghostty_terminal_free(self.raw) };
    }
}

/// Native writers stream into a fallible, bounded Rust buffer. The two APIs
/// call the writer synchronously and never retain it.
fn collect_output(write: impl FnOnce(ffi::GhosttyWriter) -> ffi::GhosttyResult) -> Result<Vec<u8>, VtError> {
    struct Output {
        bytes: Vec<u8>,
        error: Option<VtError>,
    }
    unsafe extern "C" fn append(ctx: *mut c_void, data: *const u8, len: usize) -> bool {
        // SAFETY: ctx points to our Output throughout write. io.h supplies a
        // separate initialized byte slice valid for this invocation.
        let out = unsafe { &mut *ctx.cast::<Output>() };
        if len > limits::SNAPSHOT_BYTES - out.bytes.len() {
            out.error = Some(VtError::LimitExceeded);
            return false;
        }
        if out.bytes.try_reserve(len).is_err() {
            out.error = Some(VtError::OutOfMemory);
            return false;
        }
        // SAFETY: native output is non-null, len is bounded and the space is reserved.
        out.bytes.extend_from_slice(unsafe { slice::from_raw_parts(data, len) });
        true
    }
    let mut out = Output { bytes: Vec::new(), error: None };
    let result = write(ffi::GhosttyWriter { write: Some(append), userdata: ptr::from_mut(&mut out).cast() });
    if let Some(err) = out.error {
        return Err(err);
    }
    check(result)?;
    Ok(out.bytes)
}

#[cfg(test)]
mod memory_tests {
    use super::*;
    use crate::{RenderState, SnapshotDecoder, TerminalSearch};

    #[test]
    fn native_heap_released_after_both_drop_orders_and_snapshot_cancellation() {
        for terminal_first in [true, false] {
            let mut t = GhosttyTerminal::new(80, 24).unwrap();
            let accounting = t.shared().clone();
            assert!(accounting.budget.used() > 0);
            let mut s = TerminalSearch::new(&t).unwrap();
            t.vt_write(b"search me\r\n");
            s.set_needle(Some("search")).unwrap();
            s.run().unwrap();
            t.vt_write(b"\x1b_Ga=t,f=24,s=1,v=1,i=10;ESIz\x1b\\");
            assert_eq!(t.memory_usage().image_bytes, 3);
            let mut r = RenderState::new().unwrap();
            r.update(&t).unwrap();
            let memory = t.memory_usage();
            assert!(memory.pages > 0 && memory.resident_bytes > 0);
            assert!(memory.virtual_bytes >= memory.resident_bytes && memory.resident_bytes >= memory.compressed_bytes);
            let mut decoder = SnapshotDecoder::new(t.encode_snapshot().unwrap(), true, None).unwrap();
            let restored = decoder.ready().unwrap();
            let restored_accounting = restored.shared().clone();
            if terminal_first {
                drop(t);
                drop(s);
                drop(restored);
                drop(decoder);
            } else {
                drop(s);
                drop(t);
                drop(decoder);
                drop(restored);
            }
            assert_eq!(accounting.budget.used(), 0);
            assert_eq!(restored_accounting.budget.used(), 0);
        }
    }
}
