//! Build ordinary controls for the native host and for saved checks.
//! Each generated control keeps its source location and rule links.

use super::*;

struct Parts<'a> {
    owner: &'a Node,
    away: bool,
    disabled: bool,
}

impl Parts<'_> {
    fn child(&self, vm: &mut Vm, kind: &str, part: &str, fields: &[(&str, &str)]) -> Res<Node> {
        // The ID is stored on the node, in its properties and in the
        // builder's set. Charge repeated strings before copying them.
        let mut bytes = 3 * (self.owner.key.len() + 1 + part.len());
        for rule in &self.owner.rules {
            bytes += size_of::<String>() + rule.len();
        }
        for (_, text) in fields {
            bytes += text.len();
        }
        let props = 1 + fields.len() + usize::from(self.away) + usize::from(self.disabled);
        vm.spend(1 + bytes / 16)?;
        vm.charge(256 + props * 64 + bytes)?;
        let key = format!("{}/{part}", self.owner.key);
        let mut child = Node { kind: kind.into(), key: key.clone(), start: self.owner.start, end: self.owner.end, rules: self.owner.rules.clone(), ..Default::default() };
        child.props.insert("id".into(), key.into());
        for &(field, text) in fields {
            child.props.insert(field.into(), text.into());
        }
        if self.away {
            child.props.insert("away".into(), true.into());
        }
        if self.disabled {
            child.props.insert("disabled".into(), true.into());
        }
        Ok(child)
    }

    fn text(&self, key: &str) -> &str {
        self.owner.props.get(key).and_then(J::as_str).unwrap_or_default()
    }

    fn required(&self, key: &str) -> Res<&str> {
        let value = self.text(key);
        if value.trim().is_empty() {
            return stop(format!("Give {} a visible {key}.", self.owner.kind));
        }
        Ok(value)
    }

    fn detail(&self, vm: &mut Vm, style: &str) -> Res<()> {
        let detail = self.text("detail");
        if !detail.trim().is_empty() {
            let text = self.child(vm, "Text", "detail", &[("content", detail), ("style", style)])?;
            leaf(vm, text)?;
        }
        Ok(())
    }

    fn button(&self, vm: &mut Vm, part: &str, label: &str, kind: &str, press: Option<u64>) -> Res<()> {
        let mut button = self.child(vm, "Button", part, &[("label", label), ("kind", kind)])?;
        if let Some(id) = press {
            vm.charge(64)?;
            button.callbacks.insert("press".into(), id);
        }
        leaf(vm, button)
    }

    fn confirmation(&self, vm: &mut Vm, accept: Option<u64>, cancel: Option<u64>) -> Res<()> {
        let question = self.required("question")?;
        let action = self.required("action")?;
        let title = self.child(vm, "Text", "question", &[("content", question), ("style", "heading")])?;
        leaf(vm, title)?;
        self.detail(vm, "body")?;
        let bar = self.child(vm, "ActionBar", "actions", &[])?;
        let limit = vm.limits.nodes;
        builder(vm)?.push(bar, limit)?;
        let label = self.text("cancel_label");
        self.button(vm, "cancel", if label.trim().is_empty() { "Cancel" } else { label }, "main", cancel)?;
        self.button(vm, "accept", action, "plain", accept)?;
        close(vm)
    }

    fn progress(&self, vm: &mut Vm, cancel: Option<u64>) -> Res<()> {
        let label = self.required("label")?;
        let number = |key: &str| self.owner.props.get(key).and_then(J::as_i64).unwrap_or(0);
        let total = number("total").max(0);
        let done = number("done").clamp(0, total);
        let mut bar = self.child(vm, "Bar", "bar", &[("name", label)])?;
        vm.charge(64)?;
        bar.props.insert("share".into(), (done as f64 / total.max(1) as f64).into());
        leaf(vm, bar)?;

        let name_len = label.len() + " progress".len();
        if name_len > crate::vm::LONGEST {
            return too_much("The progress label is too long.");
        }
        let mut count = self.child(vm, "Text", "count", &[])?;
        let content = format!("{done} of {total}");
        vm.spend(name_len / 16)?;
        vm.charge(3 * 64 + name_len + content.len())?;
        count.props.insert("name".into(), format!("{label} progress").into());
        count.props.insert("content".into(), content.into());
        count.props.insert("digits".into(), true.into());
        leaf(vm, count)?;
        if done < total && self.owner.props.get("has_cancel") == Some(&J::Bool(true)) {
            self.button(vm, "cancel", "Cancel", "plain", cancel)?;
        } else if let Some(id) = cancel {
            // A callback omitted from the tree must also be unreachable by ID.
            builder(vm)?.calls.remove(&id);
        }
        Ok(())
    }

    fn reading(&self, vm: &mut Vm, metric: bool) -> Res<()> {
        let label = self.required("label")?;
        if metric {
            // The figure carries this name for screen readers and checks.
            let mut caption = self.child(vm, "Text", "label", &[("content", label), ("style", "caption")])?;
            vm.charge(64)?;
            caption.props.insert("hidden".into(), true.into());
            leaf(vm, caption)?;
        }
        let style = if metric { "figure" } else { "body" };
        let value = self.child(vm, "Text", "reading", &[("content", self.text("reading")), ("name", label), ("style", style)])?;
        leaf(vm, value)?;
        if metric {
            self.detail(vm, "caption")?;
        }
        Ok(())
    }
}

fn leaf(vm: &mut Vm, child: Node) -> Res<()> {
    let limit = vm.limits.nodes;
    builder(vm)?.push(child, limit)?;
    close(vm)
}

pub(super) fn expand(vm: &mut Vm, node: &mut Node) -> Res<()> {
    if !matches!(node.kind.as_str(), "Confirmation" | "Progress" | "Metric" | "Property") {
        return Ok(());
    }
    let cancel = node.callbacks.remove("cancel");
    let accept = node.callbacks.remove("accept");
    let b = builder(vm)?;
    let inherited = |key: &str| b.stack.iter().chain([&*node]).any(|n| n.props.get(key) == Some(&J::Bool(true)));
    let parts = Parts { owner: node, away: inherited("away"), disabled: inherited("disabled") };
    // close() has popped the owner. Put its slot back while building the
    // children so Builder::push enforces the same depth as source controls.
    b.stack.push(Node::default());
    match node.kind.as_str() {
        "Confirmation" => parts.confirmation(vm, accept, cancel)?,
        "Progress" => parts.progress(vm, cancel)?,
        _ => parts.reading(vm, node.kind == "Metric")?,
    }
    node.children = builder(vm)?.stack.pop().expect("composite owner").children;
    Ok(())
}
