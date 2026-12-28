//! The menu bar and the Collector well offer the same per-item actions.

use std::collections::HashMap;

use olo_kit::{Bounds, Corner, Cx, Menu, Pixels, files::format_size, menu, style};

use super::{ChipId, Msg, ReviewChoice, UsagePane, collector_row, count, display_path, path_for_clipboard, scan::NodeId, size_of};

const GROUP: usize = 20;

struct Entry {
    source: ChipId,
    name: String,
    detail: String,
}

impl UsagePane {
    // The pending list can only shrink between scans. Active entries have
    // stable node IDs, even if another chip is added or removed.
    pub(super) fn review_id(&self, action: &str, index: usize) -> String {
        format!("collector-{action}:{}:{}:{index}", self.epoch, self.review.len())
    }

    fn active_id(&self, action: &str, id: NodeId) -> String {
        format!("collector-{action}:{}:{id}", self.epoch)
    }

    pub(super) fn review_choice(&self, command: &str) -> Option<ReviewChoice> {
        if self.busy.is_some() {
            return None;
        }
        let (prefix, row) = command.strip_prefix("collector-")?.split_once(':')?;
        let index = row.rsplit_once(':')?.1.parse::<usize>().ok()?;
        match prefix {
            "show" | "remove" if index < self.review.len() && command == self.review_id(prefix, index) => Some(if prefix == "show" { ReviewChoice::Show(index) } else { ReviewChoice::Remove(index) }),
            "view" | "drop" => {
                let id = NodeId::try_from(index).ok()?;
                if command != self.active_id(prefix, id) || !self.collected.contains(&id) {
                    return None;
                }
                Some(if prefix == "view" { ReviewChoice::View(id) } else { ReviewChoice::Drop(id) })
            }
            _ => None,
        }
    }

    pub(super) fn collector_caption(&self) -> Option<super::CollectorCaption> {
        if !self.has_collection() {
            return None;
        }
        let total = (self.review.len() + self.collected.len()) as u64;
        let items = super::plural(total, "1 item", "{n} items");
        if self.review.is_empty() {
            let amount = format_size(self.collected_size());
            return Some(super::CollectorCaption {
                heading: olo_kit::tr!("Collector: {} — {}", items, amount), brief: format!("{items} · {amount}"), short: format!("{} · {amount}", count(total))
            });
        }
        let pending = count(self.review.len() as u64);
        let summary = self.review_summary(&pending);
        let (brief, short) = if self.collected.is_empty() {
            (summary.clone(), pending)
        } else {
            let both = olo_kit::tr!("{} of {}", pending, count(total));
            (self.review_summary(&both), both)
        };
        Some(super::CollectorCaption { heading: olo_kit::tr!("Collector: {}, {}", items, summary), brief, short })
    }

    fn entries(&self) -> Vec<Entry> {
        let mut items = Vec::with_capacity(self.review.len() + self.collected.len());
        for (index, item) in self.review.iter().enumerate() {
            items.push(Entry { source: ChipId::Review(index), name: item.name(), detail: item.status().into() });
        }
        if let Some(scan) = &self.scan
            && !self.collected.is_empty()
        {
            let tree = scan.tree.read().unwrap();
            for &id in &self.collected {
                let node = &tree.nodes[id as usize];
                items.push(Entry { source: ChipId::Active(id), name: style::one_line(&node.name).into_owned(), detail: format_size(node.size) });
            }
        }
        // Avoid walking up the tree for names that are already unique.
        let mut names = HashMap::new();
        for item in &items {
            *names.entry(item.name.as_str()).or_insert(0) += 1;
        }
        let repeated = items.iter().enumerate().filter(|(_, item)| names[&*item.name] > 1).map(|(i, _)| i).collect::<Vec<_>>();
        for index in repeated {
            let entry = &mut items[index];
            let path = match entry.source {
                ChipId::Review(i) => self.review[i].path.clone(),
                ChipId::Active(id) => self.scan.as_ref().unwrap().tree.read().unwrap().path(id),
            };
            if path.to_str().is_none() {
                entry.name = path_for_clipboard(&path);
            } else if let Some(parent) = path.parent() {
                entry.name.push_str(" · ");
                entry.name.push_str(&style::one_line(&display_path(parent)));
            }
        }
        items
    }

    pub(super) fn collector_menu(&self, mut menu: Menu) -> Menu {
        let items = self.entries();
        let enabled = self.busy.is_none();
        let group = |mut m: Menu, first: usize, chunk: &[Entry]| {
            for (i, item) in chunk.iter().enumerate() {
                if i != 0 && first + i == self.review.len() {
                    m = m.separator();
                }
                let (show, remove) = match item.source {
                    ChipId::Review(index) => (self.review_id("show", index), self.review_id("remove", index)),
                    ChipId::Active(id) => (self.active_id("view", id), self.active_id("drop", id)),
                };
                let title = format!("{}. {} · {}", count((first + i + 1) as u64), item.name, item.detail);
                m = m.submenu(Menu::new(title).item("Show", show).enabled(enabled).item("Remove from Collector", remove).enabled(enabled));
            }
            m
        };
        if items.len() <= GROUP {
            return group(menu, 0, &items);
        }
        for (i, chunk) in items.chunks(GROUP).enumerate() {
            let first = i * GROUP;
            let title = format!("{}…{}", count((first + 1) as u64), count((first + chunk.len()) as u64));
            menu = menu.submenu(group(Menu::new(title), first, chunk));
        }
        menu
    }

    pub(super) fn open_collector(&self, bounds: Bounds<Pixels>, folded: bool, cx: &mut Cx<Self>) {
        if !self.has_collection() || self.busy.is_some() {
            return;
        }
        let menu = self.collector_menu(Menu::new(""));
        let choose = cx.msg_with(|command: &str| Msg::Command(command.to_owned()));
        let anchor = Bounds { origin: bounds.origin, size: size_of(f32::from(bounds.size.width), collector_row(folded)) };
        menu::popup(cx, menu, anchor, Corner::BottomLeft, choose);
    }

    pub(super) fn after_drop(&self, cx: &mut Cx<Self>) {
        if self.has_collection() && self.host.as_ref().is_none_or(|host| host.collector) {
            self.collector_focus.focus(cx);
        } else {
            self.list.focus(cx);
        }
    }
}
