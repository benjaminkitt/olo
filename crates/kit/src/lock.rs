//! Locking the session (the lock screen, apps/lock): a window the app
//! makes on every output, and on any output added while locked, until
//! [`unlock_session`]. Over app_server's ext-session-lock. The displays a
//! lock or login screen puts its password box on are followed by
//! [`watch_password_displays`]. Both screens draw the note under their
//! panel's password field with [`PanelNote`], and the Remote Desktop line
//! under the panel with [`remote_line`].

use std::{ops::Range, sync::Arc};

use olo_interface::{
    AppCx, Bounds, Cx, Element, FontWeight, Hsla, IntoElement as _, Painter, ParentElement as _, SessionLockEvent, SharedString, Styled as _, View, WindowHandle, canvas, div, point, px,
};

use unicode_segmentation::UnicodeSegmentation as _;

use crate::{WindowOptions, para::Para, style, theme, widgets::StringView};

/// The Remote Desktop line under a lock or login screen's panel: its top
/// below the panel's bottom edge, and its height (its mark's), in points.
pub const REMOTE_LINE_GAP: f32 = 16.0;
pub const REMOTE_LINE_HEIGHT: f32 = 16.0;
/// Between the line's mark and its words (points).
const REMOTE_MARK_GAP: f32 = 8.0;

/// A row of a [`PanelNote`], in points.
pub const NOTE_ROW: f32 = style::PLAIN_SIZE * style::LINE_HEIGHT;

/// What a lock or login screen says under its panel's password field (why
/// PAM refused, mostly, in words of any length): in as many rows as it
/// takes, each centred, and the panel as much taller ([`Self::growth`]).
/// Where there is no room for them all it keeps its start and its last two
/// rows, with "…" between: a refusal says first what it is, and often last
/// when to try again. An agent reads the whole of it, as one label.
pub struct PanelNote {
    text: SharedString,
    rows: Vec<SharedString>,
}

impl PanelNote {
    /// `text` in rows of `width` points, in a panel that has room to be
    /// `room` points taller than with one row.
    pub fn new(text: impl Into<SharedString>, width: f32, room: f32) -> PanelNote {
        let text: SharedString = text.into();
        let para = Para::plain(&text, style::PLAIN_SIZE, style::ui_font(FontWeight::NORMAL), Hsla::default(), width, None);
        let rows = para.rows().unwrap_or_else(|| rows_in_order(&text, width));
        let mut rows: Vec<SharedString> = rows.into_iter().map(|row| text[row].trim().to_owned().into()).collect();
        let most = 1 + (room.max(0.0) / NOTE_ROW).floor() as usize;
        if rows.len() > most {
            if most >= 3 {
                let tail = 2.min(most - 2);
                rows.splice(most - tail - 1..rows.len() - tail, ["…".into()]);
            } else {
                rows.truncate(most);
            }
        }
        PanelNote { text, rows }
    }

    /// How much taller than with one row the panel is.
    pub fn growth(&self) -> f32 {
        self.rows.len().saturating_sub(1) as f32 * NOTE_ROW
    }

    /// The note, drawn in `ink` and centred across the panel (its parent),
    /// with the middle of its first row `middle` points from the panel's
    /// top. (It measures from the panel's top as it draws. In a box of its
    /// own, whose top layout puts on a whole pixel, the text was a pixel
    /// lower at 1.5×.)
    pub fn draw(self, middle: f32, ink: Hsla) -> Element {
        let key = style::key((&self.text, &self.rows, middle.to_bits(), style::ink_key(Some(ink))));
        canvas(move |g, b| {
            let mut at: Option<Bounds<olo_interface::Pixels>> = None;
            for (i, row) in self.rows.iter().enumerate() {
                let y = b.top() + px(middle + i as f32 * NOTE_ROW);
                let drawn = style::label(g, b.center().x, y, style::Align::Center, row.clone(), style::PLAIN_SIZE, style::ui_font(FontWeight::NORMAL), ink);
                at = Some(at.map_or(drawn, |at| at.union(&drawn)));
            }
            if let Some(at) = at {
                g.agent(crate::agent::Node::label(self.text.clone(), at));
            }
        })
        .paint_key(key)
        .absolute()
        .inset_0()
        .into_element()
    }

