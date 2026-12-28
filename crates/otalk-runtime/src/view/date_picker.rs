//! The app and its callbacks use ISO dates or null. A fill simulates
//! text entry, where a bad date clears the selection.

use jiff::civil::Date;

use super::{J, Node, Res, Vm, builder, stop};
use crate::time;

pub(super) const MAX_MARKS: usize = 512;

#[derive(Clone, Copy)]
pub(crate) struct Bounds {
    first: i32,
    last: i32,
}

// The general Date decoder can take the day from a timestamp. A picker
// callback must supply exactly the day that the app would display.
fn iso(text: &str) -> Option<i32> {
    if text.len() != 10 {
        return None;
    }
    let day = time::read_date(text)?;
    (time::iso_date(day) == text).then_some(day)
}

impl Bounds {
    fn read(node: &Node) -> Res<Self> {
        let date = |key: &str| time::read_date(node.props.get(key)?.as_str()?);
        let (Some(first), Some(last)) = (date("earliest"), date("latest")) else { return stop("DatePicker needs valid date limits.") };
        if first > last {
            return stop("Set DatePicker’s earliest date on or before its latest date.");
        }
        Ok(Self { first, last })
    }

    fn contains(self, day: i32) -> bool {
        (self.first..=self.last).contains(&day)
    }

    pub(crate) fn accepts(self, value: &J) -> bool {
        value.is_null() || value.as_str().and_then(iso).is_some_and(|day| self.contains(day))
    }
}

pub(super) fn prepare(vm: &mut Vm, node: &mut Node) -> Res<Bounds> {
    let now = vm.now;
    let today = *builder(vm)?.calendar_day.get_or_insert_with(|| time::date_of(now));
    vm.charge(3 * (64 + 10))?;
    node.props.insert("today".into(), time::iso_date(today).into());
    // Ask the same formatter that writes the snapshot for the two
    // extreme days it can represent.
    for (key, limit) in [("earliest", i32::MIN), ("latest", i32::MAX)] {
        if node.props.get(key).is_none_or(J::is_null) {
            node.props.insert(key.into(), time::iso_date(limit).into());
        }
    }
    let bounds = Bounds::read(node)?;
    if !node.props.get("value").is_some_and(|v| bounds.accepts(v)) {
        return stop("Give DatePicker a date within its limits or none.");
    }
    // MonthGrid searches sorted days. A service history can include
    // dates before the earliest day the user can choose now.
    if let Some(days) = node.props.get_mut("marks").and_then(J::as_array_mut)
        && days.len() > 1
    {
        vm.spend(days.len() * days.len().ilog2() as usize)?;
        days.sort_unstable_by(|a, b| a.as_str().cmp(&b.as_str()));
        days.dedup();
    }
    Ok(bounds)
}

// A workspace can fold an earlier pane when it sees the later ones.
// Decide whether the clock is needed after it has arranged them all.
pub(super) fn visible(nodes: &[Node]) -> bool {
    nodes.iter().any(|n| n.props.get("away") != Some(&J::Bool(true)) && !matches!(n.kind.as_str(), "Commands" | "CommandMenu") && (n.kind == "DatePicker" || visible(&n.children)))
}

fn typed_day(text: &str, today: &str) -> Option<i32> {
    let text = text.trim();
    if text.contains('-') {
        return iso(text);
    }
    if text.len() > 128 {
        return None;
    }
    // A check always understands English month names and uses the
    // preview's local year, independent of the host's language or clock.
    let mut words = text.split_whitespace();
    let (a, b) = (words.next()?, words.next()?);
    let (day, month) = if a.as_bytes()[0].is_ascii_digit() { (a, b) } else { (b.strip_suffix(',').unwrap_or(b), a) };
    let year = words.next().or_else(|| today.get(..4))?;
    if words.next().is_some() || day.len() > 2 || year.len() != 4 || !day.bytes().chain(year.bytes()).all(|b| b.is_ascii_digit()) {
        return None;
    }
    let date = format!("{day} {} {year}", month.strip_suffix('.').unwrap_or(month));
    ["%d %b %Y", "%d %B %Y"].into_iter().find_map(|form| Date::strptime(form, &date).ok()).map(time::days)
}

impl Node {
    pub(crate) fn date_input(&self, text: &str) -> Res<Option<i32>> {
        let bounds = Bounds::read(self)?;
        let today = self.props.get("today").and_then(J::as_str).unwrap_or_default();
        Ok(typed_day(text, today).filter(|&day| bounds.contains(day)))
    }
}
