//! A screen's picture in a sunken well (the Live tab's, the History
//! tab's): fitted whole, centred, a line round it, or a word in its place
//! ("Connecting…"). A picture is drawn exactly: each frame is resampled
//! on a worker to the very device size it's shown at (Lanczos) and drawn
//! a texture pixel to a device pixel; while one is made (a new frame, a
//! resize) the last stands in, and what it replaced goes from the
//! window's atlas. Frames shown live (`set_live`) are another program's
//! dmabufs the compositor shows in the well's place
//! (`Window::place_external`, at whole points), each as it comes, the
//! window drawing nothing for them. Where the picture went is kept for
//! what goes over it (clicks forwarded to the screen, a replay's rings).

use std::sync::{
    Arc,
    atomic::{AtomicU64, Ordering},
};

use olo_kit::{
    Bounds, Cx, Element, FontWeight, Painter, ParentElement as _, Pixels, RenderImage, SharedString, Styled as _, View, agent, div, metrics as m, point, px, style, theme, widgets::image_view::Rgba,
};

/// A screen's pixels: RGBA, opaque (so as good as premultiplied).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Shot {
    pub size: [usize; 2],
    pub rgba: Vec<u8>,
}

impl Rgba for Shot {
    fn size(&self) -> [usize; 2] {
        self.size
    }
    fn rgba(&self) -> &[u8] {
        &self.rgba
    }
}

/// A resampling: of which binding generation, which frame, at what device size.
/// Including `binding_gen` (advanced on every `clear` / `set_live`) ensures a
/// late resize from a previous screen or retired connection never lands under
/// another screen's controls (Astra #5).
type Made = (u64, u64, (u32, u32));

/// What the well is told: its drawing wants a frame resampled, or a
/// worker made one.
pub(crate) enum Msg {
    Asked,
    Made(Made, Option<Arc<RenderImage>>),
}

type LastDevice = ([usize; 2], (u32, u32));

pub(crate) struct PictureWell {
    shot: Option<Arc<Shot>>,
    /// Counts screen/connection bindings; advances on every `clear` and
    /// `set_live` so stale async resizes and fallback images from a retired
    /// binding are always discarded.
    binding_gen: u64,
    /// Counts frames shown, so what was made for one isn't kept for the
    /// next.
    generation: u64,
    /// The screen's shape while there's no frame (its logical size).
    shape: Option<(f32, f32)>,
    /// Said in the picture's place.
    text: Option<SharedString>,
    exact: Option<(Made, Arc<RenderImage>)>,
    making: Option<Made>,
    /// Latest resample request coalesced while one worker job is already in flight.
    pending_want: Option<Made>,
    /// Last painted `(shot_size, device_size)` so steady-state `set_shot` frames
    /// start resampling immediately without waiting for an extra paint round-trip.
    last_device: std::cell::Cell<Option<LastDevice>>,
    /// What the last drawing lacked (a drawing can only look): made by
    /// the view, off its looper.
    asked: std::cell::Cell<Option<Made>>,
    me: olo_kit::Messenger<Msg>,
    /// Where the picture went when last painted.
    shown: std::rc::Rc<std::cell::Cell<Option<Bounds<Pixels>>>>,
    /// Last painted picture width reported to `on_sized` (to refresh host zoom %
    /// once whenever the drawn image rectangle changes, with zero render loop).
    reported_w: std::cell::Cell<Option<f32>>,
    on_sized: Option<std::rc::Rc<dyn Fn()>>,
    name: SharedString,
    /// Frames shown live, of this size (pixels), under `key`.
    live: Option<(u32, u32)>,
    key: u64,
}

impl PictureWell {
    pub(crate) fn new(name: impl Into<SharedString>, cx: &mut Cx<Self>) -> PictureWell {
        static KEYS: AtomicU64 = AtomicU64::new(1);
        PictureWell {
            shot: None,
            binding_gen: 0,
            generation: 0,
            shape: None,
            text: None,
            exact: None,
            making: None,
            pending_want: None,
            last_device: Default::default(),
            asked: Default::default(),
            me: cx.messenger(),
            shown: Default::default(),
            reported_w: Default::default(),
            on_sized: None,
            name: name.into(),
            live: None,
            key: KEYS.fetch_add(1, Ordering::Relaxed),
        }
    }

