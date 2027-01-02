//! Changing a layer starts with a plan against the current revision.
//! Check puts the chosen edit in the draft. Only Apply publishes it.

use super::{Author, Kind, items};
use olo_kit::{
    Child, Cx, Element, IntoElement as _, Menu, ParentElement as _, Styled as _, div, metrics as m, px, tr,
    widgets::{Button, MenuField, TextControl, TextField, TextFieldEvent, button_width, text_field},
};
use otalk_tools::{Edit, Operation};
use serde_json::Value;
use std::{collections::BTreeMap, path::Path};

// The normal window holds the app lease. Give the person the command
// for this profile to run after closing it, including paths with spaces.
pub(super) fn safe_start(program: &Path, profile: &Path, app: &str) -> Option<String> {
    let quote = |s: &str| (!s.contains(char::is_control)).then(|| format!("'{}'", s.replace('\'', "'\\''")));
    Some(format!("{} --profile {} open {} --safe", quote(program.to_str()?)?, quote(profile.to_str()?)?, quote(app)?))
}

#[derive(Copy, Clone, PartialEq)]
enum Naming {
    Rename,
    Duplicate,
}

pub(super) struct Manager {
    field: Child<TextField>,
    naming: Option<Naming>,
    pub(super) proposal: Option<Edit>,
    pub(super) blocked: bool,
    pub(super) details: bool,
    pub(super) overview: Option<String>,
    names: BTreeMap<String, String>,
}

impl Manager {
    pub(super) fn new(cx: &mut Cx<Author>) -> Self {
        let field = text_field(cx, |f| f.name("Layer name").keeps_enter());
        cx.subscribe(&field, |a: &mut Author, event: &TextFieldEvent, cx| {
            if matches!(event, TextFieldEvent::Entered) {
                a.layer_operation("review-name", cx);
            }
        });
        Self { field, naming: None, proposal: None, blocked: false, details: false, overview: None, names: BTreeMap::new() }
    }

    pub(super) fn reset(&mut self) {
        self.naming = None;
        self.proposal = None;
        self.blocked = false;
        self.overview = None;
        self.details = false;
    }

    pub(super) fn load(&mut self, layers: &Value) {
        let mut counts = BTreeMap::new();
        for name in items(layers).filter_map(|item| item["name"].as_str()) {
            *counts.entry(name).or_insert(0) += 1;
        }
        self.names = items(layers)
            .filter_map(|item| {
                let id = item["id"].as_str()?;
                let name = item["name"].as_str()?;
                let label = if counts[name] > 1 { format!("{name} ({id})") } else { name.to_owned() };
                Some((id.to_owned(), label))
            })
            .collect();
    }

    pub(super) fn label<'a>(&'a self, id: &'a str) -> &'a str {
        self.names.get(id).map_or(id, String::as_str)
    }

    pub(super) fn naming(&self) -> bool {
        self.naming.is_some()
    }

    pub(super) fn name_row(&self, cx: &mut Cx<Author>) -> Element {
        TextControl::new(cx, &self.field).label("Name").divider(TextControl::label_room("Name")).into_element()
    }

    pub(super) fn can_check(&self) -> bool {
        !self.blocked && !self.naming()
    }

    pub(super) fn pending(&self) -> bool {
        self.naming() || self.proposal.is_some()
    }

    pub(super) fn field_command(&self, command: &str, cx: &mut Cx<Author>) -> bool {
        self.field.update(cx, |f, cx| {
            match command {
                "undo" => f.undo_step(cx),
                "redo" => f.redo_step(cx),
                "select-all" => f.select_all_text(cx),
                "cut" if !f.selection().is_empty() => {
                    f.copy_to_clipboard();
                    f.insert("", cx);
                }
                "copy" => f.copy_to_clipboard(),
                "paste" => f.paste_from_clipboard(cx),
                _ => return false,
            }
            true
        })
    }

    pub(super) fn field(&self) -> &Child<TextField> {
        &self.field
    }
}

impl Author {
    pub(super) fn details_action(&self, room: f32, cx: &Cx<Self>) -> Button {
        let mut labels = ["Show Details", "Hide Details"];
        if labels.iter().any(|label| button_width(label, false) > room) {
            labels = ["Details", "Hide"];
        }
        let width = button_width(labels[0], false).max(button_width(labels[1], false));
        Button::new(labels[usize::from(self.manager.details)]).id("layer-details").min_width(width).enabled(self.request.is_none()).on_click(cx.msg_with(|_| super::Msg::LayerDetails))
    }

