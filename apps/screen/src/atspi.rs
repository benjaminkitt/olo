//! Other programs' widget trees, through AT-SPI (the accessibility bus
//! GTK 3 and 4, Qt and Chrome's own interface speak): for a window whose
//! program isn't built on Olo's kit, its frame's accessibles become a
//! `WindowTree` like a kit app's, so `tree`, `click --name`, `wait` and
//! the rest work on it too. Roles are mapped to AccessKit's names
//! ("push button" is a `Button`), states to the node's flags, and each
//! node's place is its extents relative to the window (`WINDOW`
//! coordinates: on Wayland a program doesn't know where on screen it is).
//! Only what is showing is walked, and at most `MAX_NODES` of it.

use std::collections::HashMap;

use olo_kit::commands::{FieldLabel, UiNode, WindowTree};
use olo_screen_fill_wire::Refusal;
use zbus::{blocking::Connection, zvariant::OwnedObjectPath};

mod focus;
#[cfg(test)]
mod menu_tests;

const ACCESSIBLE: &str = "org.a11y.atspi.Accessible";
const COMPONENT: &str = "org.a11y.atspi.Component";
const TEXT: &str = "org.a11y.atspi.Text";
const VALUE: &str = "org.a11y.atspi.Value";
const MAX_NODES: usize = 3000;
/// How long one question to a program may take.
const CALL_TIMEOUT: std::time::Duration = std::time::Duration::from_millis(1500);
const MAX_DEPTH: usize = 60;

/// AT-SPI's states (`AtspiStateType`) that matter here, by bit.
mod state {
    pub const ACTIVE: u32 = 1;
    pub const CHECKED: u32 = 4;
    pub const EDITABLE: u32 = 7;
    pub const ENABLED: u32 = 8;
    pub const FOCUSED: u32 = 12;
    pub const SELECTABLE: u32 = 22;
    pub const SELECTED: u32 = 23;
    pub const SENSITIVE: u32 = 24;
    pub const SHOWING: u32 = 25;
    pub const VISIBLE: u32 = 30;
    pub const CHECKABLE: u32 = 41;
}

type Ref = (String, OwnedObjectPath);

/// The accessibility bus (`AT_SPI_BUS_ADDRESS`, else its address from
/// `org.a11y.Bus` on the session bus), if there is one.
fn a11y_bus() -> Option<Connection> {
    let address = match std::env::var("AT_SPI_BUS_ADDRESS") {
        Ok(a) if !a.is_empty() => a,
        _ => {
            let session = Connection::session().ok()?;
            let reply = session.call_method(Some("org.a11y.Bus"), "/org/a11y/bus", Some("org.a11y.Bus"), "GetAddress", &()).ok()?;
            reply.body().deserialize().ok()?
        }
    };
    // A program that doesn't answer (busy, or hung) mustn't hold up the
    // whole tree.
    a11y_at(&address)
}

fn a11y_at(address: &str) -> Option<Connection> {
    zbus::blocking::connection::Builder::address(address).ok()?.method_timeout(CALL_TIMEOUT).build().ok()
}

fn call<T: serde::de::DeserializeOwned + zbus::zvariant::Type>(c: &Connection, r: &Ref, iface: &str, method: &str, body: &(impl serde::Serialize + zbus::zvariant::DynamicType)) -> Option<T> {
    let reply = c.call_method(Some(r.0.as_str()), r.1.as_str(), Some(iface), method, body).ok()?;
    reply.body().deserialize().ok()
}

fn property<T: TryFrom<zbus::zvariant::OwnedValue>>(c: &Connection, r: &Ref, iface: &str, name: &str) -> Option<T> {
    let v: zbus::zvariant::OwnedValue = call(c, r, "org.freedesktop.DBus.Properties", "Get", &(iface, name))?;
    T::try_from(v).ok()
}

fn children(c: &Connection, r: &Ref) -> Vec<Ref> {
    call::<Vec<Ref>>(c, r, ACCESSIBLE, "GetChildren", &()).unwrap_or_default()
}

fn has(states: &[u32], bit: u32) -> bool {
    states.get((bit / 32) as usize).is_some_and(|w| w & (1 << (bit % 32)) != 0)
}

