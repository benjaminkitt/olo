use olo_kit::{
    Cx, Element, IntoElement as _, ParentElement as _, Styled as _, View as _, canvas, div, icons, metrics as m, px, style, theme, tr,
    widgets::{Button, CheckBox, Slider, StringView, ToolBar, turning_of},
};

use crate::{Mode, Report, Status, Workspace, write::display_path};

pub(super) fn row() -> Element {
    div().w_full().flex().items_center().gap(px(m::TIGHT)).flex_shrink_0()
}

fn one_line(text: String) -> String {
    if text.contains(['\n', '\r', '\t']) { text.split_whitespace().collect::<Vec<_>>().join(" ") } else { text }
}

pub(super) fn label(text: String) -> Element {
    div().flex_1().min_w_0().child(StringView::new(one_line(text)).cut(true))
}

impl Workspace {
    pub(super) fn notice_bar(&self, text: &str, cx: &Cx<Self>) -> Element {
        // Leave room for the translated warning and the editor below it.
        // The full text of longer paths remains available in the tip.
        let message = StringView::new(one_line(text.to_owned())).lines(3);
        let inset = Button::words_drop(cx.text_system(), olo_kit::scale_factor(), style::PLAIN_SIZE, style::ui_font(olo_kit::FontWeight::NORMAL));
        row().items_start().child(div().flex_1().min_w_0().pt(px(inset)).child(message)).child(self.action("Dismiss", "dismiss", cx))
    }

    pub(super) fn action(&self, title: &'static str, command: &'static str, cx: &Cx<Self>) -> Button {
        Button::new(title).on_click(cx.listener(move |v, _, cx| {
            v.command(command, cx);
        }))
    }

    pub(super) fn source(&self, side: usize, cx: &Cx<Self>) -> Element {
        let idle = self.clean(cx);
        // Prefer Draft/Schedule.txt and Final/Schedule.txt to two
        // identical abbreviations of a long path. Keep both full paths
        // on the buttons for tips and the agent tree.
        let common = self.paths[0].parent().zip(self.paths[1].parent()).map(|(a, b)| a.iter().zip(b).take_while(|(l, r)| l == r).map(|(part, _)| part).collect::<std::path::PathBuf>());
        let path = display_path(&self.paths[side]);
        let mut slot = div().min_w_0().flex_1().flex().items_center().gap(px(m::TIGHT));
        let choose = if side == 0 { self.action("Left…", "choose-left", cx) } else { self.action("Right…", "choose-right", cx) };
        let choose = choose.enabled(idle);
        if path.is_empty() {
            slot = slot.child(choose);
        } else {
            let shown = common.as_ref().filter(|p| p.parent().is_some()).and_then(|p| self.paths[side].strip_prefix(p).ok()).unwrap_or(&self.paths[side]);
            slot = slot.child(choose.agent_value(path.clone()).tip(path));
            let name = display_path(shown);
            let text = if let Some(d) = &self.editing.draft {
                if d.modified[side] {
                    format!("• {name}")
                } else if !d.revisions[side].is_empty() {
                    format!("{} · {name}", d.revisions[side])
                } else {
                    name
                }
            } else {
                name
            };
            slot = slot.child(div().min_w_0().flex_1().child(StringView::new(one_line(text)).name(true)));
        }
        slot
    }

