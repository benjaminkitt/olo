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
    scaled: Option<Arc<RenderImage>>,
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
        if self.target.get().is_some() {
            self.resize(cx);
        } else {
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
            cx.invalidate();
        }
    }

    // One resize at a time. Frames arriving meanwhile replace the source
    // for the next one, so a slow worker never builds up a queue.
    fn resize(&mut self, cx: &mut Cx<Self>) {
        let (Some(src), Some(to)) = (&self.frame, self.target.get()) else { return };
        if self.resizing.is_some() {
            return;
        }
        let from = dimensions(src);
        self.resizing = Some(Resize { frame: src.id.0, from, to });
        let src = src.clone();
        cx.work(move || resized(&src, from, to), Message::Resized);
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
        // While resizing, keep the previous image under the pointer.
        let image = self.scaled.as_ref().filter(|image| target == Some(dimensions(image))).unwrap_or(src);
        let _ = g.paint_image(pic, Default::default(), image.clone(), 0, false);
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

    fn message(&mut self, message: Message, cx: &mut Cx<Self>) {
        match message {
            Message::Resize => self.resize(cx),
            Message::Resized(image) => {
                let Some(done) = self.resizing.take() else { return };
                let Some(src) = &self.frame else { return };
                let current = self.target.get() == Some(done.to) && dimensions(src) == done.from;
                if current {
                    self.scaled = image;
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
            self.scaled.as_ref().map(|f| f.id),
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
