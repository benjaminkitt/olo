//! A remote desktop in a kit view. The owner supplies frames and subscribes to
//! `olo_rdp_client::Input` to send events back over the same connection.

mod input;
#[cfg(test)]
mod tests;

use std::{cell::Cell, sync::Arc};

use olo_kit::{
    Bounds, CursorStyle, Cx, Element, InteractiveElement as _, Messenger, Painter, ParentElement as _, Pixels, RenderImage, ScrollHandle, Size, Styled as _, View, agent, div, menu, pictures, px,
    style, theme,
    widgets::{SCROLL_BAR, ScrollView},
};
use olo_rdp_client::Frame;

type Dimensions = (u32, u32);

pub enum Message {
    Resize,
    Resized(Option<Arc<RenderImage>>),
}

/// One view per connection. Actual size shows one remote pixel per display
/// pixel. The local scroll bars pan the desktop and the wheel goes to it.
///
/// While its window is out of sight, the surface keeps the newest frame
/// and neither scales nor paints it. The host forwards
/// [`View::window_shown`], and that frame shows when the window returns.
pub struct RemoteSurface {
    frame: Option<Arc<RenderImage>>,
    fit: bool,
    room: Size<Pixels>,
    scroll: ScrollHandle,
    cursor_hidden: bool,
    view_only: bool,
    input: input::Held,
    /// The picture relative to the canvas. Its position in the window can
    /// change as the canvas scrolls without another paint.
    picture: Cell<Option<Bounds<Pixels>>>,
    target: Cell<Option<Dimensions>>,
    me: Messenger<Message>,
    resizing: Option<Resize>,
    /// The picture scaled to the canvas, with the id of its frame.
    scaled: Option<(usize, Arc<RenderImage>)>,
    /// The window has returned and no frame has come since. The client
    /// sends none out of sight, so the next one can differ a lot.
    returned: bool,
}

struct Resize {
    frame: usize,
    from: Dimensions,
    to: Dimensions,
}

fn dimensions(image: &RenderImage) -> Dimensions {
    let size = image.size(0);
    (size.width.0 as u32, size.height.0 as u32)
}

impl RemoteSurface {
    pub fn new(cx: &mut Cx<Self>) -> Self {
        Self {
            frame: None,
            fit: true,
            room: Size::default(),
            scroll: ScrollHandle::new(),
            cursor_hidden: false,
            view_only: false,
            input: input::Held::default(),
            picture: Cell::new(None),
            target: Cell::new(None),
            me: cx.messenger(),
            resizing: None,
            scaled: None,
            returned: false,
        }
    }

    /// Retire the old picture and its input mapping as soon as a new
    /// desktop is negotiated, even if the first bitmap takes time.
    pub fn clear(&mut self, cx: &mut Cx<Self>) {
        self.release_input(cx);
        self.picture.set(None);
        self.target.set(None);
        self.frame = None;
        self.scaled = None;
        self.cursor_hidden = false;
        self.scroll = ScrollHandle::new();
        if let Some(resize) = &mut self.resizing {
            resize.from = (0, 0);
        }
        cx.invalidate();
    }

    pub fn set_frame(&mut self, frame: Frame, cx: &mut Cx<Self>) {
        let Frame { width, height, bgra } = frame;
        let from = (u32::from(width), u32::from(height));
        if width == 0 || height == 0 || (usize::from(width) * usize::from(height)).checked_mul(4) != Some(bgra.len()) {
            return;
        }
        let Some(image) = pictures::from_bgra(from.0, from.1, bgra) else { return };
        let changed = self.frame.as_deref().map(dimensions) != Some(from);
        if changed {
            if self.frame.is_some() {
                self.release_input(cx);
            }
            self.picture.set(None);
            self.target.set(None);
            self.scaled = None;
        }
        self.frame = Some(image);
        if std::mem::take(&mut self.returned) {
            self.show_newest(cx);
        } else if self.target.get().is_some() {
            self.resize(cx);
        } else if cx.is_window_shown() {
            cx.invalidate_at_frame();
        }
    }

    /// Keep the local scroll bars working while blocking pointer,
    /// keyboard and text input to the remote computer.
    pub fn set_view_only(&mut self, only: bool, cx: &mut Cx<Self>) {
        if self.view_only != only {
            if only {
                self.release_input(cx);
                self.input = Default::default();
            }
            self.view_only = only;
            cx.invalidate();
        }
    }