/// AT-SPI's role name as AccessKit names it (what agents look for), and
/// whether such a thing takes clicks.
pub fn role(name: &str) -> (String, bool) {
    let (role, clicks) = match name {
        "push button" | "button" => ("Button", true),
        "toggle button" => ("ToggleButton", true),
        "check box" | "check menu item" => ("CheckBox", true),
        "radio button" | "radio menu item" => ("RadioButton", true),
        "entry" | "text" | "text box" => ("TextInput", true),
        "password text" => ("PasswordInput", true),
        "spin button" => ("SpinButton", true),
        "combo box" => ("ComboBox", true),
        "menu item" | "tearoff menu item" => ("MenuItem", true),
        "menu" => ("Menu", true),
        "menu bar" => ("MenuBar", false),
        "page tab" => ("Tab", true),
        "page tab list" => ("TabList", false),
        "link" => ("Link", true),
        "list item" => ("ListItem", true),
        "list" | "list box" => ("List", false),
        "table row" | "tree item" => ("Row", true),
        "table cell" => ("Cell", true),
        "table" | "tree table" | "tree" => ("Table", false),
        "slider" => ("Slider", true),
        "scroll bar" => ("ScrollBar", false),
        "label" | "static" => ("Label", false),
        "heading" => ("Heading", false),
        "image" | "icon" => ("Image", false),
        "document web" | "document frame" | "document text" => ("Document", false),
        "dialog" | "alert" => ("Dialog", false),
        "frame" | "window" => ("Window", false),
        "tool bar" => ("Toolbar", false),
        "progress bar" => ("ProgressIndicator", false),
        "separator" => ("Splitter", false),
        other => return (title_case(other), false),
    };
    (role.to_owned(), clicks)
}

/// "scroll pane" → "ScrollPane".
fn title_case(name: &str) -> String {
    let mut title = String::with_capacity(name.len());
    for word in name.split([' ', '-', '_']) {
        let mut chars = word.chars();
        if let Some(first) = chars.next() {
            title.extend(first.to_uppercase());
            title.push_str(chars.as_str());
        }
    }
    title
}

/// The program `pid`'s windows (its AT-SPI frames, dialogs and windows),
/// each a tree; None if it isn't on the accessibility bus.
pub fn trees(pid: u32) -> Option<Vec<WindowTree>> {
    read_trees(pid, false)
}

pub fn focused_trees(pid: u32) -> Option<Vec<WindowTree>> {
    read_trees(pid, true)
}

fn read_trees(pid: u32, focus_only: bool) -> Option<Vec<WindowTree>> {
    let c = a11y_bus()?;
    Some(frames(&c, pid)?.into_iter().filter_map(|frame| read_frame(&c, &frame, focus_only)).collect())
}

fn read_frame(c: &Connection, frame: &Ref, focus_only: bool) -> Option<WindowTree> {
    let states: Vec<u32> = call(c, frame, ACCESSIBLE, "GetState", &()).unwrap_or_default();
    if !has(&states, state::SHOWING) && !has(&states, state::VISIBLE) {
        return None;
    }
    let mut tree = WindowTree { active: has(&states, state::ACTIVE), ..Default::default() };
    if focus_only {
        focus::read(c, frame, &states, &mut tree.nodes);
    } else {
        walk(c, frame, None, None, 0, &mut tree.nodes);
    }
    let root = tree.nodes.first()?;
    tree.title = root.name.clone().unwrap_or_default();
    tree.width = root.width as u32;
    tree.height = root.height as u32;

    // Some clients measure from outside the window shadow. Use the frame
    // we just read so a moving window cannot give us two different origins.
    // Separate menus already report positions relative to their popup.
    let (x, y) = (root.x, root.y);
    if matches!(root.role.as_str(), "Window" | "Dialog") && tree.width > 0 && tree.height > 0 && x != i32::MIN as f32 && y != i32::MIN as f32 && (x != 0. || y != 0.) {
        for node in &mut tree.nodes {
            node.x -= x;
            node.y -= y;
        }
    }
    Some(tree)
}

