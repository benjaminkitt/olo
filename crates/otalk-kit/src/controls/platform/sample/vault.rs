//! An example of the list, with the controls the proposal puts above
//! and below it. No vault handle, approval or field value enters a preview.

use super::*;
use olo_rex::vault_controls::Page;

pub(super) fn pages(n: &Node) -> Vec<Page> {
    if !matches!(n.kind.as_str(), "RexVault" | "VaultModel") {
        return Vec::new();
    }
    let Some(nav) = n.children.iter().take(16).find(|c| c.kind == "VaultNavigation" && visible(c)) else { return Vec::new() };
    let mut pages = Vec::new();
    for value in nav.props.get("pages").and_then(Value::as_array).into_iter().flatten().take(4) {
        if let Some(page) = value.as_str().and_then(Page::named)
            && (n.kind == "RexVault" || matches!(page, Page::Entries | Page::History))
            && !pages.contains(&page)
        {
            pages.push(page);
        }
    }
    pages
}

pub(super) fn navigation(key: &str, pages: Vec<Page>, selected: usize, content: Element, dialog: Option<Element>, cx: &mut Cx<Window>) -> Element {
    use olo_kit::widgets::{MenuField, TabView};

    let titles = pages.into_iter().map(|page| olo_kit::SharedString::from(page.title())).collect::<Vec<_>>();
    let tabs = TabView::new("sample-vault", titles.clone(), selected).enabled(false);
    let needed = tabs.whole_width();
    // Measure the whole example, including the separate Share Secrets sample.
    let room = cx.keyed_view_state(format!("sample-vault-{key}"), |cx| std::cell::Cell::new(cx.viewport_size()));
    let needs_menu = move |width: Pixels, height: Pixels| !Page::tabs_fit(f32::from(width), f32::from(height), needed);
    let compact = needs_menu(room.get().width, room.get().height);
    let with_dialog = dialog.is_some();
    let page = if compact {
        let menu = MenuField::new("sample-vault-pages", titles, selected).name("Tabs").enabled(false).into_element().agent_clickable(false);
        let column = div().flex().flex_col().gap(px(m::TIGHT)).child(menu).child(content);
        if with_dialog { column.px(px(m::SPACING)).pt(px(m::STACK)) } else { column.p(px(m::SPACING)) }
    } else if with_dialog {
        // The list fills the page inside the tab frame. Keep space for
        // both sample entries when the separate dialog needs two lines.
        let mut views = (0..titles.len()).map(|_| div()).collect::<Vec<_>>();
        views[selected] = content.mx(px(m::SPACING)).my(px(m::TIGHT));
        tabs.pages(views).fill_page(selected).into_element()
    } else {
        tabs.child(content).into_element()
    };
    let page = page.min_w_0().min_h_0().flex_1();
    let example = if let Some(dialog) = dialog { div().flex().flex_col().flex_1().min_h_0().min_w_0().child(page).child(dialog) } else { page };
    example.on_bounds_changed(cx.listener(move |_, bounds: &Rect, cx| {
        let available = bounds.size;
        if available.width > px(0.) && available.height > px(0.) {
            room.set(available);
            if needs_menu(available.width, available.height) != compact {
                cx.invalidate();
            }
        }
    }))
}