    /// The same for the lock screen, whose note is a paragraph `inset`
    /// points from either side of the panel. A paragraph is centred to a
    /// part of a pixel and a label ([`Self::draw`]) to a whole one, so the
    /// lock screen's text would move sideways by that if it used `draw`.
    pub fn paragraph(self, inset: f32, middle: f32, ink: Hsla) -> Element {
        let rows = self.rows.join("\n");
        let key = style::key(&self.text);
        let label = canvas(move |g, b| g.agent(crate::agent::Node::label(self.text.clone(), b))).paint_key(key).absolute().inset_0();
        div().absolute().left(px(inset)).right(px(inset)).top(px(middle - NOTE_ROW / 2.0)).text_center().child(StringView::new(rows).unlabelled().wrap(true).centred(true).color(ink)).child(label)
    }
}

/// The bytes of a note's `text` in each row of `width` points, for a text
/// with right-to-left words: as many whole words as fit, in the order they
/// are read. A word longer than a row is broken where the row is full.
/// (A [`Para`] fills its rows in the order glyphs are drawn, so its first
/// row has a right-to-left text's last words.)
fn rows_in_order(text: &str, width: f32) -> Vec<Range<usize>> {
    let fits = |row: &str| style::text_width(row.trim().to_owned(), style::PLAIN_SIZE, style::ui_font(FontWeight::NORMAL)) <= px(width);
    let mut rows = Vec::new();
    let mut start = 0;
    for paragraph in text.split('\n') {
        let end = start + paragraph.len();
        while !fits(&text[start..end]) {
            let rest = &text[start..end];
            let ends: Vec<usize> = rest.grapheme_indices(true).map(|(at, letter)| at + letter.len()).collect();
            let full = ends[ends.partition_point(|&end| fits(&rest[..end])).max(1) - 1];
            // (After the last space there, or the one the row ends at.)
            let word = rest[..full].trim_start().len();
            let space = |c: char| c.is_ascii_whitespace();
            let cut = if rest[full..].starts_with(space) { full } else { rest[..full].rfind(space).filter(|at| full - at < word).map_or(full, |at| at + 1) };
            rows.push(start..start + cut);
            start += cut;
        }
        rows.push(start..end);
        start = end + 1;
    }
    rows
}

/// The Remote Desktop line: a monitor mark, then `text` (where a device
/// is connected from, or when one was), centred together in the
/// desktop's text colour. It fills its parent, [`REMOTE_LINE_HEIGHT`]
/// tall, and `text` loses its middle when it is wider.
pub fn remote_line(text: SharedString) -> Element {
    canvas({
        let text = text.clone();
        move |g, b| {
            let p = theme::palette();
            let ink = style::c(p.desktop_text);
            let font = style::ui_font(FontWeight::NORMAL);
            let size = style::PLAIN_SIZE;
            let room = b.size.width - px(REMOTE_LINE_HEIGHT + REMOTE_MARK_GAP);
            let text = style::fit_middle(g, text.clone(), size, &font, room);
            let width = px(REMOTE_LINE_HEIGHT + REMOTE_MARK_GAP) + style::text_width(text.clone(), size, font.clone());
            let left = style::snap_coord(g, b.center().x - width / 2.0);
            monitor_mark(g, point(left, b.top()), REMOTE_LINE_HEIGHT, ink);
            let at = style::label(g, left + px(REMOTE_LINE_HEIGHT + REMOTE_MARK_GAP), b.center().y, style::Align::Left, text.clone(), size, font, ink);
            g.agent(crate::agent::Node::label(text, at));
        }
    })
    .paint_key(style::key(&text))
    .size_full()
    .into_element()
}

