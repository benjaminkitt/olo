//! Try both versions while reviewing an update. They stand side by side
//! where each has the width its example asks for, else one at a time.

use super::*;
use crate::comparison::{Comparison, parts};
use olo_kit::IntoElement as _;

/// The installed version, then the update.
fn names() -> [&'static str; 2] {
    [en!("Now"), en!("With the Update")]
}

pub(super) struct Pair {
    versions: Comparison,
    selected: usize,
    epoch: u64,
}

impl Pair {
    pub(super) fn new(desktops: [Desktop; 2], epoch: u64, cx: &mut Cx<Updater>) -> Self {
        let failed = move |window: &mut Updater, error: &str| {
            if epoch == window.epoch {
                window.error = true;
                window.status = error.to_owned();
            }
        };
        Self { versions: Comparison::new(desktops, failed, cx), selected: 1, epoch }
    }

    pub(super) fn select(&mut self, index: usize) {
        if index < names().len() {
            self.selected = index;
        }
    }

    pub(super) fn present(&mut self, index: usize, cx: &mut Cx<Updater>) -> Result<(), String> {
        self.versions.present(index, cx)
    }

    pub(super) fn body(&self, example: Option<&otalk_tools::ReplyExample>, cx: &mut Cx<Updater>) -> Element {
        let width = f32::from(cx.viewport_size().width);
        let room = width - 2. * m::WINDOW_INSET;
        // A narrow preview can hide the very controls the example shows.
        let single = width < 740.
            || example.is_some_and(|ex| {
                let preferred = ex.width.map_or_else(|| otalk_check::Fixture::default().width as f32, f32::from);
                room < 2. * preferred + m::SPACING
            });
        let mut area = div().flex_1().min_w_0().min_h_0().flex().gap(px(m::SPACING));
        for (index, name) in names().into_iter().enumerate() {
            if single && index != self.selected {
                continue;
            }
            // Keep both wells level, including when only the update has a
            // menu. The button belongs to this side’s sandbox.
            let (title, left) = if single {
                parts("preview-side", &names(), self.selected, room, cx.msg_with(|i: &usize| Msg::ShowSide(*i)))
            } else {
                (StringView::new(name).bold(true).height(m::CONTROL_HEIGHT).into_element(), (room - m::SPACING) / 4.)
            };
            let id = if index == 0 { "current-commands" } else { "proposed-commands" };
            let header = div().flex().items_center().flex_shrink_0().h(px(m::CONTROL_HEIGHT)).gap(px(m::SPACING)).child(title).children(self.versions.commands(index, id, left, cx));
            let epoch = self.epoch;
            let version = self.versions.body(index, move || Msg::ShowPreview(epoch, index), cx);
            area = area.child(div().flex_1().min_w_0().min_h_0().flex().flex_col().gap(px(m::TIGHT)).child(header).child(version));
        }
        let notice =
            if example.is_some_and(|ex| !ex.draft_steps.is_empty()) { tr!("OTalk tried extra steps in the proposed version using sample data.") } else { tr!("The comparison uses example data.") };
        let close = Button::new("Stop Comparing").on_click(cx.msg_with(|_| Msg::Compare));
        div()
            .size_full()
            .flex()
            .flex_col()
            .gap(px(m::SPACING))
            .p(px(m::WINDOW_INSET))
            .child(area)
            .child(div().flex().flex_shrink_0().items_center().gap(px(m::SPACING)).child(div().flex_1().min_w_0().child(StringView::new(notice).wrap(true))).child(close))
    }
}