    // Keep the layer name readable before offering extra commands in
    // this row. The Layer menu always has the complete set of actions.
    pub(super) fn layer_picker(&self, menu: MenuField, mut room: f32, cx: &Cx<Self>) -> Element {
        let selected = self.layers.get(self.choose[2]);
        let mut actions = Vec::new();
        if let Some(id) = selected {
            let label = if self.disabled(id) { "Enable" } else { "Disable" };
            let toggle = Button::new(label).enabled(self.can_change_layer()).on_click(cx.msg_with(|_| super::Msg::Command("toggle")));
            room -= toggle.natural_width() + m::TIGHT;
            actions.push(toggle);
        }
        let choice = menu.natural_width();
        let details = self.details_action(room - choice - m::TIGHT, cx);
        if choice + details.natural_width() + m::TIGHT <= room {
            room -= details.natural_width() + m::TIGHT;
            actions.push(details);
        }
        if selected.is_some() {
            let show = Button::new("Show Source").enabled(self.can_show_layer()).on_click(cx.msg_with(|_| super::Msg::Command("show-source")));
            if room >= choice + show.natural_width() + m::TIGHT {
                room -= show.natural_width() + m::TIGHT;
                actions.push(show);
            }
            let movement = button_width("Earlier", false) + button_width("Later", false) + 2. * m::TIGHT;
            if self.layers.len() > 1 && room >= choice + movement {
                room -= movement;
                actions.push(Button::new("Earlier").enabled(self.can_change_layer() && self.choose[2] > 0).on_click(cx.msg_with(|_| super::Msg::Command("earlier"))));
                actions.push(Button::new("Later").enabled(self.can_change_layer() && self.choose[2] + 1 < self.layers.len()).on_click(cx.msg_with(|_| super::Msg::Command("later"))));
            }
        }
        div().flex().items_center().gap(px(m::TIGHT)).child(menu.width(room)).children(actions).into_element()
    }

    pub(super) fn can_change_layer(&self) -> bool {
        !self.dirty() && self.can_show_layer()
    }

    fn can_show_layer(&self) -> bool {
        self.request.is_none() && !self.manager.pending() && !self.changes.active() && self.choose[2] < self.layers.len()
    }

    pub(super) fn layer_menu(&self) -> Menu {
        let i = self.choose[2];
        let ready = self.can_change_layer() && self.tab == 2;
        let toggle = if self.layers.get(i).is_some_and(|id| self.disabled(id)) { "Enable Layer" } else { "Disable Layer" };
        let idle = self.request.is_none() && !self.manager.pending() && !self.changes.active();
        let menu = Menu::new("Layer")
            .item(if self.manager.details { "Hide Details" } else { "Show Details" }, "layer-details")
            .enabled(idle && self.tab == 2)
            .item("Copy Safe Start Command", "copy-safe-start")
            .enabled(self.safe_start.is_some() && idle);
        if self.layers.is_empty() {
            return menu;
        }
        menu.separator()
            .item("Show Source", "show-source")
            .enabled(self.tab == 2 && self.can_show_layer())
            .item(toggle, "toggle")
            .enabled(ready)
            .item("Move Earlier", "earlier")
            .enabled(ready && i > 0)
            .item("Move Later", "later")
            .enabled(ready && i + 1 < self.layers.len())
            .separator()
            .item("Rename Layer…", "rename-layer")
            .enabled(ready)
            .item("Duplicate Layer…", "duplicate-layer")
            .enabled(ready)
            .item("Remove Layer…", "remove-layer")
            .enabled(ready)
    }