/// Remote Desktop's monitor in a `side`-point square at `at` (on whole
/// device pixels: `style::snap_centred`), as app_server's curtain draws
/// its own at 48: a frame round its glass, its neck and its foot. It is
/// laid out in device pixels, so its frame is as thick on every side and
/// its neck and foot are centred under it at every scale. The line under
/// a lock or login screen's panel has it at 16, Preferences' panel of a
/// device connected at 32.
pub fn monitor_mark(g: &mut Painter, at: olo_interface::Point<olo_interface::Pixels>, side: f32, ink: olo_interface::Hsla) {
    let s = g.scale_factor();
    let k = side / 16.0 * s;
    let d = |v: f32| (v * k).round();
    let (ox, oy) = ((f32::from(at.x) * s).round(), (f32::from(at.y) * s).round());
    let rect = |g: &mut Painter, l: f32, t: f32, w: f32, h: f32| {
        let bounds = Bounds::new(point(px((ox + l) / s), px((oy + t) / s)), olo_interface::size(px(w / s), px(h / s)));
        style::fill_rect(g, bounds, ink);
    };
    // The glass's frame, then the neck and the foot under its middle (a
    // width with the same parity as the frame's, so the middle is a
    // pixel's edge for both).
    let (l, t, r, b) = (d(1.5), d(7.0 / 3.0), d(14.5), d(33.5 / 3.0));
    let frame = d(1.25).max(1.0);
    rect(g, l, t, r - l, frame);
    rect(g, l, b - frame, r - l, frame);
    rect(g, l, t, frame, b - t);
    rect(g, r - frame, t, frame, b - t);
    let centred = |w: f32| {
        let w = w.max(1.0);
        let w = if (r - l - w) % 2.0 == 0.0 { w } else { w + 1.0 };
        (l + (r - l - w) / 2.0, w)
    };
    let (neck_x, neck_w) = centred(d(3.0));
    let foot_top = d(12.5).max(b + 1.0);
    rect(g, neck_x, b, neck_w, foot_top - b);
    let (foot_x, foot_w) = centred(d(7.0));
    rect(g, foot_x, foot_top, foot_w, d(1.0).max(1.0));
}

/// Locks the session. `build` makes the view covering each output in a
/// window on a looper of its own. It gets the output name, which can
/// repeat or be empty. `on_event` hears, on the
/// app's looper, `Locked` (once), `Outputs` (each time the outputs
/// covered changed) and `Finished` (the lock was refused or ended:
/// quit), with the windows covering outputs now. A window whose output
/// went is closed and forgotten, and the output covered again if it
/// comes back, under the same name or another.
pub fn lock_session<V: View>(
    app: &mut AppCx,
    build: impl Fn(&str, &mut Cx<V>) -> V + Send + Sync + 'static,
    mut on_event: impl FnMut(SessionLockEvent, &[(String, WindowHandle<V>)], &mut AppCx) + 'static,
) -> olo_interface::Result<()> {
    let build = Arc::new(build);
    // A connector name can belong to two cards. Each Wayland output
    // gets its own arrival number, including one plugged back in while
    // its previous window is still closing.
    let mut covered: Vec<(String, u64, WindowHandle<V>)> = Vec::new();
    let mut told = false;
    olo_interface::lock_session(app, move |event, app| {
        let list = |covered: &[(String, u64, WindowHandle<V>)]| covered.iter().map(|(name, _, window)| (name.clone(), window.clone())).collect::<Vec<_>>();
        if event == SessionLockEvent::Finished {
            return on_event(event, &list(&covered), app);
        }
        let now = olo_interface::display_arrivals();
        let before = covered.len();
        // A window whose display went (or came back as another) is closed
        // and forgotten.
        covered.retain(|(_, arrival, window)| {
            let here = now.iter().any(|(_, a)| a == arrival);
            if !here {
                window.close();
            }
            here && window.is_open()
        });
        let mut changed = covered.len() != before;
        for (name, arrival) in now {
            if covered.iter().any(|(_, a, _)| *a == arrival) {
                continue;
            }
            let options = WindowOptions { lock_output: Some(arrival), panel: false, ..WindowOptions::new("Locked", 1.0, 1.0) };
            let name = name.unwrap_or_default();
            let (build, output) = (build.clone(), name.clone());
            covered.push((name, arrival, crate::open_window(options, move |cx| build(&output, cx))));
            changed = true;
        }
        if event == SessionLockEvent::Locked && !told {
            told = true;
            on_event(event, &list(&covered), app);
        } else if changed {
            on_event(SessionLockEvent::Outputs, &list(&covered), app);
        }
    })
}

/// Ends the lock (the person was let in): app_server has been told by
/// the time this returns.
pub fn unlock_session() {
    olo_interface::unlock_session();
}

