//! Screenshot, after Haiku's: takes a picture of the screen as it starts,
//! shows it, and offers to save it (any of several formats, into a folder
//! of your choice), copy it, or take a new one, of the whole screen or the
//! active window, with or without its border and the pointer, after a
//! delay. Our own window steps aside while a picture is taken. The first
//! picture is taken before there is a window (so it isn't in it): the
//! app's looper opens the window with it.
//!
//! `--silent [--window [ID]]` (⌘⇧3, Print Screen, Alt+Print Screen) saves one
//! straight into the folder, as `screenshotN`, with no window; `--region`
//! (⌘⇧4) lets you drag out part of the screen first (region.rs). However
//! it is saved, the picture goes on the clipboard with the file and its
//! path as text, and it is told of
//! in a notification in the screen's lower right, its picture to drag
//! out as the file, open, copy, show in Tracker or delete (saved.rs; not
//! with `--no-notification`, a script's, nor for the Screenshot portal's
//! `--for-app`). With `--to PATH` beside either, the picture goes to PATH
//! alone, and none of that happens (`destination`).

#[cfg(test)]
#[path = "../../../tools/dev/test_dir.rs"]
mod test_dir;
#[cfg(test)]
#[path = "../../../tools/dev/test_live.rs"]
mod test_live;

mod args;
mod backdrop;
mod bubble;
mod capture;
mod controls;
mod embedded;
pub use embedded::{CaptureChanged, CaptureMessage, CaptureParts, CaptureSession, capture_prompt};
mod inset;
mod library;

#[cfg(test)]
#[path = "../../../tools/dev/test_language.rs"]
mod test_language;

mod recording;
mod region;
mod saved;

use std::{
    path::{Path, PathBuf},
    sync::Arc,
};

use capture::{Format, Settings, Shot};
use olo_kit::{
    Bounds, Child, ClickEvent, ClipboardEntry, ClipboardItem, Corner, Corners, Cx, Element, FontWeight, Image, ImageFormat, ParentElement as _, Pixels, RenderImage, SharedString, Styled as _, View,
    WindowHandle, WindowOptions, canvas, clipboard, div,
    file_panel::{self, FilePanel, PanelResult},
    held_clipboard,
    instance::{self, Launch},
    menu::{self, Menu},
    metrics as m, point, px,
    save_folder::{self, FolderMenu, Picked},
    size, style, theme,
    widgets::{Button, CheckBox, MenuField, StringView, TextControl, TextField, TextFieldEvent, button_width, divider_for, open_alert, separator, text_field},
    words::tr,
};
use serde::{Deserialize, Serialize};

const APP_ID: &str = "olo.screenshot";

/// The window's width; it is as tall as its form needs (`Layout::height`).
const WIDTH: f32 = 580.0;
/// The preview's share of the window, beside the form.
const PREVIEW_W: f32 = 240.0;
/// The caption can move up by the leading above its text.
const CAPTION_ROOM: f32 = (m::LABEL_ROW - style::PLAIN_SIZE) / 2.0;
/// The preview's height over the form, in a window too narrow for the
/// two side by side: as wide as the window at the picture's shape, so
/// tall at least and at most.
const PREVIEW_OVER_LEAST: f32 = 120.0;
/// A screen's shape, before a picture's taken (16 by 10).
const DEFAULT_ASPECT: f32 = 1.6;
const PREVIEW_OVER_MOST: f32 = 260.0;
/// The least room the form takes beside the preview (its fields a
/// popup's longest choice wide): narrower, the preview goes over it.
const FORM_LEAST: f32 = 214.0;
/// The buttons' widths: Copy to Clipboard and New Screenshot (Record…
/// and Save are `BUTTON_MIN_WIDTH`).
const COPY_W: f32 = 130.0;
const NEW_W: f32 = 120.0;

enum Msg {
    /// A picture, or why not.
    Taken(Result<Shot, String>),
    /// The picture made small for the preview: which picture, the size in
    /// device pixels it was made for, and it (None: it couldn't be).
    Preview(u64, (u32, u32), Option<Arc<RenderImage>>),
    /// Saved: where, and the file written (its notification's receipt).
    Saved(Result<(PathBuf, olo_protocol::notifications::FileId), String>),
    Copied(Result<Vec<u8>, String>),
    /// The chosen folder went away or came back.
    FolderChanged,
    /// The choice checked, the folder in use and its first free name.
    Named(Option<PathBuf>, PathBuf, String),
    /// A recording asked for from the window started (it goes on by
    /// itself: we're done), or why not.
    Recording(Result<(), String>),
    /// The recording settings Record…'s ticks show.
    Recordings(olo_protocol::ScreenRecordingSettings, Encoders),
    /// The folder chosen in the panel.
    Folder(PathBuf),
    /// Record…'s menu, under the button.
    RecordMenu(Bounds<Pixels>),
    /// What was chosen from it.
    Record(String),
}

/// What the window's Record… records.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Record {
    Screen,
    /// The active window (the one behind ours).
    Window,
    /// Dragged out first.
    Region,
}

/// Said where there is none.
const NO_WINDOW: &str = "There is no active window to record.\n\nOpen or click the window you want to record, then choose Record Active Window again.";
/// Said where a recording is going, of whatever and by whomever.
const GOING_ALREADY: &str = "A recording is already in progress.\n\nOlo makes one recording at a time. To start another, first choose Stop Recording in the Record… menu.";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Busy {
    Taking,
    Saving,
    Copying,
}

#[derive(Default)]
struct Encoders {
    nvidia: bool,
    va_h264: bool,
    va_av1: bool,
}

impl Encoders {
    fn read() -> Self {
        let va = olo_video::vaapi::abilities();
        Self {
            nvidia: olo_system::gpus::list().iter().any(|g| g.vendor == 0x10de) && olo_video::nvenc::available(),
            va_h264: va.iter().any(|a| a.h264.is_some()),
            va_av1: va.iter().any(|a| a.av1.is_some()),
        }
    }

    fn supports(&self, encoder: &str, codec: &str) -> bool {
        match encoder {
            "cpu" => codec == "h264",
            "vaapi" => codec == "h264" && self.va_h264 || codec == "av1" && self.va_av1,
            "nvidia" => self.nvidia,
            _ => codec == "h264" || self.nvidia || codec == "av1" && self.va_av1,
        }
    }
}

#[derive(Default)]
struct RecordOptions {
    recordings: olo_protocol::ScreenRecordingSettings,
    encoders: Encoders,
}

impl RecordOptions {
    fn toggle(&mut self, what: &str) -> bool {
        let r = &mut self.recordings;
        match what {
            "sound-computer" | "sound-microphone" => {
                let (mut computer, mut mic) = sound_parts(&r.sound);
                if what == "sound-microphone" {
                    mic = !mic;
                } else {
                    computer = !computer;
                }
                r.sound = match (computer, mic) {
                    (true, true) => "both",
                    (true, false) => "computer",
                    (false, true) => "microphone",
                    (false, false) => "none",
                }
                .into();
            }
            "gif" => r.gif = !r.gif,
            "show-clicks" => r.show_clicks = !r.show_clicks,
            "show-keys" => r.show_keys = !r.show_keys,
            "background" => r.background = !r.background,
            "pointer-size" => r.pointer_size = if r.pointer_size > 1.0 { 1.0 } else { 1.5 },
            "smooth-pointer" => r.smooth_pointer = !r.smooth_pointer,
            "zoom-follow" => r.zoom_follow = !r.zoom_follow,
            "camera" => r.camera = if r.camera.is_empty() { "auto".into() } else { String::new() },
            c if c.starts_with("encoder-") => {
                r.encoder = c["encoder-".len()..].into();
                if !self.encoders.supports(&r.encoder, &r.codec) {
                    r.codec = if self.encoders.supports(&r.encoder, "h264") { "h264" } else { "av1" }.into();
                }
            }
            c if c.starts_with("codec-") => r.codec = c["codec-".len()..].into(),
            c if c.starts_with("countdown-") => r.countdown = c["countdown-".len()..].parse().unwrap_or(3),
            _ => return false,
        }
        true
    }

    /// Record…'s menu: what to record, or (one going on this display)
    /// Pause, Resume and Stop.
    fn record_menu(&self, going: Option<&olo_protocol::recording::Going>) -> Menu {
        match going {
            Some(g) => {
                let menu = Menu::new("Record");
                let menu = if g.paused { menu.item("Resume Recording", "resume") } else { menu.item("Pause Recording", "pause") };
                menu.item("Stop Recording", "stop")
            }
            None => {
                let r = &self.recordings;
                let (computer, mic) = sound_parts(&r.sound);
                Menu::new("Record")
                    .item("Record Screen", "screen")
                    .item("Record Active Window", "window")
                    .item("Record Region…", "region")
                    .separator()
                    .item("Record the Computer’s Sound", "sound-computer")
                    .checked(computer)
                    .enabled(!r.gif)
                    .item("Record the Microphone", "sound-microphone")
                    .checked(mic)
                    .enabled(!r.gif)
                    .separator()
                    .item("Show Clicks", "show-clicks")
                    .checked(r.show_clicks)
                    .item("Show Shortcuts", "show-keys")
                    .checked(r.show_keys)
                    .item("Larger Pointer", "pointer-size")
                    .checked(r.pointer_size > 1.0)
                    .item("Smooth Pointer", "smooth-pointer")
                    .checked(r.smooth_pointer)
                    .item("Zoom on Clicks", "zoom-follow")
                    .checked(r.zoom_follow)
                    .item("Show Camera", "camera")
                    .checked(!r.camera.is_empty())
                    .item("Window on a Background", "background")
                    .checked(r.background)
                    .separator()
                    .submenu(
                        [("auto", "Automatic"), ("vaapi", "Integrated GPU (VA-API)"), ("nvidia", "NVIDIA GPU (NVENC)"), ("cpu", "Processor")]
                            .into_iter()
                            .fold(Menu::new("Encode With"), |m, (id, label)| {
                                m.item(label, format!("encoder-{id}")).checked(r.encoder == id).enabled(self.encoders.supports(id, "h264") || self.encoders.supports(id, "av1"))
                            }),
                    )
                    .submenu(
                        [("h264", "H.264"), ("hevc", "HEVC"), ("av1", "AV1")]
                            .into_iter()
                            .fold(Menu::new("Video Format"), |m, (id, label)| m.item(label, format!("codec-{id}")).checked(r.codec == id).enabled(self.encoders.supports(&r.encoder, id))),
                    )
                    .item("Save as GIF", "gif")
                    .checked(r.gif)
                    .submenu(
                        [(0, "None"), (3, "3 Seconds"), (5, "5 Seconds"), (10, "10 Seconds")]
                            .into_iter()
                            .fold(Menu::new("Countdown"), |m, (n, label)| m.item(label, format!("countdown-{n}")).checked(r.countdown == n)),
                    )
                    .separator()
                    .item("Recordings…", "library")
            }
        }
    }
}

