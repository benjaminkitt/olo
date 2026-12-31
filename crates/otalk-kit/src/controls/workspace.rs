//! Bind the evaluated OTalk controls to a live workspace. A view owns
//! presentation and commands. Its provider owns identities, terminal
//! contents, connection lifetimes and every request for permission.

use super::{Node, Props};
use olo_rex::{
    CommandBrowser, CommandPage, MenuEntry, MenuRole, PaneControl, StatusParts, TerminalLayout, WorkspaceArea, WorkspaceKey, WorkspaceMenu,
    navigation_rail::{NavigationAction, NavigationItem, NavigationList, Navigator},
    preferences::{Book, Editor, Item, ReportBook, ReportPage, Section},
};

pub(super) struct Description {
    pub layout: TerminalLayout,
    keys: Vec<WorkspaceKey>,
    commands: CommandBrowser,
    preferences: Book,
    report: Option<ReportBook>,
}

fn children<'a>(node: &'a Node, allowed: &[&str]) -> Result<&'a [Node], String> {
    for n in &node.children {
        if !allowed.contains(&n.kind.as_str()) || !n.callbacks.is_empty() || n.flag("away") || n.flag("disabled") {
            return Err(format!("Check {} inside {}. Leave out a choice to hide it.", n.kind, node.kind));
        }
    }
    Ok(&node.children)
}

fn optional<'a>(n: &'a Node, kind: &str) -> Result<Option<&'a Node>, String> {
    let mut found = n.children.iter().filter(|c| c.kind == kind);
    let first = found.next();
    if found.next().is_some() {
        return Err(format!("Use at most one {kind} in {}.", n.kind));
    }
    Ok(first)
}

fn one<'a>(n: &'a Node, kind: &str) -> Result<&'a Node, String> {
    optional(n, kind)?.ok_or_else(|| format!("Add a {kind} to {}.", n.kind))
}

fn text(n: &Node, prop: &str) -> String {
    n.string(prop).to_owned()
}

fn navigator(n: &Node) -> Result<Navigator, String> {
    let mut items = Vec::new();
    for entry in children(n, &["NavigationItem"])? {
        children(entry, &["HostTree", "ActivityList", "NavigationAction"])?;
        let (list, options) = match (optional(entry, "HostTree")?, optional(entry, "ActivityList")?) {
            (Some(tree), None) => (NavigationList::HostTree, tree),
            (None, Some(activity)) => (NavigationList::ActivityList, activity),
            _ => return Err("Give each navigation item one list.".into()),
        };
        let action = optional(entry, "NavigationAction")?.map(|a| NavigationAction::new(a.string("label"), a.string("command")).ok_or("Check the navigation action.")).transpose()?;
        let item = NavigationItem::new(entry.string("label"), entry.string("key"), entry.string("icon"), list, action).ok_or("Check the label and action for each list.")?;
        let rows = options.props.get("preview_rows").map_or(Some(0), |v| v.as_i64());
        let item = rows.and_then(|count| item.with_preview_rows(count)).ok_or("Choose 0 to 6 panes for the preview.")?;
        items.push(item.with_minimap(options.flag("minimap")));
    }
    let mode = match n.string("mode") {
        "" => "restore",
        mode => mode,
    };
    Navigator::new(mode, items).ok_or_else(|| "Check the navigator mode and its list names.".into())
}

pub(super) fn area(n: &Node) -> Result<WorkspaceArea, String> {
    let mut parts = vec![];
    let grid = one(n, "PaneGrid")?;
    let actions = |kind: &str, key: &str, old: &str| -> Result<Vec<String>, String> {
        let mut items = Vec::new();
        for action in n.children.iter().filter(|p| p.kind == kind) {
            children(action, &[])?;
            if grid.props.contains_key(old) {
                return Err(format!("Choose {kind} or PaneGrid.{old}, not both."));
            }
            items.push(text(action, key));
        }
        if let Some(values) = grid.props.get(old).and_then(|v| v.as_array()) {
            items.extend(values.iter().filter_map(|s| s.as_str().map(str::to_owned)));
        }
        Ok(items)
    };
    for c in children(n, &["TabStrip", "Breadcrumbs", "FindBar", "PaneGrid", "PaneHeaderAction", "MinimizedPaneAction"])? {
        if matches!(c.kind.as_str(), "PaneHeaderAction" | "MinimizedPaneAction") {
            continue;
        }
        let on = |p| !c.props.contains_key(p) || c.flag(p);
        parts.push(match c.kind.as_str() {
            "TabStrip" => PaneControl::TabStrip {
                new_tab: on("new_tab"),
                child_tabs: on("child_tabs"),
                icons: on("icons"),
                orientation: match c.string("orientation") {
                    "" => "preference",
                    value => value,
                }
                .to_owned(),
            },
            "Breadcrumbs" => PaneControl::Breadcrumbs,
            "FindBar" => PaneControl::FindBar,
            "PaneGrid" => PaneControl::PaneGrid {
                corner: text(c, "corner"),
                taskbar: actions("MinimizedPaneAction", "action", "taskbar")?,
                actions: actions("PaneHeaderAction", "command", "actions")?,
                empty: match c.string("empty") {
                    "" => "none",
                    value => value,
                }
                .to_owned(),
            },
            _ => unreachable!(),
        });
    }
    let thickness = grid.props.get("cursor_thickness").map(|v| v.as_f64().ok_or("Use a number for cursor thickness.")).transpose()?;
    WorkspaceArea::new(parts)?.with_cursor(thickness, grid.flag("cursor_rounded"), grid.flag("cursor_glide"))
}