/// Follows the displays a lock or login screen may put its password box
/// on: `told` hears them in `olo_protocol::password_displays`' order (the
/// main display first, dark ones last) now, and again each time app_server
/// says the displays changed (one plugged in, switched off, made the main
/// one). It runs on a thread of its own so typing never waits for it. It
/// subscribes before it reads the list, so no change comes between the
/// two unheard, and does both again each time it connects (after
/// app_server's reload), for as long as the program runs.
pub fn watch_password_displays(told: impl Fn(Vec<String>) + Send + 'static) {
    use olo_protocol::{Client, Event, EventKind, Reply, Request};
    use std::time::Duration;
    let spawned = std::thread::Builder::new().name("displays".into()).spawn(move || {
        let mut wait = Duration::from_millis(250);
        loop {
            if let Ok(events) = Client::connect().and_then(|c| c.into_events_of(&[EventKind::Outputs])) {
                // Subscribed, then the list as it is now. Without the list
                // the screens don't know which of them is lit, and only a
                // change would tell them: so it's tried again, subscribing
                // afresh, as if app_server were away (a review of #69).
                let Ok(Reply::Outputs { outputs }) = Client::connect().and_then(|mut c| c.request(&Request::Outputs)) else {
                    drop(events);
                    std::thread::sleep(wait);
                    wait = (wait * 2).min(Duration::from_secs(2));
                    continue;
                };
                wait = Duration::from_millis(250);
                told(olo_protocol::password_displays(&outputs));
                for event in events {
                    match event {
                        Ok(Event::OutputsChanged { outputs }) => told(olo_protocol::password_displays(&outputs)),
                        Ok(_) => {}
                        Err(_) => break,
                    }
                }
            }
            // app_server is away (reloading): it comes back within
            // seconds, so the wait grows to two at most.
            std::thread::sleep(wait);
            wait = (wait * 2).min(Duration::from_secs(2));
        }
    });
    if let Err(e) = spawned {
        tracing::warn!("no watch of the displays for the password box: {e}");
    }
}

/// A refusal longer than its panel has room for keeps what it is and when to
/// try again (a lockout's last words), and every row is inside the panel, a
/// path's with nowhere to break too.
#[cfg(test)]
#[test]
fn a_note_too_long_for_its_panel_keeps_its_start_and_its_end() {
    let _lint = crate::lint::Lint::new();
    let width = 328.0;
    for long in ["PAM said a great deal. ".repeat(60), "界".repeat(600), format!("/nonexistent/{}", "olo-session".repeat(90))] {
        let note = PanelNote::new(format!("Incorrect password\n{long} Retry in 8 minutes."), width, 6.5 * NOTE_ROW);
        assert_eq!(note.growth(), 6.0 * NOTE_ROW);
        assert_eq!((note.rows[0].as_ref(), note.rows[4].as_ref()), ("Incorrect password", "…"));
        assert!(note.rows[5..].join(" ").ends_with("Retry in 8 minutes."), "{:?}", note.rows);
        for row in &note.rows {
            assert!(style::text_width(row.clone(), style::PLAIN_SIZE, style::ui_font(FontWeight::NORMAL)) <= px(width), "{row}");
        }
    }
}

/// A right-to-left text of three rows or more ended the lock screen and the
/// login screen: its glyphs come in the order they are drawn, which was read
/// as the order of its letters. The rows have all its words in the order
/// they are read, also where the text mixes both directions.
#[cfg(test)]
#[test]
fn a_right_to_left_note_has_its_words_in_order() {
    let _lint = crate::lint::Lint::new();
    let width = 328.0;
    let hebrew = "החשבון נעול לאחר שלושה ניסיונות כניסה שגויים.";
    let texts = [
        "א".repeat(160),
        [hebrew; 5].join(" "),
        format!("Incorrect password\n{} sam@example.com {} 14:30 {hebrew}", [hebrew; 2].join(" "), [hebrew; 2].join(" ")),
        format!("The account of {} was locked by its administrator until Monday morning, and nobody else can unlock it before then.", ["ליאור כהן"; 9].join(" ")),
    ];
    for text in texts {
        let note = PanelNote::new(text.clone(), width, 40.0 * NOTE_ROW);
        assert!(note.rows.len() > 3, "{:?}", note.rows);
        for row in &note.rows {
            assert!(style::text_width(row.clone(), style::PLAIN_SIZE, style::ui_font(FontWeight::NORMAL)) <= px(width), "{row}");
        }
        // (Only a word longer than a row is broken.)
        let words = |text: &str| text.split_whitespace().map(str::to_owned).collect::<Vec<_>>();
        assert_eq!(words(&note.rows.join(" ").replace("א א", "אא")), words(&text));
    }
}
