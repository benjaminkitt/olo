//! Hold the opening view so Apply uses the same IDs as the menus.
//! The worker checks both affected layouts again before contacting Rex.
use super::*;
use crate::workspace::Arrangement;
use olo_kit::{Cx, SharedString};
use serde_json::json;

pub(super) fn open(host: &str, view: &SessionView, args: Option<&Value>) -> ProviderRun {
    if let Some(args) = args.filter(|a| !a.as_object().is_some_and(|o| o.is_empty())) {
        return match Arrangement::capture(view, args) {
            Ok(plan) => ProviderRun::pending(the_hub().workspace_edit(host, view, Edit::Arrange(Box::new(plan)), None)),
            Err(why) => ProviderRun::refused(why),
        };
    }
    let Some(pane) = Arrangement::source(view) else { return ProviderRun::refused("Choose a pane.") };
    let anchors = Arrangement::anchors(view, pane);
    let mut others = Vec::new();
    {
        let state = the_hub().state.lock().unwrap_or_else(|e| e.into_inner());
        let tabs = crate::hub::session_tab_names(&state, host, view);
        for (window, tab) in view.windows.iter().zip(tabs) {
            for (n, id) in workspace::visible_blocks(window).into_iter().enumerate() {
                if id == pane {
                    continue;
                }
                let key = BlockKey { host_key: host.to_owned(), session_id: view.session_id.clone(), block_id: id.to_owned() };
                let name = crate::hub::name_of_pane(&state, &key).unwrap_or_default();
                others.push((id.to_owned(), format!("{} · {}  {}", style::one_line(&tab), n + 1, style::one_line(&name))));
            }
        }
    }
    let (tx, rx) = tokio::sync::oneshot::channel();
    let result = the_hub().workspace_submit(host, view, Submission::Arrange(rx), None);
    let options = WindowOptions::new("Arrange Panes", 420., 1.).dialog().fits_content();
    let permit = crate::ui::automation::Permit::current();
    let view = view.clone();
    let window = olo_kit::open_window(options, move |_| Arrange { view, anchors, others, action: 0, group: 0, target: 0, direction: 0, percent: 50, answer: Some(tx) });
    if let Some(permit) = permit
        && let Err(why) = permit.prompt(&window)
    {
        return ProviderRun::refused(why);
    }
    ProviderRun::pending(result)
}

struct Arrange {
    view: SessionView,
    anchors: Vec<(String, usize)>,
    others: Vec<(String, String)>,
    action: usize,
    group: usize,
    target: usize,
    direction: usize,
    percent: u8,
    answer: Option<tokio::sync::oneshot::Sender<Edit>>,
}

impl Arrange {
    fn request(&self) -> Value {
        if self.action == 2 {
            return json!({"mode":"swap", "block_id":self.others[self.target].0});
        }
        let direction = ["right", "left", "down", "up"][self.direction];
        json!({"mode":"split", "direction":direction, "anchor_id":self.anchors[self.group].0, "pair":self.action == 1, "percent":self.percent})
    }
}

impl View for Arrange {
    type Message = bool;

    fn message(&mut self, apply: bool, cx: &mut Cx<Self>) {
        if apply && let Some(tx) = self.answer.take() {
            match Arrangement::capture(&self.view, &self.request()) {
                Ok(plan) => {
                    let _ = tx.send(Edit::Arrange(Box::new(plan)));
                }
                Err(why) => {
                    olo_kit::widgets::alert::open_app_alert("Arrange Panes", "warning", &why, &["OK"], |_| {});
                }
            }
        }
        cx.request_close();
    }

    fn body(&mut self, cx: &mut Cx<Self>) -> Element {
        let mut actions: Vec<SharedString> = vec!["Split Pane".into(), "Add Two Panes".into()];
        if !self.others.is_empty() {
            actions.push("Swap Panes".into());
        }
        let mut fields = vec![widgets::MenuField::new("action", actions, self.action).label("Action").on_change(cx.listener(|v: &mut Self, index: &usize, cx| {
            v.action = *index;
            cx.invalidate();
        }))];
        if self.action == 2 {
            let names = self.others.iter().map(|(_, name)| SharedString::from(name.clone())).collect();
            fields.push(widgets::MenuField::new("pane", names, self.target).label("Pane").on_change(cx.listener(|v: &mut Self, index: &usize, cx| {
                v.target = *index;
                cx.invalidate();
            })));
        } else {
            if self.anchors.len() > 1 {
                let names = self.anchors.iter().map(|(_, n)| if *n == 1 { SharedString::from("Pane") } else { olo_kit::words::count(*n as u64, "{n} pane", "{n} panes").into() }).collect();
                fields.push(widgets::MenuField::new("group", names, self.group).label("Group").on_change(cx.listener(|v: &mut Self, index: &usize, cx| {
                    v.group = *index;
                    cx.invalidate();
                })));
            }
            let directions = vec!["Right".into(), "Left".into(), "Down".into(), "Up".into()];
            fields.push(widgets::MenuField::new("direction", directions, self.direction).label("Direction").on_change(cx.listener(|v: &mut Self, index: &usize, cx| {
                v.direction = *index;
                cx.invalidate();
            })));
        }
        let mut body = div()
            .flex()
            .flex_col()
            .p(px(m::WINDOW_INSET))
            .gap(px(m::SECTION))
            .bg(style::c(theme::palette().panel_background))
            .on_window_key_down(cx.listener(|_: &mut Self, event: &KeyDownEvent, cx| {
                if event.keystroke.key == "escape" && !event.keystroke.modifiers.modified() {
                    cx.stop_propagation();
                    cx.send(false);
                }
            }))
            .child(div().flex().flex_col().gap(px(m::SPACING)).children(widgets::line_up(fields, 0.)));
        if self.action != 2 {
            body = body.child(widgets::Slider::new("size", f32::from(self.percent), 1.0..=99.0).label("Size").value_text(format!("{}%", self.percent)).step(1.0).on_change(cx.listener(
                |v: &mut Self, percent: &f32, cx| {
                    v.percent = percent.round() as u8;
                    cx.invalidate();
                },
            )));
        }
        body.child(div().flex().items_center().justify_end().gap(px(m::SPACING)).child(Button::new("Cancel").on_click(cx.msg(false))).child(Button::new("Apply").default(true).on_click(cx.msg(true))))
    }
}
