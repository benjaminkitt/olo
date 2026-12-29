use super::*;

pub(super) struct Page {
    list: ListModel,
    links: Vec<VisibleLink>,
    empty: String,
}

impl Page {
    pub(super) fn loaded(&mut self, result: Result<Vec<VisibleLink>, String>) {
        match result {
            Ok(links) => {
                self.links = links;
                self.empty = olo_kit::words::tr("No links are visible in this pane.").to_owned();
            }
            Err(reason) => self.empty = providers::command_message(&reason),
        }
    }
}

impl PathPicker {
    pub(super) fn can_browse(&self) -> bool {
        self.pane.supports("list_dir") && (self.pane.previews_local_files() || self.pane.supports("download_begin"))
    }

    pub(super) fn show_links(&mut self, cx: &mut Cx<Self>) {
        if let Some(job) = self.load.take() {
            job.abort();
        }
        self.serial += 1;
        self.list.let_go();
        let list = ListModel::new(false);
        list.focus(cx);
        self.links = Some(Page { list, links: Vec::new(), empty: olo_kit::words::tr("Reading visible links…").to_owned() });
        let (pane, serial, to) = (self.pane.clone(), self.serial, cx.messenger());
        self.load = Some(the_hub().rt.spawn_blocking(move || to.send(Choice::Links(serial, pane.visible_links()))).abort_handle());
        cx.invalidate();
    }

    fn choose_link(&mut self, cx: &mut Cx<Self>) {
        let Some(page) = &self.links else { return };
        let Some(link) = page.list.selected_row().and_then(|i| page.links.get(i)) else { return };
        if let Some(reply) = self.answer.take() {
            let _ = reply.send(Pick::Link(link.clone()));
        }
        cx.request_close();
    }

    pub(super) fn link_page(&self, page: &Page, width: f32, cx: &mut Cx<Self>) -> Element {
        let rows = ColumnListView::new(cx, "rex-visible-links", &page.list, vec![Column::new("Visible Links", (width - 24.).max(80.)).no_sort()], page.links.len(), |v: &Self, cell, g| {
            if let Some(link) = v.links.as_ref().and_then(|p| p.links.get(cell.row)) {
                cell.text(g, link.target.clone());
            }
        })
        .on_select(cx.listener(|_: &mut Self, _, cx| cx.invalidate()))
        .on_open(cx.listener(|v: &mut Self, _: &usize, cx| v.choose_link(cx)));
        let area = div().min_h_0().flex_1();
        let content = if page.links.is_empty() { area.flex().flex_col().justify_center().child(StringView::new(page.empty.clone()).cut(true).centred(true).dim(true)) } else { area.child(rows) };
        let selected = page.list.selected_row().and_then(|i| page.links.get(i));
        let label = if selected.is_some_and(|r| r.file) { "Quick Look" } else { "Open Link" };
        div()
            .size_full()
            .flex()
            .flex_col()
            .p(px(m::WINDOW_INSET))
            .gap(px(m::SPACING))
            .on_window_key_down(cx.listener(|_: &mut Self, e: &KeyDownEvent, cx| {
                if e.keystroke.key == "escape" && !e.keystroke.composing && !e.keystroke.modifiers.modified() {
                    cx.stop_propagation();
                    cx.request_close();
                }
            }))
            .child(div().flex().items_center().gap(px(m::SPACING)).child(div().flex_1().min_w_0().child(StringView::new(self.pane.destination()).bold(true).cut(true))).children(
                self.can_browse().then(|| {
                    Button::new("Browse Files").on_click(cx.listener(|v: &mut Self, _, cx| {
                        v.links = None;
                        v.field.focus(cx);
                        v.load(cx);
                    }))
                }),
            ))
            .children((!self.pane.previews_local_files()).then(|| StringView::new("For remote panes, Quick Look lists only HTTPS links.").wrap(true).dim(true)))
            .child(content)
            .child(StringView::new(selected.map_or_else(String::new, |link| link.target.clone())).cut(true))
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_end()
                    .gap(px(m::SPACING))
                    .child(Button::new("Cancel").on_click(cx.listener(|_: &mut Self, _, cx| cx.request_close())))
                    .child(Button::new(label).enabled(selected.is_some()).default(true).on_click(cx.listener(|v: &mut Self, _, cx| v.choose_link(cx)))),
            )
            .into_element()
    }
}