struct Screenshot {
    settings: Settings,
    /// Save always uses the folder shown in the menu. A worker checks
    /// whether the chosen folder is there and finds free names.
    folder: PathBuf,
    check_folder: std::sync::mpsc::Sender<Settings>,
    shot: Option<Shot>,
    /// Counts the pictures taken, so a late preview of an old one is
    /// dropped.
    taken: u64,
    /// The preview: the picture it's of (`taken`), its size in device
    /// pixels and the image. (A new picture the same size is another
    /// preview: New Screenshot kept showing the one before.)
    preview: Option<(u64, (u32, u32), Arc<RenderImage>)>,
    /// Which preview is wanted, and which is being made ([`Previews`]).
    previews: Previews,
    name: Child<TextField>,
    delay: Child<TextField>,
    /// The name as we proposed it; typing over it keeps the user's.
    proposed: String,
    busy: Option<Busy>,
    /// What happened last ("Copied to the clipboard"), under the preview.
    note: String,
    /// The usual folders, as "Save in:" names and offers them: Home,
    /// Desktop and Pictures, besides the chosen one.
    usual: save_folder::Usual,
    /// Saved: the window is gone and the app stays only to hand out
    /// where the picture went.
    holding: bool,
    /// The recording settings, for Record…'s ticks (the sound, GIF,
    /// clicks and keys shown).
    options: RecordOptions,
    save_recording: std::sync::mpsc::Sender<olo_protocol::ScreenRecordingSettings>,
}

#[derive(Serialize, Deserialize)]
struct Saved {
    /// The picture being shown (in the runtime dir; kept across a reload).
    png: Option<PathBuf>,
    name: String,
    // Older versions kept only the text in the Name field.
    proposed: Option<bool>,
}

/// `image` made `w` × `h` (device pixels) on a worker, area-averaged, as
/// it's drawn (BGRA): drawn one pixel to a device pixel, never scaled.
fn preview_of(image: &image::RgbaImage, w: u32, h: u32) -> Option<Arc<RenderImage>> {
    let small = image::imageops::thumbnail(image, w.max(1), h.max(1));
    let mut bgra = small.into_raw();
    for p in bgra.as_chunks_mut::<4>().0 {
        p.swap(0, 2);
    }
    let buffer = image::RgbaImage::from_raw(w.max(1), h.max(1), bgra)?;
    Some(Arc::new(RenderImage::new([image::Frame::new(buffer)])))
}

/// A preview: the picture it's of and its size in device pixels.
type Wanted = (u64, (u32, u32));

/// Which preview is wanted now, and its making: one worker at a time, so
/// sizes passed through on the way (a window being resized) aren't each
/// made, and one made late never takes the place of the one wanted.
#[derive(Default)]
struct Previews {
    /// The one wanted now: the one drawn, and the one made next.
    asked: Option<Wanted>,
    /// A worker is making one.
    making: bool,
    /// One that couldn't be made: not asked for again.
    unmade: Option<Wanted>,
}

impl Previews {
    /// `wanted` is wanted now (`have`, the one made last): Some where a
    /// worker should make it now; None where it's made, or one is being
    /// made (the next made for what's wanted then, as that one's in), or
    /// it couldn't be.
    fn want(&mut self, wanted: Wanted, have: Option<Wanted>) -> Option<Wanted> {
        self.asked = Some(wanted);
        if have == Some(wanted) || self.making || self.unmade == Some(wanted) {
            return None;
        }
        self.making = true;
        Some(wanted)
    }

    /// The worker's `made` is in (`ok`: it could be): whether it's kept,
    /// the one wanted now.
    fn made(&mut self, made: Wanted, ok: bool) -> bool {
        self.making = false;
        if !ok {
            self.unmade = Some(made);
            return false;
        }
        self.asked == Some(made)
    }
}

/// The window's parts (logical points, in the window).
struct Layout {
    /// The content's width it's laid out for.
    width: f32,
    /// Where the preview may go.
    area: Bounds<Pixels>,
    /// The preview beside the form (else over it).
    beside: bool,
    /// The form's rows ([`form_rows`]), its left and width.
    rows: [(f32, f32); 8],
    form_x: f32,
    form_w: f32,
    /// The buttons' widths ([`button_widths`]), and how many rows they
    /// take: one, two by two, or one a row.
    widths: [f32; 4],
    button_rows: usize,
    /// The first row of buttons' top, and the last's: the same where all
    /// four fit on one.
    buttons_y: f32,
    last_row: f32,
    /// The window's content's height: the form, then the buttons a
    /// spacing below it (a fixed height let "Save in:" go under them).
    height: f32,
}

/// The buttons' least widths, their words' in the language shown (the
/// kit measures them so: Copy to Clipboard, Record…, New Screenshot,
/// Save), the first and third no narrower than the design's own.
fn button_widths() -> [f32; 4] {
    [button_width("Copy to Clipboard", false).max(COPY_W), button_width("Record…", false), button_width("New Screenshot", false).max(NEW_W), button_width("Save", false)]
}

/// The window's parts at content width `width`: its own width
/// (`WIDTH`), or what tiling holds it at; the picture `aspect` (its width
/// over its height) and the buttons `widths` ([`button_widths`]). The
/// preview beside the form where the form has its least room there, its
/// first check box level with the preview's top; else over it, as wide
/// as the window at the picture's shape. The buttons on one row where
/// they fit; else two by two in columns, Save last at the right; else
/// one a row (words longer than English's). Rows of buttons a spacing
/// apart: room for Save's ring. (Laid out for `WIDTH` whatever its
/// width, a third of the smallest screen had Save and the form's fields
/// past the window's edge: QA, 2026-11-28.)
fn layout(width: f32, aspect: f32, widths: [f32; 4], scale: f32) -> Layout {
    // The aspect belongs to the image inside the two lines of the
    // bevel. Allow a whole pixel for its last row before fitting the
    // form below it.
    let border = 4.0 * style::line_pixels(scale);
    let inner_w = ((width - 2.0 * m::WINDOW_INSET) * scale).round() - border;
    let outer_h = (inner_w / aspect.max(0.1)).ceil() + border;
    let over_h = (outer_h / scale).ceil().clamp(PREVIEW_OVER_LEAST, PREVIEW_OVER_MOST);
    layout_over(width, over_h, widths)
}

/// [`layout`] with the preview over the form `over_h` tall (where it's
/// over it).
fn layout_over(width: f32, over_h: f32, widths: [f32; 4]) -> Layout {
    let inset = m::WINDOW_INSET;
    let beside = width - inset - PREVIEW_W - inset - m::SPACING - inset >= FORM_LEAST;
    let (form_x, form_top) = if beside { (inset + PREVIEW_W + inset + m::SPACING, inset - (m::MARK_ROW - m::MARK_SIZE) / 2.0) } else { (inset, inset + over_h + m::TIGHT + m::LABEL_ROW + m::SPACING) };
    let rows = form_rows(form_top);
    let (last_top, last_h) = rows[7];
    let buttons_y = last_top + last_h + m::SPACING;
    let [copy, record, new, save] = widths;
    let column = ((width - 2.0 * inset - m::SPACING) / 2.0).floor();
    // (Save's ring takes room on one row too, after its face: inside the
    // window's inset. Between it and New Screenshot, a spacing face to
    // face as between any two, its ring drawn into it, as the kit's
    // alerts have it.)
    let button_rows = if 2.0 * inset + copy + record + new + save + 3.0 * m::SPACING + DEFAULT_RING <= width {
        1
    } else if copy.max(new) <= column && record.max(save + 2.0 * DEFAULT_RING) <= column {
        2
    } else {
        4
    };
    let last_row = buttons_y + (button_rows - 1) as f32 * (m::CONTROL_HEIGHT + m::SPACING);
    let height = last_row + m::CONTROL_HEIGHT + inset;
    let area = if beside {
        let top_h = buttons_y - inset - inset;
        Bounds { origin: point(px(inset), px(inset)), size: size(px(PREVIEW_W), px(top_h - m::LABEL_ROW - m::TIGHT)) }
    } else {
        Bounds { origin: point(px(inset), px(inset)), size: size(px(width - 2.0 * inset), px(over_h)) }
    };
    Layout { width, area, beside, rows, form_x, form_w: width - inset - form_x, widths, button_rows, buttons_y, last_row, height }
}

/// Held by tiling `width` by `height`: its own layout where it fits;
/// else its preview (over the form) shorter by what's over, to its least;
/// else, taller even so, laid out beside the scroll bar the Frame shows
/// then, its preview at its least. (Laid out narrower whenever the wider
/// was taller, a height the narrower then fitted showed no bar and 14
/// points empty at its right: Neon's review, 2026-11-28.)
fn layout_held(width: f32, height: f32, aspect: f32, widths: [f32; 4], scale: f32) -> Layout {
    let l = layout(width, aspect, widths, scale);
    if l.height <= height + 0.5 {
        return l;
    }
    if !l.beside {
        let over = (f32::from(l.area.size.height) - (l.height - height)).floor();
        if over >= PREVIEW_OVER_LEAST {
            return layout_over(width, over, widths);
        }
    }
    layout_over(width - olo_kit::widgets::SCROLL_BAR, PREVIEW_OVER_LEAST, widths)
}

