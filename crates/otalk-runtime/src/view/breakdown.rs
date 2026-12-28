//! Keep the records in source order. Checks and the window share a list
//! of headings and items in display order, with one callback on the list.

use indexmap::IndexMap;
use otalk_lang::facts::fingerprint;

use super::{HashSet, J, Node, Res, Value, Vm, builder, close, stop};

fn items<'a>(node: &'a Node, name: &str) -> &'a [J] {
    node.props.get(name).and_then(J::as_array).map_or(&[], Vec::as_slice)
}

pub(super) fn prepare(vm: &mut Vm, node: &mut Node, handlers: &[(String, Value)]) -> Res<()> {
    let count = items(node, "labels").len();
    let amounts = items(node, "amounts");
    if count != amounts.len() || count > 512 || amounts.iter().any(|a| a.as_u64().is_none()) {
        return stop("Give Breakdown one nonnegative amount per label and at most 512 items.");
    }
    let has = |name: &str| node.props.get(name).is_some_and(|v| !v.is_null());
    let handler = |name: &str| handlers.iter().any(|(key, _)| key == name);
    // Keep the compact byte list and its immediate selection behavior
    // for existing views.
    if !["groups", "keys", "selected_key", "unit", "empty"].into_iter().any(has) && !handler("select_key") {
        return Ok(());
    }
    vm.spend(count)?;
    if has("groups") {
        let groups = items(node, "groups");
        if groups.len() != count || groups.iter().any(|v| v.as_str().is_none_or(|s| s.trim().is_empty())) {
            return stop("Give Breakdown one visible group name per item.");
        }
    }
    if (has("selected_key") || handler("select_key")) && !has("keys") {
        return stop("Give Breakdown keys to select an item by key.");
    }
    if (has("selected_key") && has("selected")) || (handler("select_key") && handler("select")) {
        return stop("Choose one selection method for Breakdown, by key or by index.");
    }
    if has("keys") {
        let keys = items(node, "keys");
        if keys.len() != count {
            return stop("Give Breakdown one key per item.");
        }
        vm.charge(count * 40)?;
        let mut seen = HashSet::with_capacity(count);
        for key in keys {
            let text = key.as_str().unwrap_or_default();
            if text.len() > 512 || text.trim().is_empty() || text.contains(char::is_control) || !seen.insert(text) {
                return stop("Give each Breakdown item a unique, nonblank key of at most 512 UTF-8 bytes without control characters.");
            }
        }
    }
    // A subtotal can exceed u64 even though every input fits an Int.
    let sum: u128 = amounts.iter().map(|v| u128::from(v.as_u64().unwrap())).sum();
    vm.charge(192)?;
    node.props.insert("sum".into(), sum.to_string().into());
    Ok(())
}

impl Node {
    /// Resolve a displayed Breakdown item to the argument the app expects.
    pub fn breakdown_pick(&self, row: &Node) -> Option<(&'static str, J)> {
        let index = row.props.get("record")?.as_u64()?;
        if self.callbacks.contains_key("select_key") {
            Some(("select_key", items(self, "keys").get(index as usize)?.clone()))
        } else {
            self.callbacks.contains_key("select").then(|| ("select", index.into()))
        }
    }
}

fn reading(amount: u128, unit: &str) -> String {
    if unit.is_empty() { amount.to_string() } else { format!("{amount} {unit}") }
}

struct List<'a> {
    node: &'a Node,
    selected: Option<usize>,
    scale: f64,
    unit: &'a str,
}