pub(super) fn workspace(n: &Node) -> Piece {
    let direct = |kind: &str| n.children.iter().take(32).find(|child| child.kind == kind && visible(child));
    let Some(nav) = direct("Navigator") else { return Piece::Art(Scene::Console) };
    let body = Piece::Art(Scene::Console);
    if n.string("navigation") == "focus" {
        return body;
    }
    let mut rows = vec![];
    let link = direct("RexVault").and_then(|v| v.children.iter().find(|c| c.kind == "VaultLink" && visible(c)));
    let vault_button = || Mark::NavigationAction(tr("Secrets Vault").into());
    if link.is_some_and(|c| c.string("position") == "top") {
        rows.push(Detail::Row(vec![vault_button()]));
    }
    for item in nav.children.iter().filter(|c| c.kind == "NavigationItem" && visible(c)).take(2) {
        let caption = item.string("label");
        if otalk_lang::library::valid_context_label(caption) {
            rows.push(Detail::Caption(caption.to_owned()));
        }
    }
    let mut footer = Vec::new();
    if n.string("navigation") != "activity"
        && let Some(sessions) = nav.children.iter().find(|item| item.kind == "NavigationItem" && visible(item) && item.string("key") == "sessions")
        && let Some(action) = sessions.children.iter().find(|c| c.kind == "NavigationAction" && visible(c) && c.string("command") == "app.add_host")
    {
        let label = action.string("label");
        if otalk_lang::library::valid_context_label(label) {
            let label = if label == "Add Host…" { tr("Add Host…").into() } else { olo_kit::SharedString::new(label) };
            footer.push(Mark::NavigationAction(label));
        }
    }
    if link.is_some_and(|c| c.string("position") != "top") {
        footer.push(vault_button());
    }
    if !footer.is_empty() {
        rows.push(Detail::Footer(footer));
    }
    if rows.is_empty() {
        return body;
    }
    let sidebar = if link.is_some() { Piece::RexNavigator(rows) } else { Piece::Panel(rows, 416) };
    Piece::Stack(true, vec![sidebar, body])
}

fn action(n: &Node) -> Option<&'static str> {
    if n.kind != "VaultAction" || !visible(n) {
        return None;
    }
    Some(tr(match n.string("action") {
        "new" => "New Secret…",
        "passwords" => "Add from Passwords…",
        "edit" => "Edit…",
        "delete" => "Delete…",
        "share" => "Share…",
        "access" => "Access…",
        "revoke" => "Revoke…",
        "sync" => "Sync Now",
        "hosts" => "Host Sync",
        "history" => "History",
        "select-all" => "Select All",
        "select-none" => "Select None",
        "invert" => "Invert Selection",
        _ => return None,
    }))
}

fn lifetimes(n: &Node) -> Vec<String> {
    use olo_rex::vault_controls::lifetime;

    let mut options = Vec::new();
    for value in n.props.get("minutes").and_then(Value::as_array).into_iter().flatten().take(8) {
        if let Some(minutes) = value.as_u64().filter(|m| (1..=525600).contains(m)) {
            options.push(lifetime(Some(minutes)));
        }
    }
    if n.flag("custom") {
        options.push(tr("Custom…").into());
    }
    if n.flag("always") {
        options.push(lifetime(None));
    }
    options
}

// The review and the picture use the same public command captions and
// duration presets. The app cannot supply an entry name or a grant here.
pub(crate) fn choices(n: &Node) -> Vec<(&'static str, Vec<String>)> {
    let children = || n.children.iter().take(16).filter(|c| visible(c));
    let tools = children().find(|c| c.kind == "VaultTools");
    let commands = tools.into_iter().flat_map(|t| t.children.iter().take(16)).filter_map(action).map(str::to_owned).collect();
    let times = durations(n);
    // The review compares rows by position and omits empty rows when
    // displaying them. Keep the slot when a revision adds or removes tabs.
    let tabs = pages(n).into_iter().map(|page| tr(page.title()).to_owned()).collect();
    vec![(tr("Buttons"), commands), (tr("Share For"), times), (tr("Tabs"), tabs)]
}

fn durations(n: &Node) -> Vec<String> {
    if n.kind != "RexVault" {
        return Vec::new();
    }
    let children = || n.children.iter().take(16).filter(|c| visible(c));
    let share = children().find(|c| c.kind == "VaultTools").is_some_and(|t| t.children.iter().take(16).any(|c| c.kind == "VaultAction" && visible(c) && c.string("action") == "share"));
    if share { children().find(|c| c.kind == "VaultLifetime").map(lifetimes).unwrap_or_default() } else { Vec::new() }
}