    pub(crate) fn set_on_sized(&mut self, cb: impl Fn() + 'static) {
        self.on_sized = Some(std::rc::Rc::new(cb));
    }

    /// Show frames live, of `size` (`Window::set_external_buffer` under
    /// [`PictureWell::external_key`] gives them): drawn again only when
    /// that changes.
    pub(crate) fn set_live(&mut self, size: (u32, u32), cx: &mut Cx<Self>) {
        if self.live != Some(size) || self.text.is_some() || self.shot.is_some() {
            self.live = Some(size);
            self.text = None;
            self.shot = None;
            self.binding_gen = self.binding_gen.wrapping_add(1);
            self.generation += 1;
            self.making = None;
            self.pending_want = None;
            self.last_device.set(None);
            self.exact = None;
            self.asked.set(None);
            cx.invalidate();
        }
    }

    /// What the frames shown live are given to the window under.
    pub(crate) fn external_key(&self) -> u64 {
        self.key
    }

    /// Show `shot` (a new frame).
    pub(crate) fn set_shot(&mut self, shot: Arc<Shot>, cx: &mut Cx<Self>) {
        let had_text = self.text.is_some();
        let shot_size = shot.size;
        self.shot = Some(shot);
        self.live = None;
        self.generation += 1;
        self.text = None;
        // Steady-state fast path: when we already painted a frame of the same
        // resolution at a known device size and are showing an image from the
        // current binding, kick off resampling immediately so each incoming
        // frame paints once (when `Msg::Made` arrives) instead of twice.
        if !had_text
            && self.exact.as_ref().is_some_and(|(m, _)| m.0 == self.binding_gen)
            && let Some((prev_size, dev)) = self.last_device.get()
            && prev_size == shot_size
        {
            let want = (self.binding_gen, self.generation, dev);
            self.asked.set(None);
            self.request_resample(want, cx);
            return;
        }
        cx.invalidate();
    }

    fn request_resample(&mut self, want: Made, cx: &mut Cx<Self>) {
        if want.0 != self.binding_gen || want.1 != self.generation || self.making == Some(want) {
            return;
        }
        if self.exact.as_ref().is_some_and(|(made, _)| *made == want) {
            self.pending_want = None;
            return;
        }
        if self.making.is_some() {
            self.pending_want = Some(want);
            return;
        }
        let Some(src) = self.shot.clone() else { return };
        self.making = Some(want);
        self.pending_want = None;
        let from = (src.size[0] as u32, src.size[1] as u32);
        cx.work(move || olo_kit::pictures::resampled_opaque(&src.rgba, from, want.2), move |img| Msg::Made(want, img));
    }

    /// Show nothing: `text` in its place (None: just the well).
    pub(crate) fn clear(&mut self, text: Option<SharedString>, cx: &mut Cx<Self>) {
        if self.shot.is_some() || self.live.is_some() || self.text != text || self.exact.is_some() || self.making.is_some() {
            self.shot = None;
            self.live = None;
            self.binding_gen = self.binding_gen.wrapping_add(1);
            self.generation += 1;
            self.making = None;
            self.pending_want = None;
            self.last_device.set(None);
            self.exact = None;
            self.asked.set(None);
            self.text = text;
            cx.invalidate();
        }
    }

    /// Say `text` in the picture's place, keeping the frame for when it's
    /// wanted again (None: show the frame).
    pub(crate) fn set_text(&mut self, text: Option<SharedString>, cx: &mut Cx<Self>) {
        if self.text != text {
            self.text = text;
            cx.invalidate();
        }
    }

    /// The screen's logical size, for its shape before a frame comes.
    pub(crate) fn set_shape(&mut self, shape: Option<(f32, f32)>) {
        self.shape = shape;
    }

    pub(crate) fn has_shot(&self) -> bool {
        self.shot.is_some() || self.live.is_some()
    }

    /// Current RGBA picture shown in the well (if any).
    pub(crate) fn current_shot(&self) -> Option<Arc<Shot>> {
        self.shot.clone()
    }

    /// Where the picture was last drawn (None: no picture showed), for
    /// what's drawn over it to read as it draws (after the well has, in
    /// the same frame) and for what's pressed on it.
    pub(crate) fn shown_at(&self) -> std::rc::Rc<std::cell::Cell<Option<Bounds<Pixels>>>> {
        self.shown.clone()
    }

