//! A workspace can hide hosts without changing its active session.
use super::*;
use std::collections::BTreeSet;

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(transparent)]
pub(crate) struct HostFilter {
    hidden: BTreeSet<String>,
    #[serde(skip)]
    open: bool,
}

impl HostFilter {
    pub(super) fn is_empty(&self) -> bool {
        self.hidden.is_empty()
    }

    pub(super) fn shows(&self, host: &str) -> bool {
        !self.hidden.contains(host)
    }

    pub(super) fn controls(&self, st: &HubState, width: f32, cx: &mut olo_kit::Cx<RexWindow>) -> Option<Element> {
        crate::alternate::profile()?;
        let hosts = st.host_order.iter().filter_map(|id| st.hosts.get(id));
        let total = hosts.clone().count();
        let shown = hosts.clone().filter(|host| self.shows(&host.key)).count();
        if total < 2 && total == shown {
            return None;
        }
        let title = if shown == total { olo_kit::words::tr("Hosts").to_owned() } else { olo_kit::tr!("Hosts ({}/{})", shown, total) };
        let toggle = widgets::PaneSwitch::new(title, self.open).id("rex-host-filter").max_width(width).on_toggle(cx.listener(|window: &mut RexWindow, open: &bool, cx| {
            window.host_filter.open = *open;
            cx.invalidate();
        }));
        let mut group = div().w_full().flex_shrink_0().flex().flex_col().gap(px(m::TIGHT)).child(toggle);
        if self.open {
            let mut labels = HashMap::new();
            for host in hosts.clone() {
                let name = if host.label.is_empty() { &host.key } else { &host.label };
                *labels.entry(name).or_insert(0usize) += 1;
            }
            for host in hosts {
                let id = host.key.clone();
                let name = if host.label.is_empty() { &host.key } else { &host.label };
                let label = if labels[name] > 1 { format!("{name} ({id})") } else { name.clone() };
                // The wrapped control takes clicks across its full row.
                let row = widgets::CheckBox::new(label, self.shows(&id)).id(format!("rex-host-filter-{id}")).wrap().on_toggle(cx.listener(move |window: &mut RexWindow, checked: &bool, cx| {
                    if *checked {
                        window.host_filter.hidden.remove(&id);
                    } else {
                        window.host_filter.hidden.insert(id.clone());
                    }
                    cx.invalidate();
                }));
                group = group.child(row);
            }
            group = group.child(div().flex().justify_end().child(Button::new("Show All Hosts").id("rex-show-all-hosts").small().min_width(0.0).max_width(width).enabled(shown != total).on_click(
                cx.listener(|window: &mut RexWindow, _, cx| {
                    window.host_filter.hidden.clear();
                    cx.invalidate();
                }),
            )));
        }
        Some(group)
    }
}