fn frames(c: &Connection, pid: u32) -> Option<Vec<Ref>> {
    // The program's own connections to the bus (each AT-SPI program
    // serves its root at the same path), rather than the registry's list
    // of them: the same programs, without asking one more process.
    let bus = |method: &str, arg: &str| c.call_method(Some("org.freedesktop.DBus"), "/org/freedesktop/DBus", Some("org.freedesktop.DBus"), method, &(arg,)).ok();
    let names: Vec<String> = c.call_method(Some("org.freedesktop.DBus"), "/org/freedesktop/DBus", Some("org.freedesktop.DBus"), "ListNames", &()).ok()?.body().deserialize().ok()?;
    let root = OwnedObjectPath::try_from("/org/a11y/atspi/accessible/root").ok()?;
    let apps: Vec<Ref> = names
        .into_iter()
        .filter(|n| n.starts_with(':'))
        .filter(|n| bus("GetConnectionUnixProcessID", n).and_then(|m| m.body().deserialize::<u32>().ok()) == Some(pid))
        .map(|n| (n, root.clone()))
        .collect();
    Some(apps.iter().flat_map(|app| children(c, app)).collect())
}

/// AT-SPI has no surface ID. The caller has already established that
/// this process has one toplevel on the screen. The compositor pins its
/// keyboard focus before this read and checks it again afterwards. Chrome
/// under Wayland does not report ACTIVE on its AT-SPI frame.
pub fn field_labels(address: &str, pid: u32, title: &str) -> Result<Vec<FieldLabel>, Refusal> {
    let c = a11y_at(address).ok_or(Refusal::AccessibilityUnavailable)?;
    let frames = frames(&c, pid).ok_or(Refusal::WindowUnidentified)?;
    let reports = frames
        .iter()
        .map(|frame| {
            let title = property::<String>(&c, frame, ACCESSIBLE, "Name")?;
            let states = call::<Vec<u32>>(&c, frame, ACCESSIBLE, "GetState", &())?;
            Some((title, states))
        })
        .collect::<Option<Vec<_>>>()
        .ok_or(Refusal::FieldReadFailed)?;
    let mut left = MAX_NODES;
    let selected = select_fill_frame(&reports, title, |index| focused_editor_under(&c, &frames[index], 0, &mut left).ok_or(Refusal::FieldReadFailed))?;
    let mut fields = Vec::new();
    field_labels_under(&c, &frames[selected], 0, &mut left, &mut fields).ok_or(Refusal::FieldReadFailed)?;
    Ok(fields)
}

fn select_fill_frame(reports: &[(String, Vec<u32>)], title: &str, mut focused_elsewhere: impl FnMut(usize) -> Result<bool, Refusal>) -> Result<usize, Refusal> {
    let mut matching = reports.iter().enumerate().filter(|(_, (name, states))| name == title && has(states, state::SHOWING));
    let (selected, _) = matching.next().ok_or(Refusal::WindowUnidentified)?;
    if matching.next().is_some() {
        return Err(Refusal::MultipleWindows);
    }
    for index in 0..reports.len() {
        if index != selected && focused_elsewhere(index)? {
            return Err(Refusal::MultipleWindows);
        }
    }
    Ok(selected)
}

fn focused_editor_under(c: &Connection, node: &Ref, depth: usize, left: &mut usize) -> Option<bool> {
    if *left == 0 || depth > MAX_DEPTH {
        return None;
    }
    *left -= 1;
    let states: Vec<u32> = call(c, node, ACCESSIBLE, "GetState", &())?;
    if has(&states, state::EDITABLE) && has(&states, state::FOCUSED) {
        return Some(true);
    }
    for child in call::<Vec<Ref>>(c, node, ACCESSIBLE, "GetChildren", &())? {
        if focused_editor_under(c, &child, depth + 1, left)? {
            return Some(true);
        }
    }
    Some(false)
}

#[test]
fn a_wayland_frame_without_active_matches_unless_another_frame_has_a_focused_editor() {
    let showing = 1 << state::SHOWING;
    let reports = [("Garden sign-in".into(), vec![showing]), ("Other frame".into(), vec![showing])];
    let find = |editable_focus: [bool; 2]| select_fill_frame(&reports, "Garden sign-in", |index| Ok(editable_focus[index]));
    assert_eq!(find([true, false]), Ok(0));
    assert_eq!(find([true, true]), Err(Refusal::MultipleWindows));
}

#[test]
fn a_guarded_fill_requires_one_showing_frame_with_the_window_title() {
    let title = "Garden sign-in";
    let showing = vec![1 << state::SHOWING];
    let find = |reports: &[(String, Vec<u32>)]| select_fill_frame(reports, title, |_| Ok(false));
    let duplicates = [(title.into(), showing.clone()), (title.into(), showing.clone())];
    assert_eq!(find(&duplicates), Err(Refusal::MultipleWindows));

    let hidden_match = [(title.into(), vec![0]), ("Other frame".into(), showing)];
    assert_eq!(find(&hidden_match), Err(Refusal::WindowUnidentified));
}