    pub(super) fn layer_operation(&mut self, command: &str, cx: &mut Cx<Self>) -> bool {
        if self.request.is_some() {
            return false;
        }
        if command == "cancel-layer" && self.manager.pending() {
            self.manager.reset();
            self.tab = 2;
            self.status = "Installed source".into();
            self.results.clear();
            self.refresh(cx);
            return true;
        }
        if self.tab != 2 || !(self.can_change_layer() || command == "review-name" && self.manager.naming()) {
            return false;
        }
        let at = self.choose[2];
        let Some(layer) = self.layers.get(at).cloned() else { return false };
        let edit = match command {
            "rename-layer" | "duplicate-layer" => {
                let title = self.info["layers"][at]["name"].as_str().unwrap_or(&layer);
                let (naming, text, status) =
                    if command == "rename-layer" { (Naming::Rename, title.to_owned(), "Rename Layer") } else { (Naming::Duplicate, format!("{title} copy"), "Duplicate Layer") };
                self.manager.naming = Some(naming);
                self.manager.field.update(cx, |field, cx| {
                    field.set_text(text, cx);
                    field.select_all_text(cx);
                });
                self.manager.field.focus(cx);
                self.status = status.into();
                cx.invalidate();
                return true;
            }
            "review-name" => {
                let name = self.manager.field.read(cx).text().trim().to_owned();
                if name.is_empty() {
                    self.status = "Enter a layer name.".into();
                    self.manager.field.focus(cx);
                    cx.invalidate();
                    return true;
                }
                if self.manager.naming == Some(Naming::Duplicate) {
                    let mut random = [0; 8];
                    if getrandom::fill(&mut random).is_err() {
                        self.status = "Couldn’t create a layer ID. Try again.".into();
                        cx.invalidate();
                        return true;
                    }
                    let id = format!("copy-{:016x}", u64::from_be_bytes(random));
                    Edit::Duplicate { layer, id, name }
                } else {
                    Edit::Rename { layer, name }
                }
            }
            "earlier" | "later" => {
                let to = if command == "earlier" { at.saturating_sub(1) } else { (at + 1).min(self.layers.len() - 1) };
                if at == to {
                    return false;
                }
                let mut layers = self.layers.clone();
                layers.swap(at, to);
                Edit::Reorder { layers }
            }
            "toggle" => Edit::Toggle { enabled: self.disabled(&layer), layer },
            "remove-layer" => Edit::Remove { layer },
            _ => return false,
        };
        self.manager.naming = None;
        self.manager.proposal = Some(edit.clone());
        self.valid = false;
        self.failed.clear();
        self.jump = None;
        self.ask(Operation::PlanLayer { edit }, Kind::Plan, cx);
        true
    }

    pub(super) fn toggle_overview(&self, edit: &Edit, plan: &Value) -> Option<String> {
        let Edit::Toggle { layer, enabled } = edit else { return None };
        if ["added_access", "removed_access", "conflicts"].iter().any(|&key| items(&plan[key]).next().is_some()) {
            return None;
        }
        let name = self.manager.label(layer);
        let action = if *enabled { tr!("Enable “{}”", name) } else { tr!("Disable “{}”", name) };
        let active = |key: &str| {
            let labels = items(&plan[key]).filter_map(Value::as_str).map(|id| self.manager.label(id)).collect::<Vec<_>>();
            if labels.is_empty() { tr!("None").to_owned() } else { labels.join(", ") }
        };
        let mut lines = vec![action, String::new(), format!("{}    {}", tr!("Current"), active("before")), format!("{}    {}", tr!("Proposed"), active("after"))];
        for line in items(&self.info["layer_descriptions"][layer]).filter_map(Value::as_str) {
            lines.push(format!("\n{line}"));
        }
        Some(lines.join("\n"))
    }

    pub(super) fn older_layer(&self) -> Option<(&str, u64, u64, u64)> {
        let Edit::Toggle { layer, enabled: true } = self.manager.proposal.as_ref()? else { return None };
        if !self.manager.blocked || !self.disabled(layer) {
            return None;
        }
        let range = &items(&self.info["layers"]).find(|item| item["id"] == *layer)?["base"];
        let version = self.info["manifest"]["version"].as_u64()?;
        let last = range[1].as_u64()?;
        (last < version).then_some((layer, range[0].as_u64()?, last, version))
    }

    pub(super) fn planned(&mut self, plan: &Value) {
        let Some(edit) = &self.manager.proposal else { return };
        let summary = match edit {
            Edit::Toggle { layer, enabled: true } => format!("Enable “{layer}”"),
            Edit::Toggle { layer, enabled: false } => format!("Disable “{layer}”"),
            Edit::Remove { layer } => format!("Remove “{layer}”"),
            Edit::Reorder { .. } => "Change the layer order".into(),
            Edit::Rename { layer, name } => format!("Rename “{layer}” to “{name}”"),
            Edit::Duplicate { layer, name, .. } => format!("Duplicate “{layer}” as “{name}”. The copy starts disabled."),
            _ => return,
        };
        self.manager.blocked = items(&plan["conflicts"]).next().is_some();
        self.manager.overview = self.toggle_overview(edit, plan);
        self.manager.details = false;
        self.status = if let Some((id, first, last, version)) = self.older_layer() {
            let name = self.manager.label(id);
            let explanation = if first == last {
                tr!("“{}” was written for version {}. Ask Claude Code to check it with version {}.", name, last, version)
            } else {
                tr!("“{}” was written for versions {} through {}. Ask Claude Code to check it with version {}.", name, first, last, version)
            };
            self.manager.overview = Some(format!("{explanation}\n\n{}", self.layer()));
            "Choose how to handle the older layer."
        } else if self.manager.blocked {
            "Resolve the conflicts first."
        } else {
            "Choose Check to test this change."
        }
        .into();
        self.results = format!("{summary}\n\n{}", describe(plan));
        self.tab = 3;
    }
}