    fn paint(&self, well: Bounds<Pixels>, g: &mut Painter) {
        let p = theme::palette();
        style::sunken(g, well, &p, false);
        let inner = style::inset(g, well, 2.0);
        style::fill_rect(g, inner, style::shade(&p, p.panel_background, 1.18));
        let picture = self.shot.as_ref().filter(|_| self.text.is_none()).cloned();
        let live = self.live.filter(|_| self.text.is_none());
        let (w, h) = match (&picture, live) {
            (Some(s), _) => (s.size[0] as f32, s.size[1] as f32),
            (None, Some((w, h))) => (w as f32, h as f32),
            (None, None) => self.shape.unwrap_or((16.0, 10.0)),
        };
        let pad = if f32::from(inner.size.height) < 130.0 { m::TIGHT } else { m::SPACING };
        let room = style::inset(g, inner, pad).intersect(&g.clip());
        let Some(place) = fit_picture(room, w / h.max(1.0)) else {
            self.shown.set(None);
            return;
        };
        // Round to the compositor's device pixels for drawing and hit testing.
        // The subsurface itself takes the original, whole logical coordinates.
        let pic = g.external_bounds(place);
        if let Some((lw, lh)) = live {
            self.shown.set(Some(pic));
            let pw_f = f32::from(pic.size.width);
            if self.reported_w.get().is_none_or(|prev| (prev - pw_f).abs() > 0.25) {
                self.reported_w.set(Some(pw_f));
                if let Some(cb) = &self.on_sized {
                    cb();
                }
            }
            let hair = style::hairline(g);
            style::fill_rect(g, Bounds::from_corners(pic.origin - point(hair, hair), pic.bottom_right() + point(hair, hair)), style::c(p.control_border));
            g.place_external(self.key, place);
            agent::record(g, agent::Node { role: "Image", name: Some(self.name.clone()), value: Some(format!("{lw} × {lh}").into()), bounds: pic, enabled: true, ..Default::default() });
            return;
        }
        let Some(shot) = picture else {
            self.shown.set(None);
            let text = self.text.clone().unwrap_or_default();
            if !text.is_empty() {
                let well_bg = p.shade(p.panel_background, 1.18);
                let ink = style::c(olo_theme::readable(p.panel_text, well_bg, 7.0));
                let r = style::label_fit(
                    g,
                    inner.center().x,
                    inner.center().y,
                    style::Align::Center,
                    text.clone(),
                    style::PLAIN_SIZE,
                    style::ui_font(FontWeight::NORMAL),
                    ink,
                    inner.size.width - px(2.0 * m::SPACING),
                );
                agent::record(g, agent::Node::label(text, r));
            }
            return;
        };
        self.shown.set(Some(pic));
        let pw_f = f32::from(pic.size.width);
        if self.reported_w.get().is_none_or(|prev| (prev - pw_f).abs() > 0.25) {
            self.reported_w.set(Some(pw_f));
            if let Some(cb) = &self.on_sized {
                cb();
            }
        }
        let hair = style::hairline(g);
        let frame = Bounds::from_corners(pic.origin - point(hair, hair), pic.bottom_right() + point(hair, hair));
        style::fill_rect(g, frame, style::c(p.control_border));
        let s = g.scale_factor();
        let device = ((f32::from(pic.size.width) * s).round().max(1.0) as u32, (f32::from(pic.size.height) * s).round().max(1.0) as u32);
        self.last_device.set(Some((shot.size, device)));
        let want = (self.binding_gen, self.generation, device);
        // Made for this binding at this size: drawn as it is. Else only an
        // image from the SAME binding generation stands in while resizing
        // (never an image from a previous screen or retired connection).
        if let Some((made, img)) = &self.exact
            && made.0 == self.binding_gen
        {
            let _ = g.paint_image(pic, Default::default(), img.clone(), 0, false);
        }
        if self.exact.as_ref().is_none_or(|(made, _)| *made != want) && self.making != Some(want) && self.pending_want != Some(want) && self.asked.replace(Some(want)) != Some(want) {
            self.me.send(Msg::Asked);
        }
        agent::record(
            g,
            agent::Node { role: "Image", name: Some(self.name.clone()), value: Some(format!("{} × {}", shot.size[0], shot.size[1]).into()), bounds: pic, enabled: true, ..Default::default() },
        );
    }
}