/// A single labeled-by target on the same AT-SPI connection.
fn label_for<'a>(node: &Ref, relations: &'a [(u32, Vec<Ref>)]) -> Option<&'a Ref> {
    const LABELLED_BY: u32 = 2;
    let mut labels = relations.iter().filter(|(kind, _)| *kind == LABELLED_BY).flat_map(|(_, refs)| refs);
    let label = labels.next()?;
    (labels.next().is_none() && label.0 == node.0).then_some(label)
}

/// GTK 4.22 can omit a menu item's name when its label has the
/// presentation role. The label still exposes its text.
fn menu_label(c: &Connection, item: &Ref) -> Option<String> {
    let relations: Vec<(u32, Vec<Ref>)> = call(c, item, ACCESSIBLE, "GetRelationSet", &())?;
    let label = label_for(item, &relations)?;
    if label == item || !label.0.starts_with(':') {
        return None;
    }
    let kind: String = call(c, label, ACCESSIBLE, "GetRoleName", &())?;
    if !matches!(kind.as_str(), "label" | "presentation") {
        return None;
    }
    let states: Vec<u32> = call(c, label, ACCESSIBLE, "GetState", &())?;
    if !has(&states, state::SHOWING) || has(&states, state::EDITABLE) {
        return None;
    }
    let count: i32 = property(c, label, TEXT, "CharacterCount")?;
    if !(1..=4096).contains(&count) {
        return None;
    }
    let text: String = call(c, label, TEXT, "GetText", &(0i32, count))?;
    (text.chars().take(count as usize + 1).count() == count as usize && !text.trim().is_empty()).then_some(text)
}

/// Chrome can name a field after an SVG's title inside its label. The
/// screen tree uses the label's own text and skips the icon. Only read
/// static text from a wrapping label on the same connection. A failed
/// read stops the probe. A label with only an icon has empty text.
fn wrapping_label(c: &Connection, node: &Ref, left: &mut usize) -> Option<Option<String>> {
    let relations: Vec<(u32, Vec<Ref>)> = call(c, node, ACCESSIBLE, "GetRelationSet", &())?;
    let Some(label) = label_for(node, &relations) else { return Some(None) };
    if call::<String>(c, label, ACCESSIBLE, "GetRoleName", &())? != "label" {
        return Some(None);
    }
    let children: Vec<Ref> = call(c, label, ACCESSIBLE, "GetChildren", &())?;
    if !children.contains(node) {
        return Some(None);
    }
    let mut words = Vec::new();
    for child in children.iter().filter(|child| *child != node) {
        *left = left.checked_sub(1)?;
        if child.0 != node.0 {
            return Some(None);
        }
        match call::<String>(c, child, ACCESSIBLE, "GetRoleName", &())?.as_str() {
            "image" | "icon" => {}
            "static" => words.push(property::<String>(c, child, ACCESSIBLE, "Name")?),
            _ => return Some(None),
        }
    }
    Some(Some(words.join(" ")))
}

/// Chrome reports both a datalist and an explicit ARIA combo box as
/// "combo box". Only the latter has xml-roles=combobox.
fn editor_role(kind: &str, tag: &str, input_type: &str, xml_roles: &str) -> Option<&'static str> {
    match kind {
        "password text" => return Some("PasswordInput"),
        "combo box" if tag == "input" && matches!(input_type, "text" | "email" | "search" | "tel" | "url") => {}
        "entry" | "text" | "text box" => {}
        _ => return None,
    }
    Some(match (tag, xml_roles.split_ascii_whitespace().next(), input_type) {
        ("input", Some("combobox"), _) if kind == "combo box" => "ComboBox",
        ("input" | "textarea", Some("textbox"), _) => "TextInput",
        ("input" | "textarea", Some("searchbox"), _) | ("input", _, "search") => "SearchInput",
        ("textarea", _, _) => "MultilineTextInput",
        _ => "TextInput",
    })
}

fn editor_name<'a>(raw: &'a str, source: &str, placeholder: &'a str, label: Option<&'a str>) -> &'a str {
    let name = label.unwrap_or(raw).trim();
    let placeholder = placeholder.trim();
    if !placeholder.is_empty() && (name.is_empty() || source == "tooltip") { placeholder } else { name }
}