impl List<'_> {
    fn row(&self, vm: &mut Vm, label: &str, amount: u128, record: Option<usize>) -> Res<()> {
        let owner = self.node;
        let bytes = owner.key.len() * 2 + label.len() + self.unit.len() + owner.rules.iter().map(|s| size_of::<String>() + s.len()).sum::<usize>();
        vm.charge(768 + bytes)?;
        vm.spend(1 + bytes / 16)?;
        let mut row = Node { start: owner.start, end: owner.end, rules: owner.rules.clone(), ..Default::default() };
        row.props.insert("label".into(), label.into());
        row.props.insert("amount".into(), amount.to_string().into());
        row.props.insert("value".into(), reading(amount, self.unit).into());
        if let Some(i) = record {
            row.kind = "ListItem".into();
            row.key = match items(owner, "keys").get(i).and_then(J::as_str) {
                Some(key) => format!("{}/key:{:016x}", owner.key, fingerprint([key])),
                None => format!("{}/row:{i}", owner.key),
            };
            row.props.insert("record".into(), i.into());
            row.props.insert("selected".into(), (self.selected == Some(i)).into());
            row.props.insert("share".into(), (amount as f64 / self.scale).into());
        } else {
            row.kind = "Text".into();
            row.key = format!("{}/group:{:016x}", owner.key, fingerprint([label]));
            row.props.insert("role".into(), "heading".into());
        }
        let limit = vm.limits.nodes;
        builder(vm)?.push(row, limit)?;
        close(vm)
    }

    fn rows(&self, vm: &mut Vm) -> Res<()> {
        let labels = items(self.node, "labels");
        let amounts = items(self.node, "amounts");
        let amount = |i: usize| u128::from(amounts[i].as_u64().unwrap());
        let item = |vm: &mut Vm, i: usize| self.row(vm, labels[i].as_str().unwrap_or_default(), amount(i), Some(i));
        let groups = items(self.node, "groups");
        if groups.is_empty() {
            for i in 0..labels.len() {
                item(vm, i)?;
            }
            return Ok(());
        }
        vm.charge(groups.len() * 192)?;
        let mut sections = IndexMap::<&str, (u128, Vec<usize>)>::new();
        for (i, group) in groups.iter().enumerate() {
            let name = group.as_str().unwrap();
            vm.spend(1 + name.len() / 16)?;
            let (sum, rows) = sections.entry(name).or_default();
            *sum += amount(i);
            rows.push(i);
        }
        for (name, (sum, rows)) in sections {
            self.row(vm, name, sum, None)?;
            for i in rows {
                item(vm, i)?;
            }
        }
        Ok(())
    }
}

pub(super) fn populate(vm: &mut Vm) -> Res<()> {
    let parent = builder(vm)?.stack.last_mut().expect("open Breakdown");
    let Some(sum) = parent.props.get("sum").and_then(J::as_str) else { return Ok(()) };
    let sum = sum.parse::<u128>().unwrap();
    // Leave the owner's slot on the stack so generated rows observe
    // the same nesting and node limits as an ItemList.
    let mut node = std::mem::take(parent);
    let unit = node.props.get("unit").and_then(J::as_str).unwrap_or("B");
    let total = node.props.get("total").and_then(J::as_u64).unwrap_or_default();
    let selected = match node.props.get("selected_key").filter(|v| !v.is_null()) {
        Some(key) => items(&node, "keys").iter().position(|k| k == key),
        None => node.props.get("selected").and_then(J::as_u64).map(|n| n as usize),
    };
    let scale = sum.max(u128::from(total)).max(1) as f64;
    List { node: &node, selected, scale, unit }.rows(vm)?;
    let empty = node.props.get("empty").and_then(J::as_str).filter(|s| !s.trim().is_empty()).unwrap_or("No items");
    vm.charge(192 + unit.len() + empty.len())?;
    let value = if items(&node, "labels").is_empty() { empty.to_owned() } else { reading(sum, unit) };
    if node.props.get("value").is_some_and(J::is_string) {
        node.props.insert("has_custom_value".into(), true.into());
    } else {
        node.props.insert("value".into(), value.into());
    }
    let parent = builder(vm)?.stack.last_mut().expect("open Breakdown");
    node.children = std::mem::take(&mut parent.children);
    if let Some(row) = node.children.iter().position(|item| item.props.get("selected") == Some(&J::Bool(true))) {
        node.props.insert("bring_row".into(), row.into());
    }
    *parent = node;
    Ok(())
}
