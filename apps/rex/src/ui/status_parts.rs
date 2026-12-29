//! The workspace view chooses the parts of its status line. Values and click
//! targets come from the focused pane, so a view never reads terminal data.

use std::sync::{Arc, LazyLock};

use olo_kit::{Cx, Element, IntoElement as _, ParentElement as _, SharedString, Styled as _, div, metrics as m, px, style, widgets};

use super::{RexWindow, WinMsg};
use crate::hub::{HostHas, Transfer as FileTransfer};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Kind {
    Host,
    Folder,
    Grid,
    Transfer,
    Transcript,
    Connection,
    Helper,
    Bridge,
    Skill,
    Pool,
    Backup,
}

use Kind::*;

// Standalone Rex uses this order. A workspace in OTalk supplies its own list.
const NATIVE: &[(Kind, &str, &str)] = &[
    (Host, "host", "Host"),
    (Folder, "folder", "Current Folder"),
    (Grid, "grid", "Terminal Size"),
    (Transfer, "transfer", "File Transfer"),
    (Transcript, "transcript", "Transcript"),
    (Connection, "connection", "Connection"),
    (Helper, "helper", "Typing helper"),
    (Bridge, "bridge", "Olo’s bridge"),
    (Skill, "skill", "Skill for agents"),
    (Pool, "pool", "Token Manager"),
    (Backup, "backup", "Backups"),
];

#[derive(Clone, Debug, PartialEq, Eq)]
struct Item {
    kind: Kind,
    name: SharedString,
    detail: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StatusParts(Arc<[Item]>);

impl Default for StatusParts {
    fn default() -> Self {
        static NATIVE_PARTS: LazyLock<StatusParts> = LazyLock::new(|| StatusParts(NATIVE.iter().map(|&(kind, _, name)| Item { kind, name: SharedString::new_static(name), detail: true }).collect()));
        NATIVE_PARTS.clone()
    }
}

impl StatusParts {
    /// Read each StatusItem's kind, optional name and detail flag in view order.
    pub fn new(items: impl IntoIterator<Item = (String, String, bool)>) -> Result<Self, String> {
        let mut parts: Vec<Item> = Vec::new();
        for (id, name, detail) in items {
            let Some(&(kind, _, label)) = NATIVE.iter().find(|(_, key, _)| *key == id.as_str()) else {
                return Err(format!("Unknown Rex status item “{id}”."));
            };
            if parts.iter().any(|item| item.kind == kind) {
                return Err(format!("The Rex status line lists “{id}” twice."));
            }
            // The kit translates literal names each time the language changes.
            let name = name.trim();
            let name = if name.is_empty() || name == label { SharedString::new_static(label) } else { SharedString::new(name) };
            // The kit uses each indicator's name as its click target.
            if parts.iter().any(|item| item.name == name) {
                return Err(format!("Two Rex status items use the name “{name}”."));
            }
            parts.push(Item { kind, name, detail });
        }
        Ok(Self(parts.into()))
    }

    pub(super) fn empty() -> Self {
        Self(Arc::default())
    }

    pub(super) fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub(super) fn shows(&self, kind: Kind) -> bool {
        self.0.iter().any(|item| item.kind == kind)
    }

    pub(super) fn detailed(&self, kind: Kind) -> bool {
        self.0.iter().any(|item| item.kind == kind && item.detail)
    }

    pub(super) fn has_indicators(&self) -> bool {
        self.0.iter().any(|item| matches!(item.kind, Helper | Bridge | Skill | Pool | Backup))
    }

    pub(super) fn text(&self, host: &str, folder: &str, grid: &str) -> String {
        let mut label = String::new();
        for item in self.0.iter() {
            let part = match item.kind {
                Host => host,
                Folder if !item.detail => folder.trim_end_matches('/').rsplit('/').next().filter(|s| !s.is_empty()).unwrap_or(folder),
                Folder => folder,
                Grid => grid,
                _ => continue,
            };
            if !part.is_empty() {
                if !label.is_empty() {
                    label.push_str(" · ");
                }
                label.push_str(part);
            }
        }
        label
    }