    pub fn set_fit(&mut self, fit: bool, cx: &mut Cx<Self>) {
        if self.fit != fit {
            self.fit = fit;
            self.target.set(None);
            self.scaled = None;
            cx.invalidate();
        }
    }

    pub fn focus(&mut self, cx: &mut Cx<Self>) {
        cx.focus();
    }

    pub fn set_cursor_hidden(&mut self, hidden: bool, cx: &mut Cx<Self>) {
        if self.cursor_hidden != hidden {
            self.cursor_hidden = hidden;
            if cx.is_window_shown() {
                cx.invalidate();
            }
        }
    }

    /// Show the newest frame at once, unscaled until a worker has scaled
    /// it. An older picture doesn't stay up meanwhile.
    fn show_newest(&mut self, cx: &mut Cx<Self>) {
        let Some(newest) = self.frame.as_ref().map(|frame| frame.id.0) else { return };
        if self.scaled.as_ref().is_some_and(|(frame, _)| *frame != newest) {
            self.scaled = None;
        }
        // A worker can still be scaling an earlier frame. Retire its
        // result as `clear` does.
        if let Some(resize) = &mut self.resizing
            && resize.frame != newest
        {
            resize.from = (0, 0);
        }
        cx.invalidate();
        self.resize(cx);
    }

    // One resize at a time. Frames arriving meanwhile replace the source
    // for the next one, so a slow worker never builds up a queue. Out of
    // sight, the newest frame waits for the window to return.
    fn resize(&mut self, cx: &mut Cx<Self>) {
        let (Some(src), Some(to)) = (&self.frame, self.target.get()) else { return };
        let done = self.scaled.as_ref().is_some_and(|(frame, image)| *frame == src.id.0 && dimensions(image) == to);
        if done || self.resizing.is_some() || !cx.is_window_shown() {
            return;
        }
        let from = dimensions(src);
        self.resizing = Some(Resize { frame: src.id.0, from, to });
        let src = src.clone();
        cx.work(move || resized(&src, from, to), Message::Resized);
    }

    /// The image to paint for `src`, the newest frame. While a worker
    /// scales it, the previous image stays under the pointer.
    fn image<'a>(&'a self, src: &'a Arc<RenderImage>) -> &'a Arc<RenderImage> {
        match &self.scaled {
            Some((_, image)) if self.target.get() == Some(dimensions(image)) => image,
            _ => src,
        }
    }

    fn paint(&self, g: &mut Painter, canvas: Bounds<Pixels>, focused: bool) {
        let Some(src) = &self.frame else { return };
        let room = style::snap(g, canvas);
        if room.is_empty() {
            self.picture.set(None);
            return;
        }
        let (w, h) = dimensions(src);
        let scale = g.scale_factor();
        let zoom = if self.fit { (f32::from(room.size.width) * scale / w as f32).min(f32::from(room.size.height) * scale / h as f32) } else { 1. };
        let width = (w as f32 * zoom).round().max(1.);
        let height = (h as f32 * zoom).round().max(1.);
        let pic = style::snap_centred(g, room.center(), width / scale, height / scale);
        self.picture.set(Some(Bounds { origin: pic.origin - canvas.origin, size: pic.size }));
        let to = (width as u32, height as u32);
        let target = (to != (w, h)).then_some(to);
        if self.target.replace(target) != target && target.is_some() {
            self.me.send(Message::Resize);
        }
        let _ = g.paint_image(pic, Default::default(), self.image(src).clone(), 0, false);
        if self.cursor_hidden && !self.view_only {
            g.set_cursor_style(CursorStyle::None, pic);
        }
        agent::record(
            g,
            agent::Node {
                role: "Image",
                name: Some("Remote Desktop".into()),
                value: Some(format!("{w} × {h}").into()),
                bounds: pic,
                clickable: !self.view_only,
                enabled: true,
                focused,
                ..Default::default()
            },
        );
    }

