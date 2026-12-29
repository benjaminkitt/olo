use olo_kit::{
    Bounds, Cx, Element, InteractiveElement as _, KeyDownEvent, ParentElement as _, Pixels, Styled as _, View as _, canvas, div, icons, metrics as m, px, style, theme, tr,
    widgets::{Button, CheckBox, StringView, turning_of},
};

use crate::{Mode, Report, Status, Workspace};

fn row() -> Element {
    div().w_full().flex().items_center().gap(px(m::TIGHT)).flex_shrink_0()
}

fn label(text: impl Into<olo_kit::SharedString>) -> Element {
    div().flex_1().min_w_0().child(StringView::new(text).cut(true))
}

impl Workspace {
    fn action(&self, title: &'static str, command: &'static str, cx: &Cx<Self>) -> Button {
        Button::new(title).on_click(cx.listener(move |v, _, cx| {
            v.command(command, cx);
        }))
    }

    fn sources(&self, cx: &Cx<Self>) -> Element {
        let idle = self.progress.is_none() && self.panel.is_none();
        // Prefer Draft/Schedule.txt and Final/Schedule.txt to two
        // identical abbreviations of a long path. Keep both full paths
        // on the buttons for tips and the agent tree.
        let common = self.paths[0].parent().zip(self.paths[1].parent()).map(|(a, b)| a.iter().zip(b).take_while(|(l, r)| l == r).map(|(part, _)| part).collect::<std::path::PathBuf>());
        let mut bar = row();
        if self.folders.is_some() && self.mode != Mode::Folders {
            bar = bar.child(self.action("Folders", "folders", cx).tip("Return to the folder comparison."));
        }
        for side in 0..2 {
            let path = self.paths[side].to_string_lossy().into_owned();
            if side == 1 && f32::from(self.room.width) >= 500. {
                bar = bar.child(self.action("Swap Sides", "swap", cx).enabled(idle && self.ready()).tip("Exchange the left and right sides."));
            }
            let mut slot = div().min_w_0().flex_1().flex().items_center().gap(px(m::TIGHT));
            let choose = if side == 0 { self.action("Left…", "choose-left", cx) } else { self.action("Right…", "choose-right", cx) };
            let choose = choose.enabled(idle);
            if path.is_empty() {
                slot = slot.child(choose);
            } else {
                let shown = common.as_ref().filter(|p| p.parent().is_some()).and_then(|p| self.paths[side].strip_prefix(p).ok()).unwrap_or(&self.paths[side]);
                slot = slot.child(choose.agent_value(path.clone()).tip(path));
                slot = slot.child(div().min_w_0().flex_1().child(StringView::new(shown.to_string_lossy().into_owned()).name(true)));
            }
            bar = bar.child(slot);
        }
        bar
    }

    fn empty(&self, cx: &Cx<Self>, height: f32) -> Element {
        let (icon, title, detail) = match self.mode {
            Mode::Files => ("document", "Compare two files", "Follow changes line by line, or see where the bytes first differ."),
            Mode::Folders => ("folder", "Compare two folders", "Find changed and missing files, including those in subfolders."),
            Mode::Images => ("image", "Compare two images", "See both images at the same scale and mark pixels that differ."),
        };
        let left = self.paths[0].as_os_str().is_empty();
        let right = self.paths[1].as_os_str().is_empty();
        let mut card = div().w_full().max_w(px(440.)).flex().flex_col().items_center().gap(px(m::TIGHT));
        if height >= 195. {
            card = card.child(
                canvas(move |g, b| {
                    icons::paint(g, b, icon);
                })
                .size(px(48.))
                .paint_key(style::key(icon))
                .mb(px(m::TIGHT)),
            );
        }
        let size = if height >= 125. { style::TITLE_SIZE } else { style::PLAIN_SIZE };
        if height >= 60. {
            card = card.child(StringView::new(title).bold(true).size(size).centred(true).cut(true).height(style::line_row(size)));
        }
        if height >= 120. {
            card = card.child(StringView::new(detail).dim(true).centred(true).lines(2));
        }
        let mut actions = row().justify_center();
        if height >= 125. {
            actions = actions.mt(px(m::SPACING));
        }
        if left {
            actions = actions.child(self.action("Choose Left…", "choose-left", cx).enabled(self.panel.is_none()).default(true));
        }
        if right {
            actions = actions.child(self.action("Choose Right…", "choose-right", cx).enabled(self.panel.is_none()).default(!left));
        }
        if !left && !right {
            actions = actions.child(self.action("Compare", "refresh", cx).default(true));
        }
        div().size_full().flex().items_center().justify_center().child(card.child(actions))
    }

