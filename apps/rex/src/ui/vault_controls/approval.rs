//! Confirm the native selection over its owning window. Entry and target
//! names never pass through a catalog lookup or a script-provided label.

mod grants;

use super::*;
use olo_kit::widgets::alert::{AlertFrame, alert_title, button_row};
use std::sync::atomic::{AtomicBool, Ordering};

struct Targets {
    status: Arc<Status>,
    ids: Vec<String>,
    resume: bool,
}

type Answer = Result<bool, Failure>;

pub(super) struct Review {
    title: &'static str,
    message: String,
    items: (String, Vec<String>),
    list: ListModel,
    approve: &'static str,
    answer: Option<Box<dyn FnOnce(Answer)>>,
    focus: FocusHandle,
    loading: Option<Arc<AtomicBool>>,
    summary: Option<grants::Summary>,
    grants: ListModel,
    share_until: Option<u64>,
    expiry: Due,
}

impl Drop for Review {
    fn drop(&mut self) {
        if let Some(cancel) = self.loading.take() {
            cancel.store(true, Ordering::Release);
        }
    }
}

impl Review {
    pub(super) fn open(owner: &Vault, title: &'static str, message: String, items: (String, Vec<String>), approve: &'static str, request: &Action, cx: &Cx<Vault>) -> WindowHandle<Self> {
        let token = owner.token;
        let targets = match request {
            Action::SetHosts { ids, permitted } => Some(Targets { status: owner.status.clone(), ids: ids.clone(), resume: *permitted }),
            _ => None,
        };
        let share_until = match request {
            Action::Change(Change::Share { grant, .. }) => grant.until,
            _ => None,
        };
        let send = cx.messenger();
        let width = if targets.as_ref().is_some_and(|targets| targets.resume) { 850. } else { 530. };
        let options = WindowOptions::alert(title, width, 1.).closes_with_parent();
        olo_kit::open_window_over(cx.window_id(), options, move |cx| {
            agent::protect(cx, true);
            let focus = FocusHandle::new();
            focus.focus(cx);
            cx.activate_window();
            let answer = Box::new(move |result| {
                send.send(Event::Answer(token, result));
            });
            let loading = targets.map(|targets| {
                let cancel = Arc::new(AtomicBool::new(false));
                let stop = cancel.clone();
                cx.work(move || targets.project(&stop), |result| result);
                cancel
            });
            let mut view = Self {
                title,
                message,
                items,
                list: ListModel::new(false),
                approve,
                answer: Some(answer),
                focus,
                loading,
                summary: None,
                grants: ListModel::new(false),
                share_until,
                expiry: Due::default(),
            };
            view.current(cx);
            view
        })
    }

    fn finish(&mut self, result: Answer, cx: &mut Cx<Self>) {
        if let Some(answer) = self.answer.take() {
            answer(result);
        }
        cx.request_close();
    }

    fn ready(&self) -> bool {
        self.loading.is_none() && self.summary.as_ref().is_none_or(|s| s.blocked().is_none())
    }

    // A grant may expire without a change to the saved vault or the
    // connected hosts. Recheck on the actual click as well as the timer.
    fn current(&mut self, cx: &mut Cx<Self>) -> bool {
        let Some(end) = self.share_until.or_else(|| self.summary.as_ref().and_then(|s| s.until)) else { return true };
        let at = now();
        if end <= at {
            let failure = if self.share_until.is_some() { Failure::ReviewExpired } else { Failure::Vault(olo_secret_vault::Error::Conflict) };
            self.finish(Err(failure), cx);
            return false;
        }
        let next = Instant::now().checked_add(Duration::from_secs(end - at));
        self.expiry.at(next, cx, |v, cx| {
            v.current(cx);
        });
        true
    }
}

impl View for Review {
    type Message = Option<grants::Summary>;

    fn message(&mut self, result: Self::Message, cx: &mut Cx<Self>) {
        let Some(summary) = result else { return };
        self.loading = None;
        self.summary = Some(summary);
        if self.current(cx) {
            cx.invalidate();
        }
    }

    fn close_requested(&mut self, _: &mut Cx<Self>) -> bool {
        if let Some(answer) = self.answer.take() {
            answer(Ok(false));
        }
        true
    }

    fn body(&mut self, cx: &mut Cx<Self>) -> Element {
        let buttons = button_row()
            .flex_wrap()
            .child(Button::new(self.approve).enabled(self.ready()).on_click(cx.listener(|v, _: &ClickEvent, cx| {
                if v.ready() && cx.is_window_active() && !agent::invoking() && v.current(cx) {
                    v.finish(Ok(true), cx);
                }
            })))
            .child(Button::new("Cancel").default(true).on_click(cx.listener(|v, _: &ClickEvent, cx| v.finish(Ok(false), cx))));
        let mut details = div().flex().flex_col().gap(px(m::SPACING)).pt(px(m::SPACING));
        for (index, line) in self.message.lines().filter(|s| !s.is_empty()).enumerate() {
            details = details.child(StringView::private_lines(line.to_owned(), 36).bold(index == 1));
        }
        let (count, items) = &self.items;
        if items.len() == 1 {
            details = details.child(StringView::private_lines(items[0].clone(), 36).bold(true));
        } else {
            let rows = ColumnListView::new(cx, "vault-review", &self.list, vec![Column::new(count.clone(), 360.).no_sort()], items.len(), |v: &Self, cell, g| {
                if let Some(name) = v.items.1.get(cell.row) {
                    private_cell(cell, g, name.clone());
                }
            })
            .fit_columns()
            .on_select(cx.listener(|v, _: &(), cx| {
                v.grants.state_mut().selected.clear();
                cx.invalidate();
            }));
            let height = widgets::list_height(items.len().min(if self.summary.is_some() { 4 } else { 6 }), m::LIST_ROW, true);
            details = details.child(div().h(px(height)).child(rows));
            if let Some(item) = self.list.selected_row().and_then(|i| items.get(i)) {
                details = details.child(StringView::private_lines(item.clone(), 36));
            }
        }
        if let Some(summary) = &self.summary {
            details = details.child(summary.panel(&self.grants, cx));
        } else if self.loading.is_some() {
            details = details.child(StringView::new("Loading…").dim(true));
        }
        AlertFrame::new("warning").child(alert_title(self.title)).child(details).child(div().pt(px(m::SECTION)).child(buttons)).into_element().track_focus(&self.focus).on_key_down(cx.listener(
            |_, event: &KeyDownEvent, cx| {
                if event.keystroke.key == "escape" {
                    cx.stop_propagation();
                    cx.request_close();
                }
            },
        ))
    }
}

fn private_cell(cell: &widgets::Cell<'_>, g: &mut Painter, text: String) {
    let inset = px(m::CELL_INSET);
    style::label_secret_fit(
        g,
        cell.bounds.left() + inset,
        cell.bounds.center().y,
        style::Align::Left,
        text,
        style::PLAIN_SIZE,
        style::ui_font(FontWeight::NORMAL),
        cell.text_color,
        cell.bounds.size.width - inset * 2.,
    );
}