fn status(n: &Node) -> Result<StatusParts, String> {
    let entries = children(n, &["StatusItem"])?;
    StatusParts::new(entries.iter().map(|c| (text(c, "kind"), text(c, "name"), !c.props.contains_key("detail") || c.flag("detail"))))
}

fn menu(n: &Node) -> Result<WorkspaceMenu, String> {
    let role = if n.string("id") == "app" { MenuRole::Application } else { MenuRole::Standard };
    let items = children(n, &["CommandItem", "CommandList", "Line"])?
        .iter()
        .map(|c| match c.kind.as_str() {
            "CommandItem" => MenuEntry::Item { label: text(c, "label"), command: text(c, "command") },
            "CommandList" => MenuEntry::List(text(c, "source")),
            _ => MenuEntry::Separator,
        })
        .collect();
    Ok(WorkspaceMenu { title: text(n, "title"), role, items })
}

// The browser receives owned strings, so the kit cannot tell its
// captions from the IDs, filters and search aliases beside them.
fn caption(n: &Node, prop: &str) -> String {
    olo_kit::words::of_text(n.string(prop)).to_string()
}

fn command_page(n: &Node, depth: usize) -> Result<CommandPage, String> {
    if depth > 6 {
        return Err("Use at most six levels of command pages.".into());
    }
    let list = |key: &str| n.props.get(key).and_then(|v| v.as_array()).into_iter().flatten().filter_map(|s| s.as_str().map(str::to_owned)).collect();
    let mut page = CommandPage {
        id: text(n, "id"),
        title: caption(n, "title"),
        groups: list("groups"),
        keywords: list("keywords"),
        hint: caption(n, "hint"),
        empty: caption(n, "empty"),
        query: text(n, "query"),
        ..Default::default()
    };
    for child in children(n, &["CommandPage", "CommandItem"])? {
        if child.kind == "CommandPage" {
            page.children.push(command_page(child, depth + 1)?);
        } else {
            page.commands.push((text(child, "label"), text(child, "command")));
        }
    }
    Ok(page)
}

fn browser(n: &Node) -> Result<CommandBrowser, String> {
    let mut commands = CommandBrowser {
        title: caption(n, "title"),
        palette: caption(n, "palette"),
        hint: caption(n, "hint"),
        command: caption(n, "command"),
        shortcut: caption(n, "shortcut"),
        source: caption(n, "source"),
        arguments: caption(n, "arguments"),
        empty: caption(n, "empty"),
        ..Default::default()
    };
    for c in children(n, &["CommandCategory", "CommandTool", "CommandPage"])? {
        match c.kind.as_str() {
            "CommandPage" => commands.pages.push(command_page(c, 1)?),
            "CommandCategory" => commands.categories.push((caption(c, "label"), text(c, "filter"))),
            _ => commands.tools.push((text(c, "label"), text(c, "action"))),
        }
    }
    commands.validate_pages()?;
    Ok(commands)
}

fn report(n: &Node) -> Result<ReportBook, String> {
    let mut pages = Vec::new();
    for page in children(n, &["ReportPage"])? {
        let mut fields = Vec::new();
        for field in children(page, &["ReportValue"])? {
            children(field, &[])?;
            fields.push((text(field, "source"), text(field, "label")));
        }
        pages.push(ReportPage { title: text(page, "title"), fields });
    }
    ReportBook::new(pages)
}

fn preferences(n: &Node) -> Result<Book, String> {
    let mut sections = vec![];
    for section in children(n, &["PreferenceSection"])? {
        let mut items = vec![];
        for item in children(section, &["PreferenceItem"])? {
            items.push(Item {
                id: text(item, "setting"),
                label: text(item, "label"),
                editor: Editor::try_from(item.string("editor"))?,
                keywords: text(item, "keywords"),
                detail: text(item, "detail"),
            });
        }
        sections.push(Section { id: text(section, "id"), title: text(section, "title"), category: text(section, "category"), items });
    }
    let book = Book { title: text(n, "title"), search: text(n, "search"), sections };
    book.validate()?;
    Ok(book)
}