    fn bars(&self, scale: f32) -> (bool, bool) {
        let Some(src) = self.frame.as_deref().filter(|_| !self.fit) else { return (false, false) };
        let (w, h) = dimensions(src);
        let border = 4. * style::line_pixels(scale);
        let spare_x = (f32::from(self.room.width) * scale).round() - border - w as f32;
        let spare_y = (f32::from(self.room.height) * scale).round() - border - h as f32;
        // A bar on one side can leave too little room on the other.
        let bar = SCROLL_BAR * scale;
        (spare_x < 0. || spare_y < 0. && spare_x < bar, spare_y < 0. || spare_x < 0. && spare_y < bar)
    }
}

impl View for RemoteSurface {
    type Message = Message;

    fn window_activated(&mut self, active: bool, cx: &mut Cx<Self>) {
        if !active {
            self.release_input(cx);
        }
    }

    /// Show the newest frame as soon as the window returns, because an
    /// idle remote screen sends no other. The first frame to come after
    /// that shows at once too.
    fn window_shown(&mut self, shown: bool, cx: &mut Cx<Self>) {
        self.returned = shown;
        if shown {
            self.show_newest(cx);
        }
    }

    fn message(&mut self, message: Message, cx: &mut Cx<Self>) {
        match message {
            Message::Resize => self.resize(cx),
            Message::Resized(image) => {
                let Some(done) = self.resizing.take() else { return };
                // Out of sight, nobody needs it. The return scales the
                // frame that is newest by then.
                if !cx.is_window_shown() {
                    return;
                }
                let Some(src) = &self.frame else { return };
                let current = self.target.get() == Some(done.to) && dimensions(src) == done.from;
                if current {
                    self.scaled = image.map(|image| (done.frame, image));
                    cx.invalidate_at_frame();
                }
                if !current || src.id.0 != done.frame {
                    self.resize(cx);
                }
            }
        }
    }

    fn body(&mut self, cx: &mut Cx<Self>) -> Element {
        let scale = cx.scale_factor();
        let focused = cx.is_focused();
        let mut canvas = cx.canvas(move |v, g, b| v.paint(g, b, focused)).size_full().flex_shrink_0().paint_key(style::key((
            self.frame.as_ref().map(|f| f.id),
            self.scaled.as_ref().map(|(_, f)| f.id),
            self.fit,
            self.cursor_hidden,
            self.view_only,
            focused,
        )));
        if !self.fit
            && let Some(src) = &self.frame
        {
            let (w, h) = dimensions(src);
            canvas = canvas.min_w(px(w as f32 / scale)).min_h(px(h as f32 / scale));
        }
        let (across, down) = self.bars(scale);
        let palette = theme::palette();
        let well = ScrollView::new(&self.scroll)
            .horizontal(across)
            .vertical(down)
            .focused(focused && cx.is_window_active())
            .background(palette.shade(palette.panel_background, 1.18))
            .child(if self.view_only { canvas } else { Self::pointer(canvas, cx) });
        let release = cx.listener(|v, _: &bool, cx| v.release_input(cx));
        let root = div()
            .size_full()
            .overflow_hidden()
            .focusable()
            .on_focus_changed(move |focused, cx| {
                menu::chord_context(cx, (!*focused).then_some(0), 0.);
                cx.invalidate_owner();
                if !*focused {
                    release(focused, cx);
                }
            })
            .on_bounds_changed(cx.listener(|v, b: &Bounds<Pixels>, cx| {
                let old = v.bars(cx.scale_factor());
                v.room = b.size;
                if v.bars(cx.scale_factor()) != old {
                    cx.invalidate();
                }
            }))
            .child(well);
        if self.view_only { root } else { Self::keyboard(root, cx) }
    }
}

fn resized(image: &RenderImage, (w, h): Dimensions, (tw, th): Dimensions) -> Option<Arc<RenderImage>> {
    use fast_image_resize::{
        FilterType, PixelType, ResizeAlg, ResizeOptions, Resizer,
        images::{Image, ImageRef},
    };

    let src = ImageRef::new(w, h, image.as_bytes(0)?, PixelType::U8x4).ok()?;
    let mut dst = Image::new(tw, th, PixelType::U8x4);
    let filter = if tw < w { FilterType::Lanczos3 } else { FilterType::CatmullRom };
    let options = ResizeOptions::new().resize_alg(ResizeAlg::Convolution(filter)).use_alpha(false);
    Resizer::new().resize(&src, &mut dst, &options).ok()?;
    pictures::from_bgra(tw, th, dst.into_vec())
}