#[test]
fn chrome_fields_match_the_names_and_roles_in_the_screen_tree() {
    let email = "Your work email";
    for (raw, source, label, expected) in [
        ("", "", None, email),
        ("Envelope", "related-element", Some(""), email),
        ("Enter an address", "tooltip", None, email),
        ("Envelope Address", "related-element", Some("Address"), "Address"),
        ("Work", "attribute", None, "Work"),
    ] {
        assert_eq!(editor_name(raw, source, email, label), expected, "{raw:?}");
    }
    for (kind, tag, input_type, aria, expected) in [
        ("combo box", "input", "text", "", Some("TextInput")),
        ("combo box", "input", "email", "", Some("TextInput")),
        ("combo box", "input", "text", "combobox", Some("ComboBox")),
        ("combo box", "input", "search", "", Some("SearchInput")),
        ("entry", "input", "search", "", Some("SearchInput")),
        ("entry", "input", "search", "textbox", Some("TextInput")),
        ("entry", "input", "text", "searchbox", Some("SearchInput")),
        ("entry", "textarea", "", "", Some("MultilineTextInput")),
        ("password text", "input", "password", "", Some("PasswordInput")),
        ("combo box", "input", "number", "", None),
        ("combo box", "input", "password", "", None),
        ("combo box", "other", "text", "", None),
    ] {
        assert_eq!(editor_role(kind, tag, input_type, aria), expected, "{kind} {tag} {input_type} {aria}");
    }
}

fn editor(c: &Connection, node: &Ref, focused: bool, left: &mut usize, fields: &mut Vec<FieldLabel>) -> Option<()> {
    let kind: String = call(c, node, ACCESSIBLE, "GetRoleName", &())?;
    let attrs: HashMap<String, String> = call(c, node, ACCESSIBLE, "GetAttributes", &())?;
    let attr = |key: &str| attrs.get(key).map(String::as_str).unwrap_or_default();
    let tag = attr("tag");
    let Some(role) = editor_role(&kind, tag, attr("text-input-type"), attr("xml-roles")) else { return Some(()) };
    let raw: String = property(c, node, ACCESSIBLE, "Name")?;
    let source = attr("name-from");
    let html = matches!(tag, "input" | "textarea");
    let label = if html && source == "related-element" { wrapping_label(c, node, left)? } else { None };
    let name = if html { editor_name(&raw, source, attr("placeholder"), label.as_deref()) } else { &raw };
    fields.push(FieldLabel { role: role.to_owned(), name: (!name.is_empty()).then(|| name.to_owned()), focused });
    Some(())
}

fn field_labels_under(c: &Connection, node: &Ref, depth: usize, left: &mut usize, fields: &mut Vec<FieldLabel>) -> Option<()> {
    if *left == 0 || depth > MAX_DEPTH {
        return None;
    }
    *left -= 1;
    let states: Vec<u32> = call(c, node, ACCESSIBLE, "GetState", &())?;
    if !has(&states, state::SHOWING) {
        return Some(());
    }
    if has(&states, state::EDITABLE) && has(&states, state::ENABLED) && has(&states, state::SENSITIVE) {
        editor(c, node, has(&states, state::FOCUSED), left, fields)?;
    }
    for child in call::<Vec<Ref>>(c, node, ACCESSIBLE, "GetChildren", &())? {
        field_labels_under(c, &child, depth + 1, left, fields)?;
    }
    Some(())
}

/// `r` and what it holds, as nodes; `parent` the node it goes under, and
/// `named` that node's name (a button's own label says it again).
fn walk(c: &Connection, r: &Ref, parent: Option<u64>, named: Option<&str>, depth: usize, nodes: &mut Vec<UiNode>) {
    if nodes.len() >= MAX_NODES || depth > MAX_DEPTH {
        return;
    }
    let states: Vec<u32> = call(c, r, ACCESSIBLE, "GetState", &()).unwrap_or_default();
    // What isn't on screen, nor anything in it (a hidden page of a stack).
    if depth > 0 && !has(&states, state::SHOWING) {
        return;
    }
    let name;
    let (me, named) = if let Some(mut node) = read_node(c, r, named, depth == 0, &states) {
        let id = nodes.len() as u64 + 1;
        node.id = id;
        node.parent = parent;
        name = node.name.clone();
        nodes.push(node);
        (Some(id), name.as_deref())
    } else {
        (parent, named)
    };
    for child in children(c, r) {
        walk(c, &child, me, named, depth + 1, nodes);
    }
}