/// The width it lays out at in a window `vw` wide: its own; less the scroll
/// bar where the Frame, scrolling it (taller than the screen), widened
/// the window by it. (Laid out at the widened width, Save's ring ran into
/// the bar: Neon's review, 2026-11-28.)
fn unheld_width(vw: f32) -> f32 {
    if vw >= WIDTH + olo_kit::widgets::SCROLL_BAR - 0.5 { vw - olo_kit::widgets::SCROLL_BAR } else { vw }
}

/// A default button's ring, outside its face: Save's face is set in by it
/// so the ring ends where the fields over it do, and under Record…'s
/// edges in two columns (Opus's and Neon's reviews, 2026-11-28).
const DEFAULT_RING: f32 = 3.0;

impl Layout {
    /// Held `extra` taller than it by tiling: its buttons at the window's
    /// foot, a window's inset over it, as a BeOS dialog's are (they
    /// floated mid-window, a third of it empty under them: Opus's review,
    /// 2026-11-28).
    fn pinned(mut self, extra: f32) -> Layout {
        if extra > 0.5 {
            self.buttons_y += extra;
            self.last_row += extra;
            self.height += extra;
        }
        self
    }

    /// The buttons' places (left, top) and widths: Copy to Clipboard,
    /// Record…, New Screenshot, Save. On one row, Copy and Record… at the
    /// left and the others at the right; two by two, in two columns as
    /// wide as the window allows, edge to edge with the form, Save at the
    /// bottom right; or one a row, as wide as the form.
    fn buttons(&self) -> [(f32, f32, f32); 4] {
        let inset = m::WINDOW_INSET;
        let [copy, record, new, save] = self.widths;
        match self.button_rows {
            1 => {
                let save_x = self.width - inset - DEFAULT_RING - save;
                let new_x = save_x - m::SPACING - new;
                [(inset, self.buttons_y, copy), (inset + copy + m::SPACING, self.buttons_y, record), (new_x, self.last_row, new), (save_x, self.last_row, save)]
            }
            2 => {
                let column = ((self.width - 2.0 * inset - m::SPACING) / 2.0).floor();
                let right = self.width - inset - column;
                [(inset, self.buttons_y, column), (right, self.buttons_y, column), (inset, self.last_row, column), (right + DEFAULT_RING, self.last_row, column - 2.0 * DEFAULT_RING)]
            }
            _ => {
                let w = self.width - 2.0 * inset;
                let row = |i: f32| self.buttons_y + i * (m::CONTROL_HEIGHT + m::SPACING);
                [(inset, row(0.0), w), (inset, row(1.0), w), (inset, row(2.0), w), (inset + DEFAULT_RING, row(3.0), w - 2.0 * DEFAULT_RING)]
            }
        }
    }
}

/// The form's rows: each one's top and height, from the window's top,
/// the first at `top`. Check boxes, then the delay; a rule; the name,
/// the format and the folder.
fn form_rows(top: f32) -> [(f32, f32); 8] {
    let mut y = top;
    let mut rows = [(0.0, 0.0); 8];
    let heights = [m::MARK_ROW, m::MARK_ROW, m::MARK_ROW, m::CONTROL_HEIGHT, 6.0, m::CONTROL_HEIGHT, m::CONTROL_HEIGHT, m::CONTROL_HEIGHT];
    // The space before each row, after the gap between them all.
    let extra = [0.0, 0.0, 0.0, m::TIGHT, m::SPACING, m::SPACING, 0.0, 0.0];
    for i in 0..rows.len() {
        if i > 0 {
            y += m::TIGHT;
        }
        y += extra[i];
        rows[i] = (y, heights[i]);
        y += heights[i];
    }
    rows
}

impl Screenshot {
    fn folder_worker(cx: &Cx<Self>) -> std::sync::mpsc::Sender<Settings> {
        let to = cx.messenger();
        let (check, requests) = std::sync::mpsc::channel::<Settings>();
        std::thread::spawn(move || {
            let mut watching = None;
            let mut _watch = None;
            while let Ok(mut settings) = requests.recv() {
                while let Ok(new) = requests.try_recv() {
                    settings = new;
                }
                if settings.folder != watching {
                    watching = settings.folder.clone();
                    _watch = watching.as_ref().and_then(|path| {
                        let changed = to.clone();
                        // Moving an ancestor leaves the chosen directory
                        // and its own watch intact. Follow each component
                        // so the kit can recheck the path after a move.
                        let dirs = path.ancestors().take_while(|p| p.parent().is_some()).map(Path::to_owned);
                        let chosen = path.clone();
                        olo_kit::watch::watch_dir_entries(dirs, &[], move |paths| {
                            if paths.contains(&chosen) {
                                changed.send(Msg::FolderChanged);
                            }
                        })
                    });
                }
                let folder = settings.folder();
                let name = capture::next_name(&folder);
                if !to.send(Msg::Named(settings.folder, folder, name)) {
                    break;
                }
            }
        });
        check
    }