// The lifetime menu belongs to Share Secrets. Show its choices in a
// separate example outside Entries, with one inert label per option.
pub(super) fn sharing_example(n: &Node) -> Option<Element> {
    let times = durations(n);
    if times.is_empty() {
        return None;
    }
    let caption = |value: String, bold: bool| {
        let label = olo_kit::SharedString::new(value);
        StringView::new(label.clone()).small(true).height(m::LABEL_ROW).bold(bold).unlabelled().into_element().agent("Label", label).disabled(true).unfaded().agent_clickable(false)
    };
    let title = tr("Share Secrets");
    Some(
        div()
            .flex()
            .flex_row()
            .flex_wrap()
            .flex_shrink_0()
            .gap_x(px(m::TIGHT))
            .mx(px(m::SPACING))
            .mt(px(m::TIGHT))
            .mb(px(m::SPACING))
            .agent("Image", title)
            .agent_value(tr("Example"))
            .agent_clickable(false)
            .child(caption(title.into(), true).mr(px(m::TIGHT)))
            .child(caption(tr("Share For").into(), false))
            .children(times.into_iter().map(|value| caption(value, false))),
    )
}

pub(super) fn example(n: &Node) -> Piece {
    let rex = n.kind == "RexVault";
    let pages = pages(n);
    let children = || n.children.iter().take(16).filter(|c| visible(c));
    use olo_rex::vault_controls::VaultSection;
    let mut sections = VaultSection::order(children().map(|part| part.kind.as_str()));
    // A vault without VaultTools still has the host's entry commands.
    if !sections.contains(&VaultSection::Tools) {
        sections.insert(usize::from(sections.first() == Some(&VaultSection::Search)), VaultSection::Tools);
    }
    let mut rows = Vec::new();
    for section in sections {
        match section {
            VaultSection::Search if !rex && rows.is_empty() && pages.is_empty() => rows.push(Piece::Strip(vec![Mark::Field(tr("Search").into())])),
            VaultSection::Search => {
                let hint = if pages.is_empty() { tr("Search") } else { tr("Search entries") };
                rows.push(Piece::Strip(vec![Mark::Entry(hint.into())]));
            }
            VaultSection::Tools => {
                let tools = children().find(|c| c.kind == "VaultTools");
                let actions = tools.into_iter().flat_map(|t| t.children.iter().take(16)).filter(|a| a.kind == "VaultAction" && visible(a));
                let menu = ["select-all", "select-none", "invert"].iter().any(|command| !actions.clone().any(|a| a.string("action") == *command));
                let mut labels: Vec<_> = actions
                    .filter(|a| match a.string("action") {
                        "sync" | "hosts" => !pages.contains(&Page::Hosts),
                        "history" => !pages.contains(&Page::History),
                        _ => true,
                    })
                    .filter_map(action)
                    .collect();
                labels.push(tr("Review Access…"));
                rows.push(Piece::Toolbar { labels, menu });
            }
            VaultSection::Entries => {
                let source = children().any(|c| c.kind == "VaultEntries" && c.flag("source"));
                rows.push(Piece::Art(Scene::Vault { source, rex }));
            }
            VaultSection::Status => rows.push(Piece::Options(vec![Mark::Text(olo_kit::words::count(2, "{n} entry", "{n} entries"))])),
        }
    }
    Piece::Stack(false, rows)
}

pub(super) fn entries(g: &mut Painter, b: Rect, p: &Palette, source: bool, rex: bool) {
    let first = olo_kit::tr!("Untitled {}", 1);
    let second = olo_kit::tr!("Untitled {}", 2);
    let mut cells: [Vec<&str>; 3] = [vec![tr("Name")], vec![&first], vec![&second]];
    let mut column = |names: [&'static str; 3]| {
        let width = (cells[0].len() + 1) as f32 * (measure(tr("Passwords")) + 2. * m::SPACING);
        if f32::from(b.size.width) >= width {
            for (row, name) in cells.iter_mut().zip(names) {
                row.push(name);
            }
        }
    };
    if rex {
        column([tr("Access"), tr("Not shared"), tr("One session")]);
    }
    if source {
        column([tr("Source"), tr("Custom"), tr("Passwords")]);
    }
    // Keep the second sample entry in a short tab without shrinking the type.
    let pitch = if b.size.height < px(3. * m::LIST_ROW) { m::LABEL_ROW } else { m::LIST_ROW };
    rows(g, b, p, &cells.each_ref().map(|r| r.as_slice()), GridColumns::List, pitch);
}