// No native surface, input field or ambient gesture can be nested in a
// pane. A sheet still needs a click on its own provider-labelled button.
fn pane_child(n: &Node) -> bool {
    if n.props.contains_key("context") || n.props.contains_key("drag") {
        return false;
    }
    match n.kind.as_str() {
        "Button" => n.children.is_empty() && n.callbacks.keys().all(|name| name == "press"),
        "TerminalTool" | "RexSetupTool" | "RexSessionTool" => {
            let sheet = if n.kind == "TerminalTool" { olo_rex::TerminalSheet::named(n.string("sheet")) } else { super::platform::rex_tools::sheet(n) };
            n.children.is_empty()
                && n.callbacks.is_empty()
                && n.string("data").is_empty()
                && sheet.is_some_and(|sheet| {
                    !matches!(
                        sheet,
                        olo_rex::TerminalSheet::QuickApply
                            | olo_rex::TerminalSheet::QuickShortcut
                            | olo_rex::TerminalSheet::Host(..)
                            | olo_rex::TerminalSheet::Setup
                            | olo_rex::TerminalSheet::SessionColors
                    )
                })
        }
        "Icon" => {
            let name = n.string("icon");
            n.children.is_empty() && n.callbacks.is_empty() && !name.is_empty() && !name.contains('/') && !name.contains("..")
        }
        "Text" | "Line" | "Bar" | "Space" => n.children.is_empty() && n.callbacks.is_empty(),
        "Panel" | "Row" | "Column" | "Section" | "Toolbar" | "ActionBar" => n.callbacks.is_empty() && n.children.iter().all(pane_child),
        _ => false,
    }
}

pub(super) fn session_color(n: &Node) -> String {
    if let Some(request) = n.children.iter().find(|c| c.kind == "RexSessionColor") { format!("{}:{}", request.string("session"), request.string("color")) } else { text(n, "session_color") }
}

impl Description {
    pub(super) fn read(n: &Node) -> Result<Self, String> {
        children(n, &["Navigator", "RexVault", "WorkspaceArea", "StatusLine", "AppMenu", "KeyBindings", "CommandBrowser", "PreferenceBook", "ReportBook", "PaneContent", "RexSessionColor"])?;
        if let Some(request) = optional(n, "RexSessionColor")? {
            children(request, &[])?;
            let (key, color) = (request.string("session"), request.string("color"));
            if n.props.contains_key("session_color")
                || key.len() != 32
                || !key.bytes().all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
                || !color.is_empty() && !(color.len() == 7 && color.starts_with('#') && color[1..].bytes().all(|b| b.is_ascii_hexdigit()))
            {
                return Err("Use one session color for the current selection.".into());
            }
        }
        if let Some(content) = optional(n, "PaneContent")? {
            children(content, &["Panel"])?;
            if content.string("slot") != "setup" || !pane_child(one(content, "Panel")?) {
                return Err("Use a display panel with buttons or terminal sheets in the setup pane.".into());
            }
        }
        let mut rail = optional(n, "Navigator")?.map(navigator).transpose()?;
        if let Some(vault) = optional(n, "RexVault")? {
            let layout = super::platform::rex_vault(vault)?;
            if let Some(rail) = &mut rail {
                rail.set_vault(layout);
            }
        }
        let layout = TerminalLayout {
            resume: text(n, "resume"),
            navigator: rail,
            panes: area(one(n, "WorkspaceArea")?)?,
            status: optional(n, "StatusLine")?.map(status).transpose()?,
            menus: n.children.iter().filter(|c| c.kind == "AppMenu").map(menu).collect::<Result<_, _>>()?,
        };
        let keys = children(one(n, "KeyBindings")?, &["KeyBinding"])?
            .iter()
            .map(|c| WorkspaceKey { action: text(c, "action"), keys: text(c, "keys"), mode: text(c, "mode"), args: text(c, "args"), profile: text(c, "profile"), platform: text(c, "platform") })
            .collect();
        let report = optional(n, "ReportBook")?.map(report).transpose()?;
        Ok(Self { layout, keys, report, commands: optional(n, "CommandBrowser")?.map(browser).transpose()?.unwrap_or_default(), preferences: preferences(one(n, "PreferenceBook")?)? })
    }

    pub(super) fn install(self) -> Result<TerminalLayout, String> {
        olo_rex::set_workspace_keys(self.keys)?;
        olo_rex::preferences::install(Ok(self.preferences))?;
        olo_rex::set_command_browser(self.commands);
        ReportBook::install(self.report);
        Ok(self.layout)
    }
}

#[cfg(test)]
mod tests;
