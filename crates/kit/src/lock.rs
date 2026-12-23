//! Locking the session (the lock screen, apps/lock): a window the app
//! makes on every output, and on any output added while locked, until
//! [`unlock_session`]. Over app_server's ext-session-lock. The displays a
//! lock or login screen puts its password box on are followed by
//! [`watch_password_displays`]. Both screens draw the Remote Desktop
//! line under their panel with [`remote_line`].

use std::sync::Arc;

use olo_interface::{AppCx, Bounds, Cx, Element, FontWeight, IntoElement as _, Painter, SessionLockEvent, SharedString, Styled as _, View, WindowHandle, canvas, point, px};

use crate::{WindowOptions, style, theme};

/// The Remote Desktop line under a lock or login screen's panel: its top
/// below the panel's bottom edge, and its height (its mark's), in points.
pub const REMOTE_LINE_GAP: f32 = 16.0;
pub const REMOTE_LINE_HEIGHT: f32 = 16.0;
/// Between the line's mark and its words (points).
const REMOTE_MARK_GAP: f32 = 8.0;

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

/// Locks the session: `build` makes the view covering each output
/// (named), in a window on a looper of its own; `on_event` hears, on the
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
    // Each window with the display it covers and that display's arrival:
    // a display plugged back in under the same name is covered again at
    // once, though the window of the one that went may still be closing.
    let mut covered: Vec<(String, u64, WindowHandle<V>)> = Vec::new();
    let mut told = false;
    olo_interface::lock_session(app, move |event, app| {
        let list = |covered: &[(String, u64, WindowHandle<V>)]| covered.iter().map(|(name, _, window)| (name.clone(), window.clone())).collect::<Vec<_>>();
        if event == SessionLockEvent::Finished {
            return on_event(event, &list(&covered), app);
        }
        let now: Vec<(String, u64)> = olo_interface::display_arrivals().into_iter().filter_map(|(name, arrival)| Some((name?, arrival))).collect();
        let before = covered.len();
        // A window whose display went (or came back as another) is closed
        // and forgotten.
        covered.retain(|(name, arrival, window)| {
            let here = now.iter().any(|(n, a)| n == name && a == arrival);
            if !here {
                window.close();
            }
            here && window.is_open()
        });
        let mut changed = covered.len() != before;
        for (name, arrival) in now {
            if covered.iter().any(|(n, a, _)| *n == name && *a == arrival) {
                continue;
            }
            let options = WindowOptions { lock_output: Some(name.clone()), panel: false, ..WindowOptions::new("Locked", 1.0, 1.0) };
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