    pub(super) fn empty(&self, cx: &Cx<Self>, height: f32) -> Element {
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

    pub(super) fn problem(&self, why: &str, cx: &Cx<Self>, height: f32) -> Element {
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
        let reason = StringView::new(one_line(why.to_owned())).color(style::c(theme::palette().failure)).centred(true);
        card = card.child(if height < 90. { reason.cut_words(true) } else { reason.lines(if height < 135. { 2 } else { 3 }) });
        if height >= 60. {
            let action = if self.ready() { self.action("Try Again", "refresh", cx) } else { self.action("Choose Left…", "choose-left", cx) };
            card = card.child(action.enabled(self.panel.is_none()));
        }
        div().size_full().flex().items_center().justify_center().child(card)
    }

    pub(super) fn progress_bar(&self, status: &str, cx: &Cx<Self>) -> Element {
        row().child(turning_of(m::LABEL_ROW)).child(label(status.to_owned())).child(self.action("Stop", "stop", cx))
    }

    pub(super) fn summary(&self, report: &Report) -> String {
        match report {
            Report::Files(lines) => {
                if self.editing.merging() {
                    return self.editing.ancestor.as_ref().map(|p| format!("{} · {}", tr!("Common ancestor"), p.display())).unwrap_or_else(|| tr!("Merge from Git Base").to_owned());
                }
                if let Some(offset) = lines.first_byte {
                    tr!("First difference at byte {} (0x{})", style::thousands(offset as usize), format!("{offset:X}"))
                } else if lines.binary {
                    tr!("Bytes {} to {}", lines.page, (lines.page + crate::files::PAGE).min(lines.sizes[0].max(lines.sizes[1])))
                } else if self.editing.pending.is_some() {
                    tr!("Aligning lines…").to_owned()
                } else if lines.hunks.is_empty() && self.filters.ignoring() {
                    tr!("No differences with these filters.").into()
                } else if lines.hunks.is_empty() {
                    tr!("Files match · {}", olo_kit::files::byte_count(lines.sizes[0]))
                } else {
                    let at = self.current_row();
                    let index = lines.hunks.partition_point(|n| *n <= at).max(1);
                    tr!("Change {} of {}", style::thousands(index), style::thousands(lines.hunks.len()))
                }
            }
            Report::Folders(rows) => {
                let skipped = rows.partition_point(|r| r.status <= Status::Special);
                let changed = rows.partition_point(|r| r.status != Status::Same) - skipped;
                if let Some(why) = self.selected().and_then(|r| r.reason.as_ref()) {
                    why.to_owned()
                } else if skipped > 0 {
                    tr!("{} differ · {} skipped", style::thousands(changed), style::thousands(skipped))
                } else if changed > 0 {
                    tr!("{} of {} differ", style::thousands(changed), style::thousands(rows.len()))
                } else {
                    tr!("Folders match").to_owned()
                }
            }
            Report::Images(images) => match images.changed {
                0 => tr!("Pixels match").to_owned(),
                1 => tr!("1 pixel differs").to_owned(),
                n => tr!("{} pixels differ", style::thousands(n)),
            },
        }
    }

    pub(super) fn navigate(&self, report: &Report, cx: &Cx<Self>) -> Option<Element> {
        let (previous, next, can_back, can_next) = match report {
            Report::Files(lines) if lines.binary => ("page-prev", "page-next", lines.page > 0, lines.page + crate::files::PAGE < lines.sizes[0].max(lines.sizes[1])),
            Report::Files(_) if self.merge_requested && !self.editing.merging() => {
                return Some(self.action("Choose Common Ancestor…", "choose-base", cx).enabled(self.clean(cx)).into_element());
            }
            Report::Folders(_) => return None,
            _ => {
                let any = match report {
                    Report::Images(images) => !images.regions.is_empty(),
                    Report::Files(lines) => self.editing.draft.as_ref().and_then(|d| d.merge.as_ref()).map_or(!lines.hunks.is_empty(), |m| m.remaining() > 1),
                    _ => false,
                };
                ("previous", "next", any, any)
            }
        };
        Some(div().flex().flex_shrink_0().gap(px(m::TIGHT)).child(self.action("Previous", previous, cx).enabled(can_back)).child(self.action("Next", next, cx).enabled(can_next)))
    }

    pub(super) fn footer_control(&self, kind: &str, cx: &Cx<Self>) -> Option<Element> {
        let report = self.report.as_ref()?;
        if self.distraction_free || self.problem.is_some() || self.progress.is_some() {
            return None;
        }
        let width = f32::from(self.room.width);
        match kind {
            "ChangeNavigation" => self.navigate(report, cx),
            "InspectEntry" if self.mode == Mode::Folders => {
                Some(self.action("Inspect", "inspect", cx).enabled(self.selected().is_some_and(|entry| entry.can_open())).tip("Compare the selected pair of files.").into_element())
            }
            "FolderDifferenceFilter" if self.mode == Mode::Folders && width >= 470. => Some(
                CheckBox::new("Differences only", self.changes_only)
                    .height(m::CONTROL_HEIGHT)
                    .on_toggle(cx.listener(|v, _, cx| {
                        v.command("changes-only", cx);
                    }))
                    .into_element(),
            ),
            "ComparisonStatus" if self.mode != Mode::Images => Some(label(self.summary(report))),
            "ImageMix" | "ImageZoom" | "ComparisonStatus" if self.mode == Mode::Images => {
                let out = self.action("−", "zoom-out", cx).min_width(m::CONTROL_HEIGHT).tip("Zoom Out").enabled(self.image.zoom > 100);
                let fit = self.action("Fit", "zoom-fit", cx).min_width(m::CONTROL_HEIGHT * 2.).tip("Fit Images");
                let zoom = self.action("+", "zoom-in", cx).min_width(m::CONTROL_HEIGHT).tip("Zoom In").enabled(self.image.zoom < 3200);
                if kind == "ImageZoom" {
                    return Some(div().flex().flex_shrink_0().gap(px(m::TIGHT)).child(out).child(fit).child(zoom));
                }
                let space = if self.has_part("ImageZoom") { width - out.natural_width() - fit.natural_width() - zoom.natural_width() - 3. * m::TIGHT } else { width };
                let slider = self.has_part("ImageMix") && matches!(self.image.kind, crate::images::Display::Reveal | crate::images::Display::Overlay);
                let show_count = self.has_part("ComparisonStatus") && (!slider || space >= 300.);
                if kind == "ComparisonStatus" {
                    return show_count.then(|| label(self.summary(report)));
                }
                if !slider {
                    return None;
                }
                let name = if self.image.kind == crate::images::Display::Reveal { "Reveal" } else { "Opacity" };
                let slider_width = if show_count { (space * 0.43).min(220.) } else { space.max(60.) };
                Some(
                    Slider::new("compare-mix", f32::from(self.image.amount), 0.0..=100.)
                        .step(1.)
                        .name(name)
                        .width(slider_width)
                        .on_change(cx.listener(|v, &n: &f32, cx| {
                            v.image.amount = n.round() as u8;
                            cx.invalidate();
                        }))
                        .into_element(),
                )
            }
            _ => None,
        }
    }

    pub(super) fn legacy_toolbar(&self, cx: &Cx<Self>) -> ToolBar {
        let bar = ToolBar::new(
            "compare-tools",
            "Comparison tools",
            cx.listener(|v, cmd: &str, cx| {
                v.perform(cmd, cx);
            }),
        );
        let mut bar = match self.mode {
            Mode::Files => bar
                .command("session-open", "folder-open")
                .command("git", "development")
                .separator()
                .toggle("edit", "styled-edit")
                .toggle("unified", "page-view")
                .toggle("fold", "list-bullets")
                .separator()
                .command("copy-left", "indent-less")
                .command("copy-right", "indent-more")
                .command("choose-base", "header-footer")
                .separator()
                .command("undo", "undo")
                .command("redo", "redo")
                .command("history", "list-numbers")
                .command("save", "save-document"),
            Mode::Folders => bar
                .command("session-open", "folder-open")
                .command("inspect-files", "document")
                .command("inspect-images", "image")
                .separator()
                .command("sync-left", "indent-less")
                .command("sync-right", "indent-more")
                .toggle("changes-only", "list-bullets"),
            Mode::Images => bar
                .command("session-open", "folder-open")
                .toggle("images", "windows")
                .toggle("reveal", "page-view")
                .toggle("overlay", "image")
                .toggle("blink", "video")
                .toggle("difference", "show-image")
                .separator()
                .command("previous", "indent-less")
                .command("next", "indent-more"),
        };
        bar = bar.separator().command("refresh", "restart").toggle("inspector", "preferences");
        bar.length(f32::from(self.room.width)).menus(&self.menus(cx))
    }
}