    fn problem(&self, why: &str, cx: &Cx<Self>, height: f32) -> Element {
        let mut card = div().w_full().max_w(px(520.)).flex().flex_col().items_center().gap(px(m::TIGHT));
        if height >= 178. {
            card = card.child(
                canvas(|g, b| {
                    icons::paint(g, b, "warning");
                })
                .size(px(32.))
                .paint_key(0),
            );
        }
        if height >= 105. {
            card = card.child(StringView::new("Couldn’t compare these items").bold(true).cut(true).centred(true));
        }
        let reason = StringView::new(why.to_owned()).color(style::c(theme::palette().failure)).centred(true);
        card = card.child(if height < 90. { reason.cut_words(true) } else { reason.lines(if height < 135. { 2 } else { 3 }) });
        if height >= 60. {
            let action = if self.ready() { self.action("Try Again", "refresh", cx) } else { self.action("Choose Left…", "choose-left", cx) };
            card = card.child(action.enabled(self.panel.is_none()));
        }
        div().size_full().flex().items_center().justify_center().child(card)
    }

    fn footer(&self, cx: &Cx<Self>) -> Element {
        let width = f32::from(self.room.width);
        if let Some(status) = &self.progress {
            return row().child(turning_of(m::LABEL_ROW)).child(label(status.clone())).child(self.action("Stop", "stop", cx));
        }
        let mut bar = row();
        match &self.report {
            Some(Report::Files(lines)) => {
                let summary = if let Some(offset) = lines.first_byte {
                    tr!("First difference at byte {} (0x{})", style::thousands(offset as usize), format!("{offset:X}"))
                } else if lines.hunks.is_empty() {
                    tr!("Files match · {}", olo_kit::files::byte_count(lines.sizes[0]))
                } else {
                    let at = self.list.selected_row().unwrap_or_default();
                    let index = lines.hunks.partition_point(|n| *n <= at).max(1);
                    tr!("Change {} of {}", style::thousands(index), style::thousands(lines.hunks.len()))
                };
                bar = bar.child(label(summary));
                if !lines.binary {
                    let changes = !lines.hunks.is_empty();
                    bar = bar.child(self.action("Previous", "previous", cx).enabled(changes)).child(self.action("Next", "next", cx).enabled(changes));
                }
            }
            Some(Report::Folders(rows)) => {
                let skipped = rows.partition_point(|r| r.status <= Status::Special);
                let changed = rows.partition_point(|r| r.status != Status::Same) - skipped;
                let status = if let Some(why) = self.selected().and_then(|r| r.reason.as_ref()) {
                    why.to_owned()
                } else if skipped > 0 {
                    tr!("{} differ · {} skipped", style::thousands(changed), style::thousands(skipped))
                } else if changed > 0 {
                    tr!("{} of {} differ", style::thousands(changed), style::thousands(rows.len()))
                } else {
                    tr!("Folders match").to_owned()
                };
                bar = bar.child(label(status));
                if width >= 470. {
                    bar = bar.child(CheckBox::new("Differences only", self.changes_only).height(m::CONTROL_HEIGHT).on_toggle(cx.listener(|v, _, cx| {
                        v.command("changes-only", cx);
                    })));
                }
                let inspect = self.action("Inspect", "inspect", cx).enabled(self.selected().is_some_and(|entry| entry.can_open()));
                bar = bar.child(inspect.tip("Compare the selected pair of files."));
            }
            Some(Report::Images(images)) => {
                let summary = match images.changed {
                    0 => tr!("Pixels match").to_owned(),
                    1 => tr!("1 pixel differs").to_owned(),
                    n => tr!("{} pixels differ", style::thousands(n)),
                };
                let show = if self.difference { "Side by Side" } else { "Difference" };
                bar = bar.child(label(summary)).child(self.action(show, "difference", cx));
            }
            None => return div(),
        }
        if width >= 560. {
            bar = bar.child(self.action("Compare Again", "refresh", cx).enabled(self.panel.is_none()));
        }
        bar
    }

    pub(super) fn controls(&self, cx: &Cx<Self>) -> Element {
        let mut root = div()
            .size_full()
            .min_h_0()
            .min_w_0()
            .flex()
            .flex_col()
            .gap(px(m::TIGHT))
            .track_focus(&self.focus)
            .on_bounds_changed(cx.listener(|v, b: &Bounds<Pixels>, cx| {
                if v.room != b.size {
                    v.room = b.size;
                    cx.invalidate();
                }
            }))
            .on_key_down(cx.listener(|v, key: &KeyDownEvent, cx| {
                if key.keystroke.key == "escape" && v.progress.is_some() {
                    v.command("stop", cx);
                    cx.stop_propagation();
                }
            }));
        let mut height = f32::from(self.room.height);
        if self.paths.iter().any(|p| !p.as_os_str().is_empty()) {
            root = root.child(self.sources(cx));
            height -= m::CONTROL_HEIGHT + m::TIGHT;
        }
        let footer = self.progress.is_some() || (self.report.is_some() && self.problem.is_none());
        if footer {
            height -= m::CONTROL_HEIGHT + m::TIGHT;
        }
        let body = if let Some(why) = &self.problem {
            self.problem(why, cx, height)
        } else if let Some(report) = &self.report {
            self.results(report, height, cx)
        } else if self.progress.is_some() {
            div()
        } else {
            self.empty(cx, height)
        };
        root = root.child(div().relative().flex_1().min_h_0().min_w_0().overflow_hidden().child(body));
        if footer { root.child(self.footer(cx)) } else { root }
    }
}
