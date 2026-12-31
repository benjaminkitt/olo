//! Try both versions inside the review. Each side gets its own sandbox,
//! example records and controls. Neither side can open a real document.

use super::*;
use crate::EmbeddedPreview;

struct Side {
    pane: EmbeddedPreview,
    visible: bool,
}

pub(super) struct Comparison {
    sides: [Side; 2],
    selected: usize,
    epoch: u64,
}

impl Comparison {
    pub(super) fn new(desktops: [Desktop; 2], epoch: u64, cx: &mut Cx<Updater>) -> Self {
        let sides = desktops.map(|desktop| {
            let pane = desktop.embed(
                move |window: &mut Updater, result, cx| {
                    if epoch != window.epoch {
                        return;
                    }
                    if let Err(error) = result {
                        window.error = true;
                        window.status = error.clone();
                    }
                    cx.invalidate();
                },
                cx,
            );
            Side { pane, visible: false }
        });
        Self { sides, selected: 1, epoch }
    }

    pub(super) fn select(&mut self, index: usize) {
        if index < self.sides.len() {
            self.selected = index;
        }
    }

    pub(super) fn present(&mut self, index: usize, cx: &mut Cx<Updater>) -> Result<(), String> {
        let side = &mut self.sides[index];
        if !side.visible
            && let Some(result) = side.pane.present(cx)
        {
            result?;
            side.visible = true;
        }
        Ok(())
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
        let labels = ["Current version", "Proposed version"];
        let mut area = div().flex_1().min_w_0().min_h_0().flex().gap(px(m::SPACING));
        for (index, side) in self.sides.iter().enumerate() {
            if single && index != self.selected {
                continue;
            }
            let mut slot = div().flex_1().min_w_0().min_h_0().flex().flex_col().gap(px(m::TIGHT));
            // Keep both wells level, including when only the proposal
            // has a menu. The button belongs to this side’s sandbox.
            let mut header = div().flex().items_center().flex_shrink_0().h(px(m::CONTROL_HEIGHT)).gap(px(m::SPACING));
            let button_room = if single {
                let choose = cx.msg_with(|i: &usize| Msg::ShowSide(*i));
                let segments = labels.map(Segment::new);
                let width = olo_kit::widgets::segmented_width(&segments);
                if width + m::SPACING + m::BUTTON_MIN_WIDTH <= room {
                    header = header.child(SegmentedControl::new("preview-side", segments, self.selected).on_choose(choose));
                    room - width - m::SPACING
                } else {
                    let field = MenuField::new("preview-side", labels.into_iter().map(olo_kit::words::of).collect(), self.selected).name("Version");
                    let width = field.natural_width();
                    header = header.child(field.width(width).on_change(choose));
                    room - width - m::SPACING
                }
            } else {
                header = header.child(StringView::new(labels[index]).bold(true).height(m::CONTROL_HEIGHT));
                (room - m::SPACING) / 4.
            };
            let id = if index == 0 { "current-commands" } else { "proposed-commands" };
            if side.visible
                && let Some(button) = side.pane.commands(id, button_room, cx)
            {
                header = header.child(button);
            }
            slot = slot.child(header);
            if side.visible {
                slot = slot.child(side.pane.body());
            } else {
                slot = slot.child(side.pane.preparing(None));
                if side.pane.ready(cx) {
                    let epoch = self.epoch;
                    let to = cx.messenger();
                    cx.after_flush(move |_| {
                        to.send(Msg::ShowPreview(epoch, index));
                    });
                }
            }
            area = area.child(slot);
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
