//! Both versions of an app, live in the window that asks about them.
//! Each has its own sandbox, example records and controls, and neither
//! can open a real document. App Update shows the two side by side where
//! they fit. The draft page of Ask for a Change shows one at a time.

use crate::{Desktop, EmbeddedPreview};
use olo_kit::{
    Cx, Element, IntoElement as _, View, WindowCx, metrics as m,
    widgets::{MenuField, Segment, SegmentedControl, segmented_width},
};

struct Version {
    pane: EmbeddedPreview,
    shown: bool,
}

/// The installed version, then the proposed one.
pub(crate) struct Comparison([Version; 2]);

impl Comparison {
    /// `failed` hears why a version couldn't go on.
    pub(crate) fn new<V: View>(desktops: [Desktop; 2], failed: impl Fn(&mut V, &str) + Clone + 'static, cx: &mut Cx<V>) -> Self {
        Self(desktops.map(|desktop| {
            let failed = failed.clone();
            let pane = desktop.embed(
                move |view: &mut V, result, cx| {
                    if let Err(error) = result {
                        failed(view, error);
                    }
                    cx.invalidate();
                },
                cx,
            );
            Version { pane, shown: false }
        }))
    }

    /// Put a version on the page once its first picture is ready. One that
    /// changed size in the meantime draws again and asks once more.
    pub(crate) fn present<V: View>(&mut self, index: usize, cx: &mut Cx<V>) -> Result<(), String> {
        let version = &mut self.0[index];
        if !version.shown
            && let Some(result) = version.pane.present(cx)
        {
            result?;
            version.shown = true;
        }
        Ok(())
    }

    /// The menu of the app's own commands, once the version shows.
    pub(crate) fn commands<V: View>(&self, index: usize, id: &'static str, room: f32, cx: &mut Cx<V>) -> Option<Element> {
        let version = &self.0[index];
        if version.shown { version.pane.commands(id, room, cx) } else { None }
    }

    /// The version itself. Until its first picture is ready, this measures
    /// the room for it. It then sends `ready`, and the view answers with
    /// [`Comparison::present`].
    pub(crate) fn body<V: View>(&self, index: usize, ready: impl FnOnce() -> V::Message + 'static, cx: &mut Cx<V>) -> Element
    where
        V::Message: Send,
    {
        let version = &self.0[index];
        if version.shown {
            return version.pane.body();
        }
        if version.pane.ready(cx) {
            let to = cx.messenger();
            cx.after_flush(move |_| {
                to.send(ready());
            });
        }
        version.pane.preparing(None)
    }
}

/// What a review shows: tabs where they all fit in `room` beside the
/// menu of the app's own commands, else one menu with the same choices.
/// The number is how much of `room` is left for that other menu.
pub(crate) fn parts(id: &'static str, names: &[&'static str], selected: usize, room: f32, choose: impl Fn(&usize, &mut WindowCx) + 'static) -> (Element, f32) {
    let segments = names.iter().map(|name| Segment::new(*name)).collect::<Vec<_>>();
    let left = room - segmented_width(&segments) - m::SPACING;
    if left >= m::BUTTON_MIN_WIDTH {
        return (SegmentedControl::new(id, segments, selected).on_choose(choose).into_element(), left);
    }
    let field = MenuField::new(id, names.iter().map(|name| olo_kit::words::of(*name)).collect(), selected).name("Version");
    let width = field.natural_width().min(room);
    (field.width(width).on_change(choose).into_element(), room - width - m::SPACING)
}