    fn recording_settings(cx: &Cx<Self>) -> std::sync::mpsc::Sender<olo_protocol::ScreenRecordingSettings> {
        // What Record…'s ticks show, read off the window's looper.
        let to = cx.messenger();
        let (save_recording, updates) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let options = olo_kit::settings::current().map(|s| s.screen_recording).unwrap_or_default();
            to.send(Msg::Recordings(options, Encoders::read()));
            while let Ok(mut options) = updates.recv() {
                while let Ok(new) = updates.try_recv() {
                    options = new;
                }
                if let Ok(mut c) = olo_protocol::Client::connect() {
                    let _ = c.request(&olo_protocol::Request::SetRecordingOptions { options });
                }
            }
        });
        save_recording
    }

    /// The window, showing the first picture taken (or saying why not).
    fn new(first: First, save_recording: std::sync::mpsc::Sender<olo_protocol::ScreenRecordingSettings>, cx: &mut Cx<Self>) -> Self {
        let First { settings, folder, shot, name, usual } = first;
        let name = text_field(cx, |f| f.name("Name").with_text(name.unwrap_or_default()));
        let delay = text_field(cx, |f| f.name("Delay").with_text(settings.delay.to_string()));
        cx.subscribe(&name, |s: &mut Screenshot, e: &TextFieldEvent, cx| match e {
            TextFieldEvent::Entered => s.save(cx),
            _ => cx.invalidate(),
        });
        cx.subscribe(&delay, |s: &mut Screenshot, e: &TextFieldEvent, cx| {
            if let TextFieldEvent::Changed = e {
                // Two digits at most, a minute at most.
                let text = s.delay.read(cx).text().to_owned();
                let digits: String = text.chars().filter(char::is_ascii_digit).take(2).collect();
                if digits != text {
                    let shown = digits.clone();
                    s.delay.update(cx, |f, cx| f.set_text(shown, cx));
                }
                let d = digits.parse::<u32>().unwrap_or(0).min(60);
                if d != s.settings.delay {
                    s.settings.delay = d;
                    s.settings_changed(cx);
                }
            }
        });
        // (Shown, or said, once the window is up.)
        cx.send(Msg::Taken(shot));
        Screenshot {
            settings,
            folder,
            check_folder: Self::folder_worker(cx),
            shot: None,
            taken: 0,
            preview: None,
            previews: Previews::default(),
            name,
            delay,
            proposed: String::new(),
            busy: Some(Busy::Taking),
            note: String::new(),
            usual,
            holding: false,
            options: Default::default(),
            save_recording,
        }
    }

    fn toggle(&mut self, what: &str) {
        if self.options.toggle(what) {
            let _ = self.save_recording.send(self.options.recordings.clone());
        }
    }

    fn name_text(&self, cx: &Cx<Self>) -> String {
        self.name.read(cx).text().to_owned()
    }

    /// Take a picture on a worker; our window steps aside (and comes back).
    fn take(&mut self, cx: &mut Cx<Self>) {
        self.busy = Some(Busy::Taking);
        self.note.clear();
        let settings = self.settings.clone();
        cx.work(move || capture::take(&settings, true), Msg::Taken);
        cx.invalidate();
    }

    fn propose_name(&self) {
        let _ = self.check_folder.send(self.settings.clone());
    }

    fn record_command(&mut self, command: &str, cx: &mut Cx<Self>) {
        if command.starts_with("encoder-") || command.starts_with("codec-") {
            self.toggle(command);
            cx.invalidate();
            return;
        }
        let what = match command {
            "sound-computer" | "sound-microphone" | "gif" | "show-clicks" | "show-keys" | "background" | "pointer-size" | "smooth-pointer" | "zoom-follow" | "camera" | "countdown-0"
            | "countdown-3" | "countdown-5" | "countdown-10" => {
                self.toggle(command);
                cx.invalidate();
                return;
            }
            // The recordings made (library.rs, a window of its own).
            "library" => {
                if let Ok(exe) = std::env::current_exe() {
                    let _ = olo_xdg::open::spawn(&[exe.into_os_string(), "--library".into()]);
                }
                return;
            }
            "screen" => Record::Screen,
            "window" => Record::Window,
            "region" => Record::Region,
            // The recorder's own --pause, --resume and --stop.
            flag => {
                let flag = format!("--{flag}");
                std::thread::spawn(move || {
                    if let Ok(exe) = std::env::current_exe() {
                        let _ = std::process::Command::new(exe).arg(flag).stdout(std::process::Stdio::null()).status();
                    }
                });
                return;
            }
        };
        self.record(what, cx);
    }

    /// Record `what` (the pointer in it as the window has it): our window
    /// steps aside, the recorder starts on its own (Deskbar's record
    /// light, ⌘⇧6 or Stop Recording finish it, and it tells when it's
    /// saved), and we're done. One that is going already goes on, and one
    /// of a window needs a window: neither is recorded as something else.
    fn record(&mut self, what: Record, cx: &mut Cx<Self>) {
        let pointer = self.settings.pointer;
        let (encoder, codec) = (self.options.recordings.encoder.clone(), self.options.recordings.codec.clone());
        cx.work(
            move || {
                let failed = |why: String| format!("{}\n\n{why}", tr("Couldn’t start the recorder."));
                // (It may have begun since the menu was opened, from an agent
                // or by the shortcut. The recorder would refuse too, but only
                // to its standard error, with our window gone.)
                let none_going = || match recording::is_going() {
                    Ok(false) => Ok(()),
                    Ok(true) => Err(GOING_ALREADY.to_owned()),
                    Err(e) => Err(failed(e)),
                };
                none_going()?;
                let active = capture::step_aside().map_err(failed)?;
                none_going()?;
                let exe = std::env::current_exe().map_err(|e| failed(e.to_string()))?;
                let mut cmd = std::process::Command::new(exe);
                cmd.args(["--toggle-record", recording::ONLY_START, "--encoder", &encoder, "--codec", &codec]).stdin(std::process::Stdio::null()).stdout(std::process::Stdio::null());
                match (what, active) {
                    (Record::Window, Some(id)) => {
                        cmd.args(["--window", &id.to_string()]);
                    }
                    (Record::Window, None) => return Err(NO_WINDOW.to_owned()),
                    (Record::Region, _) => {
                        cmd.arg("--region");
                    }
                    (Record::Screen, _) => {}
                }
                if !pointer {
                    cmd.arg("--no-pointer");
                }
                cmd.spawn().map(|_| ()).map_err(|e| failed(e.to_string()))
            },
            Msg::Recording,
        );
    }

    fn show_error(&self, message: String, cx: &mut Cx<Self>) {
        open_alert(cx, "Screenshot", "warning", &message, &["OK"], |_, _| {});
    }

    fn can_save(&self, cx: &Cx<Self>) -> bool {
        self.busy.is_none() && self.shot.is_some() && !self.name_text(cx).trim().is_empty()
    }

    fn save(&mut self, cx: &mut Cx<Self>) {
        if !self.can_save(cx) {
            return;
        }
        let Some(shot) = self.shot.clone() else { return };
        let folder = self.folder.clone();
        let name = self.name_text(cx);
        let proposed = name == self.proposed;
        let format = self.settings.format;
        self.busy = Some(Busy::Saving);
        cx.work(move || capture::save_from_window(&shot, &folder, (!proposed).then_some(name.as_str()), format), Msg::Saved);
        cx.invalidate();
    }

    fn copy(&mut self, cx: &mut Cx<Self>) {
        let Some(shot) = self.shot.clone() else { return };
        self.busy = Some(Busy::Copying);
        cx.work(move || std::fs::read(&shot.png).map_err(|e| e.to_string()), Msg::Copied);
        cx.invalidate();
    }

    fn settings_changed(&mut self, cx: &mut Cx<Self>) {
        self.settings.store();
        cx.invalidate();
    }

    fn choose_folder(&mut self, cx: &mut Cx<Self>) {
        // (The panel answers on its own looper: it tells this window.)
        let to = cx.messenger();
        file_panel::show("Choose a Folder", FilePanel::folder(self.folder.clone()), move |a| {
            if let PanelResult::Chosen(dir) = a.result {
                to.send(Msg::Folder(dir));
            }
        });
    }

    /// The picture's shape, its width over its height (before one's
    /// taken, a screen's).
    fn aspect(&self) -> f32 {
        self.shot.as_ref().map_or(DEFAULT_ASPECT, |s| s.image.width().max(1) as f32 / s.image.height().max(1) as f32)
    }

    /// The preview's frame for the picture, on device pixels at `scale`,
    /// in layout `l`: its outer bounds (the sunken frame two lines round
    /// it) and the picture's size inside, in device pixels.
    fn frame(&self, scale: f32, l: &Layout) -> (Bounds<Pixels>, Option<(u32, u32)>) {
        let area = l.area;
        let Some(shot) = &self.shot else { return (area, None) };
        let dev = |v: f32| (v * scale).round();
        // The sunken frame's two lines, in device pixels (as style::inset
        // takes them off).
        let edge = 2.0 * style::line_pixels(scale);
        // The space inside the frame, in device pixels.
        let (iw, ih) = (dev(f32::from(area.size.width)) - 2.0 * edge, dev(f32::from(area.size.height)) - 2.0 * edge);
        let (w, h) = (shot.image.width().max(1) as f32, shot.image.height().max(1) as f32);
        let k = (iw / w).min(ih / h);
        let (mut pw, mut ph) = ((w * k).round().max(1.0), (h * k).round().max(1.0));
        let top = dev(f32::from(area.top())) + edge;
        // Use the space above the caption first. Only shrink the picture
        // if the caption needs more room to line up with a form row.
        let caption = (top + ph + edge) / scale + m::TIGHT + m::LABEL_ROW / 2.0;
        if l.beside
            && let Some(r) = l.rows.iter().map(|(t, h)| t + h / 2.0).find(|r| (caption - m::LABEL_ROW / 2.0..caption - CAPTION_ROOM).contains(r))
        {
            ph = (ph - ((caption - r) * scale).ceil()).max(1.0);
            pw = (w * ph / h).round().max(1.0);
        }
        let left = dev(f32::from(area.left())) + edge + ((iw - pw) / 2.0).round();
        let outer = Bounds::from_corners(point(px((left - edge) / scale), px((top - edge) / scale)), point(px((left + pw + edge) / scale), px((top + ph + edge) / scale)));
        (outer, Some((pw as u32, ph as u32)))
    }

    /// Asks for a preview the size the frame wants now (once per picture
    /// and size: a new scale, a new picture).
    fn want_preview(&mut self, scale: f32, l: &Layout, cx: &mut Cx<Self>) {
        let (_, Some(want)) = self.frame(scale, l) else { return };
        let wanted = (self.taken, want);
        let Some(shot) = self.shot.clone() else { return };
        let have = self.preview.as_ref().map(|(of, s, _)| (*of, *s));
        if self.previews.want(wanted, have).is_none() {
            return;
        }
        let to = cx.messenger();
        std::thread::spawn(move || {
            to.send(Msg::Preview(wanted.0, wanted.1, preview_of(&shot.image, wanted.1.0, wanted.1.1)));
        });
    }

    /// The preview to draw: the one wanted now only (one of another size
    /// would be scaled, never drawn: Astra's review, 2026-11-28, an older
    /// size made late stayed for good).
    fn shown_preview(&self) -> Option<Arc<RenderImage>> {
        self.preview.as_ref().filter(|(of, s, _)| Some((*of, *s)) == self.previews.asked).map(|(_, _, image)| image.clone())
    }
}

impl View for Screenshot {
    type Message = Msg;

    fn message(&mut self, msg: Msg, cx: &mut Cx<Self>) {
        match msg {
            Msg::Taken(r) => {
                self.busy = None;
                self.propose_name();
                match r {
                    Ok(shot) => {
                        self.shot = Some(shot);
                        self.taken += 1;
                    }
                    Err(e) => self.show_error(format!("{}\n\n{e}", tr("Couldn’t take a screenshot.")), cx),
                }
            }
            Msg::Preview(taken, size, image) => {
                // Kept where it's the one wanted now; else the next is made
                // for what is (the body asks, drawn again below).
                let kept = self.previews.made((taken, size), image.is_some());
                if let Some(image) = image.filter(|_| kept) {
                    self.preview = Some((taken, size, image));
                }
            }
            Msg::FolderChanged => self.propose_name(),
            Msg::Named(choice, folder, name) => {
                if choice != self.settings.folder {
                    return;
                }
                self.folder = folder;
                let typed = self.name_text(cx);
                if typed.is_empty() || typed == self.proposed {
                    let shown = name.clone();
                    self.name.update(cx, |f, cx| f.set_text(shown, cx));
                    self.proposed = name;
                }
            }
            Msg::Saved(r) => {
                self.busy = None;
                match r {
                    // Done, as in Haiku: the window goes, and the picture
                    // is on the clipboard with the file and where it went
                    // (held, with no window, until something else is
                    // copied; then the app ends).
                    Ok((path, id)) => {
                        self.holding = true;
                        cx.close_window();
                        let _ = std::fs::remove_file(capture::scratch_path());
                        std::thread::spawn(move || {
                            // (Told of once the path is on the clipboard,
                            // or with no clipboard at all, as `saved`:
                            // what it says made first, here.)
                            let mut prepared = saved::prepare(&path, saved::Identity::Written(id), saved::Kind::Picture, None);
                            let mut notes = None;
                            let mut tell = || {
                                if let Some(p) = prepared.take() {
                                    notes = Some(p.send());
                                }
                            };
                            if let Err(e) = held_clipboard::hold_then(saved::just_saved(&path, id), &mut tell) {
                                tracing::warn!("couldn't put the screenshot on the clipboard: {e}");
                            }
                            tell();
                            saved::sent(notes.as_ref());
                            olo_kit::quit();
                        });
                    }
                    Err(e) => self.show_error(format!("{}\n\n{e}", tr("Couldn’t save the screenshot.")), cx),
                }
            }
            Msg::Copied(r) => {
                self.busy = None;
                match r {
                    Ok(png) => {
                        clipboard::write(ClipboardItem::from_entries(vec![ClipboardEntry::Image(Image::from_bytes(ImageFormat::Png, png))]));
                        self.note = "Copied to the clipboard".into();
                    }
                    Err(e) => self.show_error(format!("{}\n\n{e}", tr("Couldn’t copy the screenshot.")), cx),
                }
            }
            Msg::Recording(Ok(())) => {
                let _ = std::fs::remove_file(capture::scratch_path());
                olo_kit::quit();
            }
            Msg::Recording(Err(e)) => {
                cx.activate_window();
                self.show_error(e, cx);
            }
            Msg::Recordings(r, encoders) => {
                self.options.recordings = r;
                self.options.encoders = encoders;
            }
            Msg::Folder(dir) => {
                self.folder = dir.clone();
                self.settings.folder = Some(dir);
                self.settings_changed(cx);
                self.propose_name();
            }
            Msg::RecordMenu(at) => {
                let chosen = cx.msg_with(|command: &str| Msg::Record(command.to_owned()));
                menu::popup(cx, self.options.record_menu(olo_protocol::recording::going().as_ref()), at, Corner::BottomLeft, chosen);
            }
            Msg::Record(command) => self.record_command(&command, cx),
        }
        cx.invalidate();
    }

