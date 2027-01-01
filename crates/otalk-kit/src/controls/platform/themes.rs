//! Theme operations belong to a button on the currently mounted workspace.
//! An earlier confirmation cannot act on a replacement draft or window.

use super::*;
use olo_rex::preferences::ThemeEdit;
use std::sync::Weak;

#[derive(Clone)]
struct Request {
    binding: Weak<()>,
    worker: Weak<()>,
    target: Arc<Target>,
}

pub(crate) struct Target {
    key: String,
    origin: (u32, u32),
    operation: String,
    data: String,
}

impl Target {
    fn new(n: &Node) -> Self {
        Self { key: n.key.clone(), origin: (n.start, n.end), operation: n.string("operation").to_owned(), data: n.string("data").to_owned() }
    }

    pub(crate) fn matches(&self, n: &Node) -> bool {
        n.kind == "ThemeTool"
            && n.key == self.key
            && (n.start, n.end) == self.origin
            && !n.flag("disabled")
            && !n.flag("hidden")
            && !n.flag("away")
            && n.callbacks.len() == 1
            && n.callbacks.contains_key("change")
            && n.string("operation") == self.operation
            && n.string("data") == self.data
    }
}

impl Request {
    fn current(&self, w: &Window) -> bool {
        self.binding.upgrade().is_some_and(|binding| w.controls.platform.binding.as_ref().is_some_and(|live| Arc::ptr_eq(&binding, live)))
            && matches!(w.controls.platform.session, Some(Session::Terminal(_)))
            && w.controls.platform.layout_error.is_none()
            && w.component_owner().is_some_and(|owner| owner.ptr_eq(&self.worker))
            && w.component_node(&self.target.key).is_some_and(|n| self.target.matches(n))
    }

    fn reply(&self, result: Result<Value, String>, w: &mut Window, cx: &mut Cx<Window>) {
        if self.current(w) {
            let data = result.unwrap_or_else(|error| serde_json::json!({"problem":error}));
            // A queued edit can replace the draft after this frame but before
            // the worker dispatches the reply. Check its current data there too.
            w.invoke_guarded(&self.target.key, "change", vec![data.to_string().into()], gestures::Guard::Theme(self.target.clone()), cx);
        }
    }

    fn submit(&self, edit: ThemeEdit, w: &mut Window, cx: &mut Cx<Window>) {
        if !self.current(w) {
            return;
        }
        let owner = cx.view_handle();
        let request = self.clone();
        if let Err(message) = olo_rex::preferences::submit_theme(edit, move |result| {
            owner.update(move |w, cx| request.reply(result, w, cx));
        }) {
            self.reply(Err(message), w, cx);
        }
    }

    fn request(&self, w: &mut Window, cx: &mut Cx<Window>) {
        if !self.current(w) {
            return;
        }
        let edit = match ThemeEdit::read(&self.target.operation, &self.target.data) {
            Ok(edit) => edit,
            Err(message) => return self.reply(Err(message), w, cx),
        };
        let Some((title, message, verb)) = edit.confirmation() else {
            return self.submit(edit, w, cx);
        };
        let owner = cx.view_handle();
        let request = self.clone();
        // Only clicking the named action confirms. Escape and Return cancel.
        olo_kit::widgets::alert::open_protected_alert_over(cx.window_id(), title, "warning", &message, &[verb, "Cancel"], move |answer| {
            if answer == Some(0) {
                let (request, edit) = (request.clone(), edit.clone());
                owner.update(move |w, cx| request.submit(edit, w, cx));
            }
        });
    }
}

impl Platform {
    pub(in crate::controls) fn theme_tool(&self, n: &Node, cx: &Cx<Window>) -> Element {
        let Some(label) = ThemeEdit::label(n.string("operation")) else { return Button::new("Unavailable").enabled(false).into_element() };
        let Some(binding) = self.binding.as_ref().filter(|_| matches!(self.session, Some(Session::Terminal(_)))) else {
            return Button::new(label).enabled(false).into_element();
        };
        let binding = Arc::downgrade(binding);
        let target = Arc::new(Target::new(n));
        Button::new(label)
            .enabled(self.layout_error.is_none() && target.matches(n))
            .on_click(cx.listener(move |w: &mut Window, _, cx| {
                let Some(worker) = w.component_owner() else { return };
                Request { binding: binding.clone(), worker, target: target.clone() }.request(w, cx);
            }))
            .into_element()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_queued_theme_reply_belongs_to_one_draft_and_action() {
        let mut n = Node { key: "edit".into(), kind: "ThemeTool".into(), start: 42, end: 58, ..Node::default() };
        n.props.insert("operation".into(), "generate".into());
        n.props.insert("data".into(), "draft 1".into());
        n.callbacks.insert("change".into(), 1);
        let guard = gestures::Guard::Theme(Arc::new(Target::new(&n)));
        let accepts = |n: &Node| guard.resolve(n, &mut ["result".into()], &View::default());
        n.callbacks.insert("change".into(), 2);
        assert!(accepts(&n));
        for (key, value) in [("data", "draft 2".into()), ("operation", "save".into()), ("disabled", true.into()), ("hidden", true.into()), ("away", true.into())] {
            let mut changed = n.clone();
            changed.props.insert(key.into(), value);
            assert!(!accepts(&changed));
        }
        n.start += 1;
        assert!(!accepts(&n));
    }
}