    pub(super) fn row(&self, fields: Fields, cx: &Cx<RexWindow>) -> Vec<Element> {
        let Fields { line, mut cancel, mut transfer, mut transcript, mut connection, mut indicators } = fields;
        let mut label = Some(div().flex_1().min_w_0().child(line).into_element());
        let mut row = Vec::new();
        let mut marks = Vec::new();
        // Keep adjacent marks together so the kit can align them to device
        // pixels and place their tips six points clear of the separator.
        for item in self.0.iter() {
            let element = match item.kind {
                Host | Folder | Grid => label.take(),
                Transfer => transfer.take().map(super::transfer_said),
                Transcript => transcript.take(),
                Connection => connection.take().map(waiting_host),
                _ => {
                    if let Some((host, has)) = &mut indicators
                        && let Some((mark, message)) = item.indicator(host, has)
                    {
                        let open = cx.msg(message);
                        marks.push(mark.on_click(move |cx| open(&(), cx)));
                    }
                    continue;
                }
            };
            if let Some(element) = element {
                if !marks.is_empty() {
                    row.push(widgets::indicators(std::mem::take(&mut marks), 6.0));
                }
                row.push(element);
                if label.is_none() {
                    row.extend(cancel.take());
                }
            }
        }
        if !marks.is_empty() {
            row.push(widgets::indicators(marks, 6.0));
        }
        // A view with only indicators still needs room for errors and the
        // button that cancels an update review.
        if let Some(label) = label {
            row.insert(0, label);
            if let Some(cancel) = cancel {
                row.insert(1, cancel);
            }
        }
        row
    }
}

pub(super) struct Fields {
    pub line: Element,
    pub cancel: Option<Element>,
    pub transfer: Option<FileTransfer>,
    pub transcript: Option<Element>,
    pub connection: Option<String>,
    pub indicators: Option<(String, HostHas)>,
}

impl Item {
    fn indicator(&self, host: &str, has: &mut HostHas) -> Option<(widgets::Indicator, WinMsg)> {
        use widgets::Mark;
        let (symbol, state, message) = match self.kind {
            Helper => (Mark::Keyboard, &mut has.helper, WinMsg::HostOpen(host.to_owned())),
            Bridge => (Mark::Bridge, has.bridge.as_mut()?, WinMsg::HostOpen(host.to_owned())),
            Skill => (Mark::Book, has.skill.as_mut()?, WinMsg::AccountOpen(host.to_owned())),
            Pool => (Mark::Jar, has.pool.as_mut()?, WinMsg::PoolOpen(host.to_owned())),
            Backup => (Mark::Backup, has.backup.as_mut()?, WinMsg::BackupOpen(host.to_owned())),
            _ => return None,
        };
        let mut mark = widgets::Indicator::new(self.name.clone(), symbol).on(state.on);
        if self.detail {
            mark = mark.says(std::mem::take(&mut state.said));
        }
        Some((mark, message))
    }
}

fn waiting_host(said: String) -> Element {
    div()
        .flex_shrink_0()
        .flex()
        .flex_row()
        .items_center()
        .gap(px((m::TIGHT * style::SMALL_SIZE / style::PLAIN_SIZE).round()))
        .child(crate::panels::light_of(crate::panels::Light::Waiting, (crate::panels::LIGHT * style::SMALL_SIZE / style::PLAIN_SIZE).round()))
        .child(widgets::StringView::new(said).size(style::SMALL_SIZE).height(m::LABEL_ROW))
        .into_element()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hub::Has;

    fn item(kind: &str, name: &str, detail: bool) -> (String, String, bool) {
        (kind.into(), name.into(), detail)
    }

    #[test]
    fn status_line_preserves_the_native_order_and_translatable_names() {
        let parts = StatusParts::default();
        assert_eq!(parts.text("Studio", "~/Code", "90 × 30"), "Studio · ~/Code · 90 × 30");
        assert_eq!(parts.text("", "~/Code", "90 × 30"), "~/Code · 90 × 30");
        assert_eq!(parts, StatusParts::new(NATIVE.iter().map(|&(_, id, name)| item(id, name, true))).unwrap());
        assert_eq!(parts.0.iter().find(|p| p.kind == Helper).unwrap().name.as_static(), Some("Typing helper"));
    }

    #[test]
    fn status_items_follow_the_view_and_skip_missing_values() {
        let parts = StatusParts::new([item("grid", "", true), item("folder", "", false)]).unwrap();
        assert_eq!(parts.text("Studio", "~/Code/Rex/", "90 × 30"), "90 × 30 · Rex");
        assert_eq!(parts.text("Studio", "/", ""), "/");
        assert_eq!(parts.text("Studio", "", "90 × 30"), "90 × 30");
        assert!(!parts.shows(Host));
        assert!(!parts.has_indicators());
        assert!(StatusParts::new([]).unwrap().is_empty());
        assert!(StatusParts::empty().is_empty());
    }

    #[test]
    fn unknown_or_ambiguous_status_items_reject_the_whole_view() {
        assert!(StatusParts::new([item("host", "", true), item("other", "", true)]).is_err());
        assert!(StatusParts::new([item("pool", "Tokens", false), item("pool", "Credit", true)]).is_err());
        assert!(StatusParts::new([item("pool", "Service", true), item("bridge", " Service ", false)]).is_err());
    }

    #[test]
    fn reordered_companions_open_the_window_for_the_focused_host() {
        let parts = StatusParts::new([item("backup", "Cloud", false), item("skill", "", true), item("helper", "", true), item("pool", "", true), item("bridge", "", true)]).unwrap();
        assert!(parts.has_indicators());
        assert_eq!(parts.0[0].name, "Cloud");
        assert!(!parts.detailed(Backup));
        let state = Has { on: false, said: "Off".into() };
        let mut has = HostHas { helper: state.clone(), bridge: None, skill: Some(state.clone()), pool: Some(state.clone()), backup: Some(state) };
        let actions: Vec<_> = parts.0.iter().filter_map(|item| item.indicator("studio", &mut has).map(|(_, action)| action)).collect();
        assert!(matches!(
            actions.as_slice(),
            [WinMsg::BackupOpen(a), WinMsg::AccountOpen(b), WinMsg::HostOpen(c), WinMsg::PoolOpen(d)]
                if [a, b, c, d].into_iter().all(|host| host == "studio")
        ));
    }
}