    /// The window closed by the person: the app ends (saved, it stays to
    /// hand out where the picture went).
    fn window_closing(&mut self, _: &mut Cx<Self>) {
        if !self.holding {
            olo_kit::quit();
        }
    }

    fn save_state(&mut self, cx: &mut Cx<Self>) -> Option<String> {
        let name = self.name_text(cx);
        serde_json::to_string(&Saved { png: self.shot.as_ref().map(|s| s.png.clone()), proposed: Some(name == self.proposed), name }).ok()
    }

    fn body(&mut self, cx: &mut Cx<Self>) -> Element {
        let scale = cx.scale_factor();
        // (Its own width, or what tiling holds it at.)
        // (Its own width, or what tiling holds it at: held shorter than
        // it, the Frame scrolls it, its bar taking `SCROLL_BAR` of the
        // width, laid out for what's left (its controls ran under the bar:
        // Neon's review, 2026-11-28); held taller, its buttons at the foot.)
        let vs = cx.viewport_size();
        let (vw, vh) = (f32::from(vs.width), f32::from(vs.height));
        let held = cx.held_state().held();
        let (aspect, widths) = (self.aspect(), button_widths());
        let l = if held { layout_held(vw, vh, aspect, widths, scale) } else { layout(unheld_width(vw), aspect, widths, scale) };
        let extra = vh - l.height;
        let l = if held { l.pinned(extra) } else { l };
        self.want_preview(scale, &l, cx);
        let rows = l.rows;
        let at = |x: f32, y: f32, w: f32| div().absolute().left(px(x)).top(px(y)).w(px(w));

        // The preview, framed at the picture's shape, its size under it.
        let (frame, _) = self.frame(scale, &l);
        let preview = self.shown_preview();
        let missing = self.settings.folder.as_ref().filter(|d| **d != self.folder && self.busy.is_none());
        let caption = match (self.busy, missing, &self.shot) {
            (Some(Busy::Taking), _, _) => tr("Taking a screenshot…").to_owned(),
            (Some(Busy::Saving), _, _) => tr("Saving…").to_owned(),
            (Some(Busy::Copying), _, _) => tr("Copying…").to_owned(),
            (None, Some(dir), _) => olo_kit::tr!("The folder “{}” can’t be found.", self.usual.name(dir)),
            (None, None, _) if !self.note.is_empty() => self.note.clone(),
            (None, None, Some(s)) => olo_kit::tr!("{} × {} pixels", s.image.width(), s.image.height()),
            (None, None, None) => String::new(),
        };
        // Line the caption up with a nearby row of the form.
        let caption_y = f32::from(frame.bottom()) + m::TIGHT + m::LABEL_ROW / 2.0;
        let caption_y = rows.iter().map(|(top, h)| top + h / 2.0).find(|r| l.beside && (-CAPTION_ROOM..=m::LABEL_ROW / 2.0).contains(&(r - caption_y))).unwrap_or(caption_y);
        let area = l.area;
        let look = style::key((
            self.taken,
            self.preview.as_ref().map(|(of, size, _)| (*of, *size)),
            f32::from(frame.origin.x).to_bits(),
            f32::from(frame.size.width).to_bits(),
            f32::from(frame.size.height).to_bits(),
        ));
        let picture = canvas(move |g, _| {
            let p = theme::palette();
            if let Some(image) = &preview {
                let inner = style::inset(g, frame, 2.0);
                let _ = g.paint_image(inner, Corners::default(), image.clone(), 0, false);
            }
            style::sunken(g, frame, &p, false);
        })
        .paint_key(look)
        .absolute()
        .left(px(0.0))
        .top(px(0.0))
        .size_full();
        let p = theme::palette();
        let ink = if missing.is_some() { style::warning_text(&p) } else { style::secondary_text(&p) };
        let caption =
            at(f32::from(area.left()), caption_y - m::LABEL_ROW / 2.0, f32::from(area.size.width)).child(StringView::new(caption).cut_words(true).centred(true).height(m::LABEL_ROW).color(ink));

        // The form.
        let check = |label: &'static str, on: bool, enabled: bool, set: fn(&mut Settings, bool)| {
            CheckBox::new(label, on).enabled(enabled).on_toggle(cx.listener(move |s: &mut Screenshot, v: &bool, cx| {
                set(&mut s.settings, *v);
                s.settings_changed(cx);
            }))
        };
        let labels: Vec<SharedString> = Format::ALL.iter().map(|f| SharedString::from(f.label())).collect();
        let fi = Format::ALL.iter().position(|f| *f == self.settings.format).unwrap_or(0);
        // The chosen folder first if it isn't a usual one, then Choose a
        // Folder….
        let folders = FolderMenu::new(Some(&self.folder), &self.folder, &self.usual, save_folder::PICTURE_FOLDERS);
        let (fx, fw) = (l.form_x, l.form_w);
        let divider = divider_for(&["Delay:", "Name:", "Format:", "Save in:"]);
        let form = div()
            .child(at(fx, rows[0].0, fw).child(check("Capture active window", self.settings.window, true, |s, v| s.window = v)))
            .child(at(fx, rows[1].0, fw).child(check("Include window border", self.settings.border, self.settings.window, |s, v| s.border = v)))
            .child(at(fx, rows[2].0, fw).child(check("Include mouse pointer", self.settings.pointer, true, |s, v| s.pointer = v)))
            .child(
                at(fx, rows[3].0, fw)
                    .flex()
                    .items_center()
                    .gap(px(m::LABEL_GAP))
                    .child(TextControl::new(cx, &self.delay).label("Delay:").divider(divider).width(divider + 44.0))
                    .child(StringView::new("seconds")),
            )
            .child(at(fx, rows[4].0, fw).child(separator()))
            .child(at(fx, rows[5].0, fw).child(TextControl::new(cx, &self.name).label("Name:").divider(divider).width(fw)))
            .child(at(fx, rows[6].0, fw).child(MenuField::new("format", labels, fi).label("Format:").divider(divider).width(fw).on_change(cx.listener(|s: &mut Screenshot, i: &usize, cx| {
                s.settings.format = Format::ALL[*i];
                s.settings_changed(cx);
            }))))
            .child(at(fx, rows[7].0, fw).child(folders.field("folder").label("Save in:").divider(divider).width(fw).on_change(cx.listener(move |s: &mut Screenshot, i: &usize, cx| {
                match folders.picked(*i) {
                    Picked::Folder(f) => cx.send(Msg::Folder(f)),
                    Picked::Choose => s.choose_folder(cx),
                }
            }))));

        // Buttons ([`Layout::buttons`]).
        let idle = self.busy.is_none() && self.shot.is_some();
        let can_save = self.can_save(cx);
        let [copy, record, new, save] = l.buttons();
        let buttons = div()
            .child(at(copy.0, copy.1, copy.2).child(Button::new("Copy to Clipboard").min_width(copy.2).enabled(idle).on_click(cx.listener(|s: &mut Screenshot, _: &ClickEvent, cx| s.copy(cx)))))
            .child(at(record.0, record.1, record.2).child(Button::new("Record…").id("record").min_width(record.2).enabled(self.busy.is_none()).on_click(cx.listener(
                |_: &mut Screenshot, _: &ClickEvent, cx| {
                    let at = cx.listener_bounds();
                    cx.send(Msg::RecordMenu(at));
                },
            ))))
            .child(
                at(new.0, new.1, new.2).child(Button::new("New Screenshot").min_width(new.2).enabled(self.busy.is_none()).on_click(cx.listener(|s: &mut Screenshot, _: &ClickEvent, cx| s.take(cx)))),
            )
            // (Return saves: Save is the default button.)
            .child(at(save.0, save.1, save.2).child(Button::new("Save").default(true).min_width(save.2).enabled(can_save).on_click(cx.listener(|s: &mut Screenshot, _: &ClickEvent, cx| s.save(cx)))));

        div().w_full().h(px(l.height)).relative().child(picture).child(caption).child(form).child(buttons)
    }
}

/// The capture worker reads the window's settings and folders too.
struct First {
    settings: Settings,
    folder: PathBuf,
    shot: Result<Shot, String>,
    name: Option<String>,
    usual: save_folder::Usual,
}

impl First {
    // The capture worker also reads the saved picture and the folders for Save In.
    fn start(settings: Settings, restored: Option<Saved>) -> Self {
        let (shot, name) = match restored {
            Some(Saved { png: Some(png), name, proposed }) if png.is_file() => {
                let shot = image::open(&png).map_err(|e| e.to_string()).map(|img| Shot { png, image: Arc::new(img.into_rgba8()) });
                // A suggestion needs a fresh lookup and a save that never replaces a file.
                // In older snapshots only an exact screenshotN could have been a suggestion.
                let proposed = proposed.unwrap_or_else(|| {
                    let Some(digits) = name.strip_prefix("screenshot") else { return false };
                    digits.parse::<u32>().is_ok_and(|n| n > 0 && n.to_string() == digits)
                });
                (shot, (!proposed).then_some(name))
            }
            _ => (capture::take(&settings, false), None),
        };
        Self::new(settings, shot, name)
    }

    fn new(settings: Settings, shot: Result<Shot, String>, name: Option<String>) -> Self {
        Self { folder: settings.folder(), settings, shot, name, usual: save_folder::Usual::read() }
    }
}

