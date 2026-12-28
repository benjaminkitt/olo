//! An integer field and two buttons use the same change handler. Bind
//! each button to the next value in the frame where it was offered.

use super::*;

#[derive(Clone, Copy)]
pub(super) struct Range {
    pub from: i64,
    pub to: i64,
    step: i64,
    value: i64,
}

impl Range {
    pub(super) fn read(vm: &mut Vm, node: &mut Node) -> Res<Self> {
        let integer = |key: &str| node.props.get(key).and_then(J::as_i64);
        let (Some(value), Some(to)) = (integer("value"), integer("to")) else { return stop("Give Stepper a value and an upper limit.") };
        let from = integer("from").unwrap_or(0);
        let step = integer("step").unwrap_or(1);
        if step <= 0 || !(from..=to).contains(&value) {
            return stop("Use a positive step and a value between the two limits.");
        }
        vm.charge(3 * 64 + 20)?;
        node.props.insert("from".into(), from.into());
        node.props.insert("step".into(), step.into());
        node.props.insert("reading".into(), value.to_string().into());
        Ok(Self { from, to, value, step })
    }

    pub(super) fn buttons(self, vm: &mut Vm) -> Res<()> {
        let limit = vm.limits.nodes;
        for (part, verb, label, value) in
            [("decrease", "Decrease", "−", self.value.saturating_sub(self.step).max(self.from)), ("increase", "Increase", "+", self.value.saturating_add(self.step).min(self.to))]
        {
            let b = builder(vm)?;
            let parent = b.stack.last().expect("open Stepper");
            let change = parent.callbacks.get("change").filter(|_| value != self.value).copied();
            let bytes = parent.key.len() + part.len() + 1 + verb.len() + 1 + parent.label().len() + parent.rules.iter().map(|s| size_of::<String>() + s.len()).sum::<usize>();
            let mut child = Node { kind: "Button".into(), key: format!("{}/{part}", parent.key), start: parent.start, end: parent.end, rules: parent.rules.clone(), ..Default::default() };
            child.props.insert("name".into(), format!("{verb} {}", parent.label()).into());
            child.props.insert("label".into(), label.into());
            for key in ["hidden", "away"] {
                if parent.props.get(key) == Some(&J::Bool(true)) {
                    child.props.insert(key.into(), true.into());
                }
            }
            let mut charge = 576 + bytes;
            if let Some(id) = change {
                let mut call = b.calls[&id].clone();
                charge += call.origin.len() * size_of::<Span>();
                call.target = Target::Step(value);
                let press = callback_id();
                b.calls.insert(press, call);
                child.callbacks.insert("press".into(), press);
            } else {
                child.props.insert("disabled".into(), true.into());
            }
            vm.charge(charge)?;
            vm.spend(1 + bytes / 16)?;
            builder(vm)?.push(child, limit)?;
            close(vm)?;
        }
        Ok(())
    }
}