pub(super) fn describe(plan: &Value) -> String {
    let mut lines = vec![];
    for conflict in items(&plan["conflicts"]) {
        let id = conflict["target"].as_str().unwrap_or_default();
        let reason = conflict["reason"].as_str().unwrap_or("Review this conflict.");
        lines.push(if id.is_empty() { reason.into() } else { format!("{id}  ·  {reason}") });
    }
    for (key, label) in [
        ("dependents", "Dependent layers"),
        ("added_access", "Requests access"),
        ("removed_access", "No longer needs access"),
        ("old_order", "Current order"),
        ("new_order", "Proposed order"),
        ("before", "Enabled now"),
        ("after", "Enabled after this change"),
        ("disabled", "Disabled"),
    ] {
        if (key == "new_order" && plan["old_order"] == plan[key]) || (key == "after" && plan["before"] == plan[key]) {
            continue;
        }
        let values = items(&plan[key]).filter_map(Value::as_str).collect::<Vec<_>>();
        if !values.is_empty() {
            lines.push(format!("{label}  ·  {}", values.join(", ")));
        }
    }
    lines.join("\n")
}

#[cfg(test)]
mod tests {
    use super::super::{Author, open};
    use olo_kit::{
        View as _,
        lint::{self, Lint},
    };
    use otalk_package::{Layer, Package, Proof, Registry};

    #[test]
    fn a_safe_start_uses_the_exact_program_and_profile_as_two_arguments() {
        use std::{ffi::OsStr, os::unix::ffi::OsStrExt, path::Path};
        let command = |profile: &Path| super::safe_start(Path::new("/local apps/otalk"), profile, "hours");
        assert_eq!(command(Path::new("/data/Rae's $HOME")).as_deref(), Some(r#"'/local apps/otalk' --profile '/data/Rae'\''s $HOME' open 'hours' --safe"#));
        assert!(command(Path::new("/data/\n")).is_none());
        assert!(command(Path::new(OsStr::from_bytes(b"/data/\xff"))).is_none());
    }

    #[test]
    fn disabling_a_prerequisite_explains_its_dependents_before_writing_any_edit() -> anyhow::Result<()> {
        let _lint = Lint::new();
        let root = tempfile::tempdir()?;
        let registry = Registry::new(root.path());
        let mut draft = registry.propose(Package::create("counter", "Counter", "workshop")?)?;
        for (id, requires) in [("summary", vec![]), ("details", vec!["summary"])] {
            let header = serde_json::json!({"app":"counter","id":id,"origin":"local","version":1,"host":[1,1],"base":[1,1],"name":id,"requires":requires});
            draft.put(Layer::parse(&format!("// @layer {header}\n// @after buttons\nText(\"{id}\")\n"))?)?;
        }
        let receipt = registry.activate(&draft, "test", |effective| Ok(Proof::new(&effective.compile(&[])?)))?;
        let window = open(root.path(), "counter", "Counter", "otalk-layers", None, None);
        let wait = || lint::until_drawn(&window, "a layer plan", |a, _| a.request.is_none());
        let command = |name: &'static str| lint::drawn(&window, move |cx| cx.update_main_view(|a: &mut Author, cx| a.command(name, cx)).unwrap());
        wait();
        assert!(command("toggle"));
        wait();
        let (blocked, dirty, results) = lint::drawn(&window, |cx| cx.update_main_view(|a: &mut Author, _| (a.manager.blocked, a.dirty(), a.results.clone())).unwrap());
        assert!(blocked && !dirty, "{results}");
        assert!(results.contains("details"), "{results}");
        assert!(!command("check"));
        assert!(!command("apply"));
        assert!(command("cancel-layer"));
        assert_eq!(registry.status("counter")?.revision, receipt.revision);
        window.close();
        Ok(())
    }
}