/// ⌘⇧3 and friends: one picture, saved, no window.
fn silent(window: bool, window_id: Option<olo_protocol::WindowId>, to: Option<(&Path, Format)>) -> std::process::ExitCode {
    let mut settings = Settings::load();
    settings.window = window;
    settings.window_id = window_id;
    settings.delay = 0;
    let result = capture::take(&settings, false).and_then(|shot| {
        let r = match to {
            Some((path, format)) => capture::save(&shot, path, format),
            // (Under the first free name, never over a file: two shortcuts
            // at once each keep their own picture.)
            None => capture::save_new(&shot, &settings.folder(), settings.format),
        };
        let _ = std::fs::remove_file(&shot.png);
        r
    });
    match result {
        Ok((path, _)) if to.is_some() => written(&path),
        Ok((path, id)) => saved(&path, id, None),
        Err(e) => {
            recording::warn(e);
            std::process::ExitCode::FAILURE
        }
    }
}

/// `--to PATH`, beside `--silent` or `--region`: the picture goes there,
/// over a file of that name, in the format its extension names, and
/// nowhere else: not in the screenshots folder, on the clipboard or in a
/// notification. It is for a program that takes a picture to hand on and
/// keeps nothing of it. (The Screenshot portal's `--for-app` still saves
/// into the folder, as ⌘⇧3 does.) None without it; an error, before any
/// picture is taken, for a name whose extension isn't one of the formats.
fn destination(args: &[String]) -> Result<Option<(PathBuf, Format)>, String> {
    let Some(path) = args::value(args, "--to").map(PathBuf::from) else { return Ok(None) };
    let format = Format::of_name(&path).ok_or_else(|| format!("{}: the name must end in .png, .jpg, .bmp, .tiff or .webp", path.display()))?;
    Ok(Some((path, format)))
}

/// Written where `--to` said: print the path, and do nothing more.
fn written(path: &Path) -> std::process::ExitCode {
    recording::tell_out(path.display());
    std::process::ExitCode::SUCCESS
}

/// Saved with no window: say where, and put the picture on the clipboard
/// with the file and that path (a chat or an editor pastes the picture, a
/// terminal the path), held until something else is copied (not with
/// `--for-app`: the Screenshot portal's, which hands the file to the app
/// that asked). It's told of
/// in a notification once the path is on the clipboard (before, a Copy
/// pressed at once was overwritten by the path), its actions coming
/// back here while this holds it (saved.rs), and sent before this ends.
/// What it says is made first (the file `id` kept as Screenshot's, read
/// for its size): the clipboard, ready, only sends it.
fn saved(path: &Path, id: olo_protocol::notifications::FileId, output: Option<String>) -> std::process::ExitCode {
    let said = path.display().to_string();
    recording::tell_out(said);
    if std::env::args_os().any(|a| a == "--for-app") {
        return std::process::ExitCode::SUCCESS;
    }
    let mut prepared = saved::prepare(path, saved::Identity::Written(id), saved::Kind::Picture, None).map(|p| p.on_output(output));
    let mut notes = None;
    let mut tell = || {
        if let Some(p) = prepared.take() {
            notes = Some(p.send());
        }
    };
    if let Err(e) = held_clipboard::hold_then(saved::just_saved(path, id), &mut tell) {
        recording::warn(format_args!("couldn't copy the screenshot: {e}"));
    }
    // (No clipboard to hold: told all the same.)
    tell();
    saved::sent(notes.as_ref());
    std::process::ExitCode::SUCCESS
}

/// `--after PATH [--picture]`: what Screenshot asked of itself before a
/// saved file was told of in a notification (a recorder started before
/// an upgrade may still ask it): its notification. Whoever asks names
/// the file, so nothing is kept as Screenshot's here: its actions are
/// offered only if Screenshot already kept that very file; otherwise
/// it's shown, with nothing to do to it.
fn after(args: &[String]) -> std::process::ExitCode {
    let path = PathBuf::from(args::value(args, "--after").unwrap_or_default());
    let kind = if args::has(args, "--picture") { saved::Kind::Picture } else { saved::Kind::Recording };
    let notes = saved::tell(&path, saved::Identity::Named, kind, None);
    saved::sent(notes.as_ref());
    std::process::ExitCode::SUCCESS
}

pub fn run() -> std::process::ExitCode {
    // A session or install from before the rename (Tabula) carries on.
    olo_xdg::legacy::adopt();
    // (A recording's status and its receipt are text: a file whose name
    // isn't has no place in them.)
    let args = match std::env::args_os().skip(1).map(std::ffi::OsString::into_string).collect::<Result<Vec<String>, _>>() {
        Ok(args) => args,
        Err(word) => {
            recording::warn(format_args!("{word:?} isn't UTF-8, and only UTF-8 can be read here: nothing was done"));
            return std::process::ExitCode::from(2);
        }
    };
    // What a saved file's notification does (saved.rs), here or once
    // the program that told of it has gone: `--saved ACTION PATH
    // RECEIPT`, first and alone (what it's given is a notification's,
    // which anyone may send: nothing in it is read as another option).
    if args.first().is_some_and(|a| a == "--saved") {
        std::process::exit(saved::act_on(&args));
    }
    if recording::from_menu(&args) {
        std::process::exit(recording::menu_start(&args));
    }
    let command = match args::command(&args) {
        Ok(command) => command,
        Err(e) => {
            recording::warn(e);
            return std::process::ExitCode::from(2);
        }
    };
    match command {
        // Recording the screen (recording.rs): no window, for people's
        // shortcuts and agents alike.
        Some("--record") => std::process::exit(recording::run(&args)),
        Some("--toggle-record" | "--start-record") => std::process::exit(recording::toggle(&args)),
        Some("--stop") => std::process::exit(recording::say(recording::stop(None))),
        Some("--discard") => std::process::exit(recording::say(recording::discard(None))),
        Some("--restart") => std::process::exit(recording::say(recording::restart(None))),
        Some("--pause") => std::process::exit(recording::say(recording::pause(true, None))),
        Some("--resume") => std::process::exit(recording::say(recording::pause(false, None))),
        Some("--mark") => std::process::exit(recording::say(recording::mark(args::value(&args, "--mark").unwrap_or_default(), None))),
        Some("--caption") => std::process::exit(recording::caption(&args)),
        Some("--zoom-to") => std::process::exit(recording::zoom_to(&args)),
        Some("--recording") => std::process::exit(recording::status()),
        Some("--gif") => std::process::exit(recording::gif(&args)),
        Some("--export") => std::process::exit(recording::export(&args)),
        Some("--trim") => std::process::exit(recording::trim(&args)),
        Some("--controls") => return controls::run(&args),
        Some("--saved") => {
            recording::warn("--saved comes first, with what to do, the file's path and its receipt");
            return std::process::ExitCode::from(2);
        }
        Some("--after") => return after(&args),
        Some("--library") => return library::run(&args),
        Some("--recordings") => std::process::exit(library::print()),
        Some("--camera-bubble") => std::process::exit(bubble::run(&args)),
        // The Screenshot portal's PickColor: "R G B" (0 to 255), nothing if
        // cancelled.
        Some("--pick-color") => {
            return match region::pick_color() {
                Ok(Some([r, g, b])) => {
                    recording::tell_out(format_args!("{r} {g} {b}"));
                    std::process::ExitCode::SUCCESS
                }
                Ok(None) => std::process::ExitCode::SUCCESS,
                Err(e) => {
                    recording::warn(e);
                    std::process::ExitCode::FAILURE
                }
            };
        }
        _ => {}
    }
    let to = match destination(&args) {
        Ok(to) => to,
        Err(e) => {
            recording::warn(e);
            return std::process::ExitCode::FAILURE;
        }
    };
    let to = to.as_ref().map(|(path, format)| (path.as_path(), *format));
    if command == Some("--region") {
        return match region::run(to) {
            Ok(Some((path, _, _))) if to.is_some() => written(&path),
            Ok(Some((path, id, output))) => saved(&path, id, output),
            Ok(None) => std::process::ExitCode::SUCCESS,
            Err(e) => {
                recording::warn(e);
                std::process::ExitCode::FAILURE
            }
        };
    }
    if command == Some("--silent") {
        // `--window` alone: the active window; `--window ID`: that one.
        // (Another word is refused: `args::command`.)
        let id = args::value(&args, "--window").and_then(|id| id.parse().ok());
        return silent(args::has(&args, "--window"), id, to);
    }
    if to.is_some() {
        recording::warn("--to goes with --silent or --region");
        return std::process::ExitCode::FAILURE;
    }
    if instance::forward(APP_ID, &args) {
        return std::process::ExitCode::SUCCESS;
    }
    olo_kit::before_connecting(|| {
        std::thread::spawn(capture::sweep);
    });
    olo_kit::run(APP_ID, |app| {
        let proxy = olo_kit::proxy();
        instance::listen(APP_ID, proxy.clone());
        // It stays with no window while the first picture is taken (the
        // window opens after, so it isn't in it) and after saving
        // (holding the clipboard); its window closed otherwise ends it.
        olo_kit::background_app();
        let restored = olo_kit::restored_state().and_then(|s| serde_json::from_str::<Saved>(&s).ok());
        std::thread::spawn(move || {
            proxy.send(First::start(Settings::load(), restored));
        });
        let mut window: Option<WindowHandle<Screenshot>> = None;
        olo_kit::message_handler(app, move |message, _| {
            // Launched again: the window comes forward.
            if message.is::<Launch>() {
                olo_kit::raise(window.as_ref());
            } else if let Ok(first) = message.downcast::<First>() {
                let mut options = WindowOptions::new("Screenshot", WIDTH, layout(WIDTH, DEFAULT_ASPECT, button_widths(), 1.0).height).fits_content();
                options.fixed = true;
                window = Some(olo_kit::open_window(options, move |cx| Screenshot::new(*first, Screenshot::recording_settings(cx), cx)));
            }
        });
    });
    // The picture app_server wrote for us goes with us.
    let _ = std::fs::remove_file(capture::scratch_path());
    std::process::ExitCode::SUCCESS
}