/// Full trees and focus replies use identical roles, geometry and
/// value handling, including the mask on password fields.
fn read_node(c: &Connection, r: &Ref, named: Option<&str>, root: bool, states: &[u32]) -> Option<UiNode> {
    let role_name: String = call(c, r, ACCESSIBLE, "GetRoleName", &()).unwrap_or_default();
    let (role, clicks) = role(&role_name);
    let (x, y, w, h): (i32, i32, i32, i32) = call(c, r, COMPONENT, "GetExtents", &(1u32,)).unwrap_or((0, 0, 0, 0));
    let mut name = property::<String>(c, r, ACCESSIBLE, "Name").filter(|n| !n.is_empty());
    if name.is_none()
        && matches!(role_name.as_str(), "menu item" | "menu item radio" | "menu item check box" | "radio menu item" | "check menu item")
        && has(states, state::SHOWING)
        && !has(states, state::EDITABLE)
    {
        name = menu_label(c, r);
    }
    let value = value_of(c, r, &role);
    let checkable = has(states, state::CHECKABLE) || matches!(role.as_str(), "CheckBox" | "RadioButton" | "ToggleButton");
    // Containers say nothing to an agent (their children do), nor does
    // what has no size, nor a label saying its button's name again.
    let container = matches!(role.as_str(), "Panel" | "Filler" | "Unknown" | "Section" | "Grouping" | "ScrollPane" | "Viewport" | "Generic");
    let repeat = role == "Label" && name.is_some() && name.as_deref() == named;
    let keep = root || ((name.is_some() || value.is_some() || clicks || !container) && w > 0 && h > 0 && !repeat);
    keep.then_some(UiNode {
        role,
        name,
        value,
        x: x as f32,
        y: y as f32,
        width: w.max(0) as f32,
        height: h.max(0) as f32,
        enabled: has(states, state::ENABLED) || has(states, state::SENSITIVE),
        clickable: clicks,
        focused: has(states, state::FOCUSED),
        checked: checkable.then(|| has(states, state::CHECKED)),
        selected: has(states, state::SELECTABLE).then(|| has(states, state::SELECTED)),
        ..Default::default()
    })
}

/// A field's text, a slider's or spin button's number.
fn value_of(c: &Connection, r: &Ref, role: &str) -> Option<String> {
    match role {
        "TextInput" | "PasswordInput" | "SpinButton" | "ComboBox" | "Document" => {
            let n: i32 = property(c, r, TEXT, "CharacterCount")?;
            if role == "PasswordInput" {
                return Some("•".repeat(n.max(0) as usize));
            }
            let text: String = call(c, r, TEXT, "GetText", &(0i32, n.min(4096)))?;
            Some(text)
        }
        "Slider" | "ProgressIndicator" => property::<f64>(c, r, VALUE, "CurrentValue").map(|v| format!("{v}")),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `OLO_ATSPI_PID=… cargo test -p olo-screen atspi -- --ignored
    /// --nocapture`: what a running program's tree is.
    #[test]
    #[ignore]
    fn live() {
        let pid: u32 = std::env::var("OLO_ATSPI_PID").expect("OLO_ATSPI_PID").parse().unwrap();
        let t = std::time::Instant::now();
        let trees = trees(pid);
        eprintln!("{:?} in {:?}", trees.as_ref().map(|t| t.iter().map(|w| (w.title.clone(), w.nodes.len())).collect::<Vec<_>>()), t.elapsed());
        for n in trees.iter().flatten().flat_map(|t| t.nodes.iter().take(12)) {
            eprintln!("  {} {:?} at {},{} {}x{}", n.role, n.name, n.x, n.y, n.width, n.height);
        }
    }

    #[test]
    fn roles_as_accesskit_names_them() {
        assert_eq!(role("push button"), ("Button".into(), true));
        assert_eq!(role("check box"), ("CheckBox".into(), true));
        assert_eq!(role("label"), ("Label".into(), false));
        assert_eq!(role("scroll pane"), ("ScrollPane".into(), false));
        assert_eq!(role("étiquette spéciale"), ("ÉtiquetteSpéciale".into(), false));
        assert!(has(&[1 << 25, 0], state::SHOWING) && has(&[0, 1 << 9], state::CHECKABLE) && !has(&[0], state::CHECKABLE));
    }
}