/// A whole-logical-pixel rectangle for the viewport. Half a logical pixel
/// gained by rounding an outside edge would put the subsurface over the well.
fn fit_picture(room: Bounds<Pixels>, aspect: f32) -> Option<Bounds<Pixels>> {
    let (left, top) = (f32::from(room.left()).ceil(), f32::from(room.top()).ceil());
    let (right, bottom) = (f32::from(room.right()).floor(), f32::from(room.bottom()).floor());
    let (w, h) = (right - left, bottom - top);
    if w < 1.0 || h < 1.0 || !aspect.is_finite() || aspect <= 0.0 {
        return None;
    }
    let (pw, ph) = if w > h * aspect {
        ((h * aspect).round().clamp(1.0, w), h)
    } else {
        (w, (w / aspect).round().clamp(1.0, h))
    };
    let x = left + ((w - pw) / 2.0).floor();
    let y = top + ((h - ph) / 2.0).floor();
    Some(Bounds::from_corners(point(px(x), px(y)), point(px(x + pw), px(y + ph))))
}

/// Pure acceptance rule for async resize completions (Astra #5): a completed
/// image may only be installed if it belongs to the well's current binding
/// generation, is not older than the currently displayed frame generation, and
/// the well currently holds a `shot`.
fn should_accept_made(current_binding_gen: u64, current_exact_gen: Option<u64>, has_shot: bool, want: Made) -> bool {
    has_shot && want.0 == current_binding_gen && current_exact_gen.is_none_or(|g| want.1 >= g)
}

impl View for PictureWell {
    type Message = Msg;

    fn message(&mut self, msg: Msg, cx: &mut Cx<Self>) {
        match msg {
            Msg::Asked => {
                let Some(want) = self.asked.take() else { return };
                self.request_resample(want, cx);
            }
            Msg::Made(want, img) => {
                if self.making == Some(want) {
                    self.making = None;
                }
                let exact_gen = self.exact.as_ref().filter(|(m, _)| m.0 == self.binding_gen).map(|(m, _)| m.1);
                if should_accept_made(self.binding_gen, exact_gen, self.shot.is_some(), want)
                    && let Some(img) = img
                {
                    self.exact = Some((want, img));
                    cx.invalidate();
                }
                if let Some(next) = self.pending_want.take() {
                    self.request_resample(next, cx);
                }
            }
        }
    }

    fn body(&mut self, cx: &mut Cx<Self>) -> Element {
        div().size_full().overflow_hidden().child(cx.canvas(|v: &PictureWell, g, b| v.paint(b, g)).size_full())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_live_viewport_stays_within_a_short_well_at_an_odd_origin() {
        let room = Bounds::from_corners(point(px(19.2), px(83.7)), point(px(184.8), px(143.6)));
        let placed = fit_picture(room, 16.0 / 9.0).unwrap();
        assert!(placed.left() >= room.left() && placed.right() <= room.right());
        assert!(placed.top() >= room.top() && placed.bottom() <= room.bottom());
        assert_eq!((placed.top(), placed.bottom()), (px(84.0), px(143.0)));
        assert_eq!(placed.size.width, px(105.0));

        let no_room = Bounds::from_corners(point(px(19.2), px(83.1)), point(px(184.8), px(83.9)));
        assert!(fit_picture(no_room, 16.0 / 9.0).is_none(), "no external picture fits this clip");
    }

    #[test]
    fn final_pass_b1_f5_stale_binding_resize_is_rejected() {
        let screen_a_want: Made = (1, 5, (640, 400));
        let screen_b_want: Made = (2, 7, (640, 400));
        let screen_b_older: Made = (2, 6, (640, 400));
        let screen_b_resized: Made = (2, 7, (800, 500));
        // After clear() advances binding_gen from 1 to 2 and screen B's raw frame arrives,
        // screen A's late Msg::Made MUST be rejected while screen B's is accepted.
        assert!(!should_accept_made(2, None, true, screen_a_want));
        assert!(should_accept_made(2, None, true, screen_b_want));
        assert!(!should_accept_made(2, None, false, screen_b_want));
        // Out-of-order older frame within the same binding must never overwrite a newer frame.
        assert!(!should_accept_made(2, Some(7), true, screen_b_older));
        // Same-generation resize finishes cleanly.
        assert!(should_accept_made(2, Some(7), true, screen_b_resized));
    }
}