/// The computer's sound and the microphone, as a sound setting has them.
fn sound_parts(sound: &str) -> (bool, bool) {
    match sound {
        "both" => (true, true),
        "microphone" => (false, true),
        "none" => (false, false),
        _ => (true, false),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn private_window(language: &str) -> bool {
        let mut scratch = None;
        olo_kit::lint::own_program_with(std::thread::current().name().unwrap(), |child| {
            let home = scratch.insert(crate::test_dir::new("screenshot-folder.")).path();
            child.env_clear().env("HOME", home).env("TMPDIR", home).env("XDG_RUNTIME_DIR", home);
            child.env("OLO_SCREEN", "screenshot-test").env("OLO_LANGUAGE", language).env("OLO_DATA", concat!(env!("CARGO_MANIFEST_DIR"), "/../../data"));
        })
        .is_none()
    }

    #[test]
    fn the_preview_aligns_with_the_buttons_when_its_caption_meets_a_form_row() {
        use olo_kit::lint::{Lint, drawn, until_drawn};
        if !private_window("en") {
            return;
        }
        let _lint = Lint::new();
        let mut missed = Vec::new();
        let mut windows = Vec::new();
        for width in [WIDTH, 349.0] {
            // The 2208 × 1600 display's aspect puts the caption just
            // below Format. The picture itself can fill the column.
            let shot = Shot { png: capture::home().join("synthetic.png"), image: Arc::new(image::RgbaImage::new(690, 500)) };
            let first = First::new(Settings::default(), Ok(shot), None);
            let mut options = WindowOptions::new("Screenshot", width, 400.0);
            options.fixed = true;
            let window = olo_kit::open_window(options, move |cx| Screenshot::new(first, std::sync::mpsc::channel().0, cx));
            for scale in [2., 1.75, 1.5, 1.25, 1.] {
                drawn(&window, move |cx| cx.set_headless_scale(scale));
                until_drawn(&window, "the preview at the new scale", move |view, cx| cx.scale_factor() == scale && view.preview.is_some());
                let (actual, expected) = drawn(&window, move |cx| {
                    let pixel = |x: f32| (x * scale).round() as i32;
                    // Only the preview's bevel starts at the inset. A
                    // window scrollbar begins at the top of the frame.
                    let sides =
                        olo_kit::review::drawn_fills(cx).into_iter().map(|f| f.rect).filter(|r| (m::WINDOW_INSET..m::WINDOW_INSET + 4.).contains(&r.min.y) && r.height() > 100. && r.width() <= 1.1);
                    let edges = sides.fold((i32::MAX, 0), |(left, right), r| (left.min(pixel(r.min.x)), right.max(pixel(r.max.x))));
                    let right = if width == WIDTH { m::WINDOW_INSET + PREVIEW_W } else { f32::from(cx.viewport_size().width) - m::WINDOW_INSET };
                    (edges, (pixel(m::WINDOW_INSET), pixel(right)))
                });
                if actual != expected {
                    missed.push((width, scale, actual, expected));
                }
            }
            // Closing a Screenshot window quits its program.
            windows.push(window);
        }
        for window in windows {
            window.close();
        }
        assert!(missed.is_empty(), "(width, scale, painted edges, column edges) {missed:?}");
    }

    #[test]
    fn the_image_format_has_its_own_label_in_japanese() {
        if !private_window("ja") {
            return;
        }
        let _lint = olo_kit::lint::Lint::new();
        let settings = Settings { format: Format::Jpeg, ..Settings::default() };
        let shot = Shot { png: capture::home().join("synthetic.png"), image: Arc::new(image::RgbaImage::new(64, 48)) };
        let first = First::new(settings, Ok(shot), Some("Sunrise".into()));
        let window = olo_kit::open_window(WindowOptions::new("Screenshot", WIDTH, 400.0), move |cx| Screenshot::new(first, std::sync::mpsc::channel().0, cx));
        let fields = olo_kit::lint::drawn(&window, |cx| olo_kit::agent::tree(cx).nodes.into_iter().filter(|n| n.role == "ComboBox").map(|n| (n.name, n.value)).collect::<Vec<_>>());
        window.close();
        assert!(fields.iter().any(|(name, _)| name.as_deref() == Some("保存先")), "{fields:?}");
        assert!(fields.iter().any(|(name, value)| name.as_deref() == Some("形式") && value.as_deref() == Some("JPEG画像")), "{fields:?}");
    }

    #[test]
    fn rejected_screenshot_names_are_localized_only_in_the_window() {
        if !private_window("de") {
            return;
        }
        let _lint = olo_kit::lint::Lint::new();
        let home = capture::home();
        let folder = home.join("Crane.png");
        std::fs::create_dir(&folder).unwrap();
        std::fs::write(home.join("Album"), b"Notes").unwrap();
        let shot = Shot { png: home.join("preview.png"), image: Arc::new(image::RgbaImage::new(4, 3)) };
        let refusal = |name: &str| capture::save_from_window(&shot, &home, Some(name), Format::Png).unwrap_err();
        assert!(refusal("Crane").starts_with("„Crane.png“ ist ein Ordner."));
        assert_eq!(refusal("Album/Crane"), "„Album“ ist kein Ordner.");
        assert_eq!(refusal("Absent/Crane"), "Der Ordner „Absent“ wurde nicht gefunden.");
        assert_eq!(capture::save(&shot, &folder, Format::Png).unwrap_err(), format!("{} is a folder", folder.display()));
        // With an accessible destination, it is the missing preview that prevents the save.
        assert!(refusal("Heron").starts_with("Bildschirmfoto findet die Originaldatei nicht."));
        assert_eq!(std::fs::read(home.join("Album")).unwrap(), b"Notes");
        assert!(folder.is_dir() && !home.join("Heron.png").exists());
    }

    #[test]
    fn a_failed_save_names_the_unwritable_folder_in_the_windows_language() {
        use olo_kit::lint::{DRAWN_GUARD, Lint, until_drawn};
        use std::os::unix::fs::PermissionsExt as _;

        if !private_window("de") {
            return;
        }
        let _lint = Lint::new();
        let folder = capture::home().join("Shots");
        std::fs::create_dir(&folder).unwrap();
        std::fs::set_permissions(&folder, std::fs::Permissions::from_mode(0o500)).unwrap();
        let shot = Shot { png: capture::home().join("preview.png"), image: Arc::new(image::RgbaImage::new(4, 3)) };
        shot.image.save(&shot.png).unwrap();
        let settings = Settings { folder: Some(folder.clone()), ..Settings::default() };
        let first = First::new(settings, Ok(shot), None);
        let window = olo_kit::open_window(WindowOptions::new("Screenshot", WIDTH, 400.0), move |cx| Screenshot::new(first, std::sync::mpsc::channel().0, cx));
        until_drawn(&window, "the suggested name", |s, cx| s.can_save(cx));
        window.update(Screenshot::save);
        until_drawn(&window, "the rejected save", |s, cx| s.can_save(cx));
        let labels = olo_kit::ask_windows_with(DRAWN_GUARD, |cx, reply| {
            cx.flush_then(move |cx| {
                let _ = reply.send(olo_kit::agent::tree(cx));
            });
        });
        assert!(labels.iter().flat_map(|w| &w.nodes).any(|n| n.name.as_deref() == Some("Sie dürfen in „Shots“ nicht sichern.")));
        assert_eq!(std::fs::read_dir(folder).unwrap().count(), 0);
        window.close();
    }

    #[test]
    fn saving_after_reload_keeps_files_that_took_a_suggested_name() {
        use olo_kit::lint::{DRAWN_GUARD, Lint, drawn, until_drawn};
        if !private_window("en") {
            return;
        }
        let _lint = Lint::new();
        let home = capture::home();
        let png = home.join("preview.png");
        image::RgbaImage::new(4, 3).save(&png).unwrap();
        let reload = |state: &str| {
            let settings = Settings { folder: Some(home.clone()), ..Settings::default() };
            let first = First::start(settings, Some(serde_json::from_str(state).unwrap()));
            let window = olo_kit::open_window(WindowOptions::new("Screenshot", WIDTH, 400.0), move |cx| Screenshot::new(first, std::sync::mpsc::channel().0, cx));
            until_drawn(&window, "Save to become available", |s, cx| s.can_save(cx));
            window
        };
        let old = |name: &str| serde_json::json!({ "png": png, "name": name }).to_string();
        let shown = |window: &WindowHandle<Screenshot>| drawn(window, |cx| cx.update_main_view(|s: &mut Screenshot, cx| s.name_text(cx)).unwrap());

        // A typed name stays put, even one that looks like a suggestion.
        let named = reload(&old("Sunrise"));
        assert_eq!(shown(&named), "Sunrise");
        named.update(|s, cx| s.name.update(cx, |f, cx| f.set_text("screenshot7".to_owned(), cx)));
        let typed = drawn(&named, |cx| cx.save_state().unwrap());
        assert_eq!(shown(&reload(&typed)), "screenshot7");

        // The first name was taken while upgrading from a version that
        // saved only the text. Another file takes the next after reload.
        let first = home.join("screenshot1.png");
        let second = home.join("screenshot2.png");
        std::fs::write(&first, b"first").unwrap();
        let upgraded = reload(&old("screenshot1"));
        let state = drawn(&upgraded, |cx| cx.save_state().unwrap());
        let window = reload(&state);
        std::fs::write(&second, b"second").unwrap();
        let (done, closed) = std::sync::mpsc::channel();
        window.looper().on_end(move || {
            let _ = done.send(());
        });
        window.update(Screenshot::save);
        closed.recv_timeout(DRAWN_GUARD).expect("Save to finish and close the window");
        assert_eq!(std::fs::read(first).unwrap(), b"first");
        assert_eq!(std::fs::read(second).unwrap(), b"second");
        assert_eq!(std::fs::read(home.join("screenshot3.png")).unwrap(), std::fs::read(png).unwrap());
    }

    #[test]
    fn save_folder_follows_the_choice_when_it_disappears_and_returns() {
        use olo_kit::lint::{Lint, until_drawn};
        if !private_window("en") {
            return;
        }
        let _lint = Lint::new();
        let home = capture::home();
        let disk = home.join("disk");
        let folder = disk.join("Pictures/Shots");
        std::fs::create_dir_all(&folder).unwrap();
        std::fs::write(folder.join("screenshot1.png"), b"taken").unwrap();
        let settings = Settings { folder: Some(folder.clone()), ..Settings::default() };
        let shot = Shot { png: home.join("synthetic.png"), image: Arc::new(image::RgbaImage::new(64, 48)) };
        let first = First::new(settings, Ok(shot), None);
        let window = olo_kit::open_window(WindowOptions::new("Screenshot", WIDTH, 400.0), move |cx| Screenshot::new(first, std::sync::mpsc::channel().0, cx));
        let shown = |name: &'static str, folder: &'static str| {
            until_drawn(&window, folder, move |v, cx| {
                let tree = olo_kit::agent::tree(cx);
                let warning = tree.nodes.iter().any(|n| n.name.as_deref() == Some("The folder “Shots” can’t be found."));
                v.name_text(cx) == name && warning == (folder == "Home") && tree.nodes.iter().any(|n| n.role == "ComboBox" && n.value.as_deref() == Some(folder))
            });
        };
        shown("screenshot2", "Shots");
        let away = home.join("away");
        std::fs::rename(&disk, &away).unwrap();
        shown("screenshot1", "Home");
        std::fs::rename(away, &disk).unwrap();
        shown("screenshot2", "Shots");
        std::fs::remove_dir_all(&disk).unwrap();
        shown("screenshot1", "Home");
        window.update(|v, cx| v.name.update(cx, |f, cx| f.set_text("Sunrise".to_owned(), cx)));
        std::fs::create_dir_all(folder).unwrap();
        shown("Sunrise", "Shots");
        window.close();
    }

    /// Held by tiling: its whole width where its preview can give way
    /// (349 × 565, a 16:10 picture: no bar and no 14 points empty);
    /// beside the bar only where even its least preview is too tall.
    /// Let be, but scrolled by the Frame (widened by the bar): laid out
    /// without the bar's width.
    #[test]
    fn held_or_scrolled_its_width_is_what_shows() {
        let l = layout_held(349.0, 565.0, 1.6, ENGLISH, 1.0);
        assert_eq!(l.width, 349.0, "no phantom gutter");
        assert!(l.height <= 565.5, "it fits: no scroll bar");
        assert!(f32::from(l.area.size.height) >= PREVIEW_OVER_LEAST);
        let tall = layout_held(349.0, 760.0, 1.6, ENGLISH, 1.0);
        assert_eq!((tall.width, tall.height), (layout(349.0, 1.6, ENGLISH, 1.0).width, layout(349.0, 1.6, ENGLISH, 1.0).height), "room to spare: as it is");
        let short = layout_held(349.0, 300.0, 1.6, ENGLISH, 1.0);
        assert_eq!(short.width, 349.0 - olo_kit::widgets::SCROLL_BAR, "scrolled: beside the bar");
        assert!(short.height > 300.0);
        assert_eq!(unheld_width(WIDTH), WIDTH);
        assert_eq!(unheld_width(WIDTH + olo_kit::widgets::SCROLL_BAR), WIDTH);
    }

    /// The preview wanted, then another while the first is being made,
    /// then the first again: the first, made, is kept and drawn; nothing
    /// else is made meanwhile, and one made for a size not wanted any
    /// more is never kept.
    #[test]
    fn the_preview_wanted_is_the_one_kept() {
        let (a, b) = ((1, (400, 300)), (1, (300, 200)));
        let mut q = Previews::default();
        assert_eq!(q.want(a, None), Some(a), "A made");
        assert_eq!(q.want(b, None), None, "B waits: A is being made");
        assert_eq!(q.want(a, None), None, "back to A: still being made");
        assert!(q.made(a, true), "A in, A wanted: kept");
        assert_eq!(q.want(a, Some(a)), None, "made already");
        // A size wanted, then left: the one made late isn't kept, and the
        // one wanted then is made next.
        assert_eq!(q.want(b, Some(a)), Some(b));
        assert_eq!(q.want(a, Some(a)), None);
        assert!(!q.made(b, true), "B, made late, not kept");
        // One that couldn't be made isn't asked for again.
        assert_eq!(q.want(b, Some(a)), Some(b));
        assert!(!q.made(b, false));
        assert_eq!(q.want(b, Some(a)), None);
    }

    /// English's buttons ([`button_widths`] at their least), and words
    /// longer than English's (German's Copy to Clipboard is 210 points).
    const ENGLISH: [f32; 4] = [130.0, 80.0, 120.0, 80.0];
    const LONG: [f32; 4] = [210.0, 96.0, 150.0, 80.0];

    /// At its own width: the preview beside the form, the first check
    /// box's top level with the preview's, the buttons on one row.
    #[test]
    fn its_own_width_is_as_it_was() {
        let l = layout(WIDTH, DEFAULT_ASPECT, ENGLISH, 1.0);
        assert!(l.beside && l.button_rows == 1);
        assert_eq!((f32::from(l.area.origin.x), f32::from(l.area.origin.y), f32::from(l.area.size.width), f32::from(l.area.size.height)), (16.0, 16.0, 240.0, 204.0));
        assert_eq!(l.rows[0].0 + (m::MARK_ROW - m::MARK_SIZE) / 2.0, f32::from(l.area.origin.y), "the check box level with the preview");
        assert_eq!((l.form_x, l.form_w, l.buttons_y, l.last_row, l.height), (284.0, 280.0, 258.0, 258.0, 298.0));
    }

    /// Held narrower by tiling (a quarter, 530 points; a third, 349, the
    /// narrowest on the smallest screen; and narrower), everything is
    /// inside the window: the form's fields, the preview and the four
    /// buttons, each its words' width at least, Save at the bottom right,
    /// no two over each other, rows of them a spacing apart (room for
    /// Save's ring), in columns or one a row.
    /// On one row, the buttons a spacing apart face to face, Save's ring
    /// drawn into its gap as the kit's alerts and Doctor's footer have
    /// it. (Its ring added to the gap, the review saw them 12 and 15 pt
    /// apart in a quarter, an error: tilecheck, 2026-11-28.)
    #[test]
    fn one_rows_buttons_are_evenly_apart() {
        let mut one_row = 0;
        for widths in [ENGLISH, LONG] {
            for width in [WIDTH, 590.0, 530.0, 500.0, 478.0] {
                let l = layout(width, 1.38, widths, 1.0);
                if l.button_rows != 1 {
                    continue;
                }
                one_row += 1;
                let [copy, record, new, save] = l.buttons();
                assert_eq!(record.0 - (copy.0 + copy.2), m::SPACING, "{width} {widths:?}: Copy to Record…");
                assert_eq!(save.0 - (new.0 + new.2), m::SPACING, "{width} {widths:?}: New Screenshot to Save");
                assert!(new.0 - (record.0 + record.2) >= m::SPACING, "{width} {widths:?}: Record… to New Screenshot");
            }
        }
        assert!(one_row >= 3, "a quarter and wider on one row");
    }

    #[test]
    fn everything_fits_a_quarter_and_a_third() {
        let inset = m::WINDOW_INSET;
        for widths in [ENGLISH, LONG] {
            for width in [WIDTH, 530.0, 500.0, 478.0, 420.0, 349.0, 335.0, 317.0, 304.0] {
                let l = layout(width, 1.38, widths, 1.0);
                assert!(l.form_x >= inset && l.form_x + l.form_w <= width - inset + 0.01, "{width}: the form");
                assert!(l.form_w >= FORM_LEAST.min(width - 2.0 * inset), "{width}: the form's room");
                assert!(f32::from(l.area.right()) <= width - inset, "{width}: the preview");
                assert!(l.beside || f32::from(l.area.bottom()) + m::TIGHT + m::LABEL_ROW <= l.rows[0].0, "{width}: the caption over the form");
                let b = l.buttons();
                for (i, (x, y, w)) in b.iter().enumerate() {
                    assert!(*x >= inset && x + w <= width - inset + 0.01, "{width} {widths:?}: button {i} at {x}, {w} wide");
                    assert!(*w >= widths[i], "{width} {widths:?}: button {i} narrower than its words");
                    assert!(*y >= l.rows[7].0 + l.rows[7].1 + m::SPACING, "{width}: button {i} under the form");
                }
                assert_eq!(b[3].0 + b[3].2, width - inset - DEFAULT_RING, "{width}: Save's ring at the right");
                assert_eq!(b[3].1, l.last_row, "{width}: Save on the last row");
                for i in 0..4 {
                    for j in i + 1..4 {
                        let ((xi, yi, wi), (xj, yj, wj)) = (b[i], b[j]);
                        let apart = yi + m::CONTROL_HEIGHT + m::SPACING <= yj || yj + m::CONTROL_HEIGHT + m::SPACING <= yi || xi + wi + m::SPACING <= xj || xj + wj + m::SPACING <= xi;
                        assert!(apart, "{width} {widths:?}: buttons {i} and {j} too close");
                    }
                }
                assert_eq!(l.height, l.last_row + m::CONTROL_HEIGHT + inset);
            }
        }
        let third = layout(349.0, 1.38, ENGLISH, 1.0);
        assert!(!third.beside && third.button_rows == 2, "a third: the preview over the form, two rows of buttons");
        assert_eq!(f32::from(third.area.size.width), 317.0, "the preview as wide as the window");
        assert_eq!(layout(349.0, 1.38, LONG, 1.0).button_rows, 4, "longer words: one a row");
        assert!(layout(530.0, 1.38, ENGLISH, 1.0).beside && layout(530.0, 1.38, ENGLISH, 1.0).button_rows == 1, "a quarter: as wide");
        // Held taller (tiling): the buttons at the foot, a window's inset over it.
        let pinned = layout(349.0, 1.38, ENGLISH, 1.0).pinned(200.0);
        assert_eq!(pinned.last_row - third.last_row, 200.0);
        assert_eq!(pinned.height, third.height + 200.0);
    }
}
