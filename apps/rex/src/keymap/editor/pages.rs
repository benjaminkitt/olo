//! Each approved palette describes a tree. The browser keeps its own
//! search text and positions and never sends a command or its arguments
//! to the program that supplied the page titles.
use super::*;

mod live;

#[derive(Clone, Copy)]
pub(super) struct Link<'a> {
    pub title: &'a String,
    pub hint: &'a String,
    pub source: &'static str,
    pub current: bool,
}

#[cfg(test)]
#[path = "pages_tests.rs"]
mod tests;

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CommandPage {
    pub id: String,
    pub title: String,
    pub groups: Vec<String>,
    pub keywords: Vec<String>,
    pub hint: String,
    pub empty: String,
    pub query: String,
    pub commands: Vec<(String, String)>,
    pub children: Vec<Self>,
}

impl CommandBrowser {
    pub fn validate_pages(&self) -> Result<(), String> {
        fn visit<'a>(pages: &'a [CommandPage], ids: &mut HashSet<&'a str>, depth: usize) -> Result<(), String> {
            let valid = |s: &str| s.len() <= 256 && !s.chars().any(char::is_control);
            for page in pages {
                if depth > 6 || ids.len() >= 64 {
                    return Err("Use at most 64 command pages and six levels.".into());
                }
                if page.id.trim().is_empty() || !ids.insert(page.id.as_str()) {
                    return Err("Give each command page a different id.".into());
                }
                if page.title.trim().is_empty() || ![&page.id, &page.title, &page.hint, &page.empty, &page.query].iter().all(|s| valid(s)) {
                    return Err("Give each command page a title. Keep each field on one line, up to 256 bytes.".into());
                }
                if page.groups.len() > 64
                    || page.keywords.len() > 64
                    || page.commands.len() > 64
                    || !page.groups.iter().chain(&page.keywords).all(|s| valid(s) && !s.trim().is_empty())
                    || !page.commands.iter().all(|(label, command)| valid(label) && valid(command) && !label.trim().is_empty() && !command.trim().is_empty())
                {
                    return Err("Check the groups, keywords and choices on the command page.".into());
                }
                visit(&page.children, ids, depth + 1)?;
            }
            Ok(())
        }
        visit(&self.pages, &mut HashSet::new(), 1)
    }
}

// Each search word can match a different part of a row. Exact IDs must
// beat fuzzy headings so a full command name still selects that command.
fn score<'a>(tokens: &[&str], fields: impl Iterator<Item = &'a str> + Clone) -> Option<i64> {
    tokens.iter().try_fold(0i64, |sum, token| {
        fields
            .clone()
            .filter_map(|s| if s.is_ascii() { crate::overlays::fuzzy_score(s, token) } else { crate::overlays::fuzzy_score(&s.to_lowercase(), token) })
            .max()
            .map(|value| sum + i64::from(value))
    })
}

fn action_score(row: &Row, spec: Option<&super::super::CommandSpec>, labels: &[&str], tokens: &[&str]) -> Option<i64> {
    let properties = [row.action.as_str(), &row.title, &row.sequence, &row.source];
    let names = spec.into_iter().flat_map(|s| std::iter::once(s.id).chain(s.aliases.iter().copied()).chain(s.keywords.iter().copied()));
    score(tokens, properties.into_iter().chain(names).chain(labels.iter().copied()))
}

fn group(group: &str, row: &Row, spec: Option<&super::super::CommandSpec>, changes: &HashSet<&str>) -> bool {
    match group {
        "all" => true,
        "bound" => !row.sequence.is_empty(),
        "unbound" => row.sequence.is_empty(),
        "custom" => changes.contains(row.action.as_str()),
        "server" => row.server && !row.forwarded,
        "settings" => spec.is_some_and(|s| s.id.starts_with("client.setting.")),
        "modes" | "sessions" | "tabs" => false,
        id => id == row.action || spec.is_some_and(|s| id == s.category || id == s.id),
    }
}

#[derive(Default)]
struct Matches {
    exact_command: bool,
    links: Vec<usize>,
    actions: Vec<usize>,
}

impl Matches {
    // A page can match solely on keywords. Keep it available, but let
    // Return run a command the user named in full. A page with that
    // title or a live destination keeps its usual place in navigation.
    fn named_command(&self, children: &[CommandPage], rows: &[Row], query: &str, live_count: usize) -> Option<usize> {
        if query.is_empty() || self.links.is_empty() || live_count != 0 {
            return None;
        }
        let query = olo_kit::words::command_name(query);
        let named = |title: &str| super::super::exact_name(olo_kit::words::command_name(title), query);
        if self.links.iter().any(|&i| named(&children[i].title)) {
            return None;
        }
        let index = self.actions.iter().position(|&i| !rows[i].server && !rows[i].forwarded && named(&rows[i].title))?;
        Some(self.links.len() + index)
    }
}

fn matches(browser: &CommandBrowser, page: Option<&CommandPage>, rows: &[Row], layer: &KeymapLayer, query: &str) -> Matches {
    let tokens: Vec<_> = query.split_whitespace().collect();
    let children = page.map_or(&browser.pages, |p| &p.children);
    let mut links =
        children.iter().enumerate().filter_map(|(i, child)| score(&tokens, std::iter::once(child.title.as_str()).chain(child.keywords.iter().map(String::as_str))).map(|s| (i, s))).collect::<Vec<_>>();
    links.sort_by_key(|(_, s)| std::cmp::Reverse(*s));
    let groups: Vec<_> = match page {
        Some(p) => p.groups.iter().map(String::as_str).collect(),
        None => browser.categories.first().into_iter().flat_map(|c| c.1.split('|').map(str::trim)).collect(),
    };
    let edits = if groups.contains(&"custom") { layer.bindings.iter().map(|b| b.action.as_str()).chain(layer.removals.iter().filter_map(|r| r.action.as_deref())).collect() } else { HashSet::new() };
    let mut actions = Vec::new();
    for (i, row) in rows.iter().enumerate() {
        let spec = action_spec(&row.action);
        let id = spec.map_or(row.action.as_str(), |s| s.id);
        let pick = page.and_then(|p| p.commands.iter().enumerate().find(|(_, (_, name))| name == id || name == &row.action));
        if pick.is_none() && !groups.iter().any(|g| group(g, row, spec, &edits)) {
            continue;
        }
        let order = pick.map_or(usize::MAX, |(n, _)| n);
        let title = pick.map(|(_, (label, _))| label.as_str());
        let Some(rank) = action_score(row, spec, title.as_slice(), &tokens) else { continue };
        let exact = query == row.action || query == id;
        actions.push((i, !exact, std::cmp::Reverse(rank), order));
    }
    actions.sort_by_key(|&(_, fuzzy, rank, order)| (fuzzy, rank, order));
    let exact_command = !tokens.is_empty() && actions.first().is_some_and(|&(_, fuzzy, _, _)| !fuzzy);
    if exact_command {
        links.clear();
    }
    Matches { exact_command, links: links.into_iter().map(|(index, _)| index).collect(), actions: actions.into_iter().map(|(index, ..)| index).collect() }
}

#[derive(Clone, PartialEq)]
enum Item {
    Live(live::Target),
    Page(String),
    Command(Row),
}

struct Position {
    query: String,
    item: Option<Item>,
    index: Option<usize>,
    offset: f32,
}

#[derive(Default)]
pub(super) struct History {
    path: Vec<String>,
    saved: HashMap<String, Position>,
    links: Vec<usize>,
    choices: live::Choices,
}

impl History {
    fn current(&self) -> &str {
        self.path.last().map(String::as_str).unwrap_or("")
    }

    pub(super) fn page<'a>(&self, layout: &'a CommandBrowser) -> Option<&'a CommandPage> {
        let mut choices = &layout.pages;
        let mut page = None;
        for id in &self.path {
            page = choices.iter().find(|child| child.id == *id);
            choices = &page?.children;
        }
        page
    }

    fn reconcile(&mut self, layout: &CommandBrowser) {
        let mut choices = &layout.pages;
        let mut depth = 0;
        for id in &self.path {
            let Some(p) = choices.iter().find(|child| child.id == *id) else { break };
            choices = &p.children;
            depth += 1;
        }
        self.path.truncate(depth);
        fn contains(pages: &[CommandPage], id: &str) -> bool {
            pages.iter().any(|p| p.id == id || contains(&p.children, id))
        }
        self.saved.retain(|id, _| id.is_empty() || contains(&layout.pages, id));
    }

    fn prefix(&self) -> usize {
        self.links.len() + self.choices.count()
    }

    fn mark(&self, layout: &CommandBrowser, rows: &[Row], visible: &[usize], index: usize) -> Option<Item> {
        if let Some(link) = self.link(layout, index) {
            return Some(Item::Page(link.id.clone()));
        }
        if let Some(target) = self.choices.target(index.checked_sub(self.links.len())?) {
            return Some(Item::Live(target.clone()));
        }
        let command = visible.get(index.checked_sub(self.prefix())?)?;
        Some(Item::Command(rows.get(*command)?.clone()))
    }

    fn restore(&self, layout: &CommandBrowser, rows: &[Row], visible: &[usize], old: &Position) -> (Option<usize>, f32) {
        let selected = match old.item.as_ref() {
            Some(Item::Page(id)) => (0..self.links.len()).find(|&i| self.link(layout, i).is_some_and(|p| &p.id == id)),
            Some(Item::Live(target)) => self.choices.position(target).map(|n| n + self.links.len()),
            Some(Item::Command(row)) => visible.iter().position(|&i| rows.get(i) == Some(row)).map(|n| n + self.prefix()),
            None => None,
        };
        // Shift the origin by the rows that moved above the selection.
        let delta = old.index.zip(selected).map_or(0., |(before, now)| (before as f32 - now as f32) * m::LIST_ROW);
        (selected, (old.offset + delta).min(0.))
    }

    fn link<'a>(&self, layout: &'a CommandBrowser, index: usize) -> Option<&'a CommandPage> {
        self.page(layout).map_or(&layout.pages, |page| &page.children).get(*self.links.get(index)?)
    }
}

impl Editor {
    pub(super) fn paged(&self) -> bool {
        self.kind != Browser::Shortcuts && !self.browser.pages.is_empty()
    }

    pub(super) fn total(&self) -> usize {
        self.history.prefix() + self.visible.len()
    }

    pub(super) fn row(&self, index: usize) -> Option<&Row> {
        self.rows.get(*self.visible.get(index.checked_sub(self.history.prefix())?)?)
    }

    pub(super) fn link(&self, index: usize) -> Option<Link<'_>> {
        if let Some(page) = self.history.link(&self.browser, index) {
            return Some(Link { title: &page.title, hint: &page.hint, source: "Page", current: false });
        }
        self.history.choices.row(index.checked_sub(self.history.links.len())?)
    }

    pub(super) fn selected_page(&self) -> Option<Link<'_>> {
        self.link(self.list.selected_row()?)
    }

    pub(super) fn bookmark(&mut self, cx: &mut Cx<Self>) {
        let index = self.list.selected_row();
        let item = index.and_then(|n| self.history.mark(&self.browser, &self.rows, &self.visible, n));
        let query = self.filter.read(cx).text().to_owned();
        let offset = f32::from(self.list.scroll().offset().y);
        let key = self.history.current().to_owned();
        self.history.saved.insert(key, Position { item, query, index, offset });
    }

    pub(super) fn display(&mut self, restore: bool, live: bool, cx: &mut Cx<Self>) {
        self.revision += 1;
        if live {
            self.history.reconcile(&self.browser);
        }
        let page = self.history.page(&self.browser);
        let previous = if restore {
            let key = self.history.current().to_owned();
            let old = self.history.saved.remove(&key);
            let query = old.as_ref().map(|visit| visit.query.as_str()).or_else(|| page.map(|p| p.query.as_str())).unwrap_or("");
            let hint = page.map(|p| &p.hint).filter(|s| !s.is_empty()).unwrap_or(&self.browser.hint);
            self.filter.update(cx, |f, cx| {
                f.set_hint(hint.clone(), cx);
                if f.text() != query {
                    f.set_text(query, cx);
                }
            });
            old
        } else {
            None
        };
        self.query = self.filter.read(cx).text().trim().to_lowercase();
        if restore || self.revision == 1 {
            self.history.choices = live::Choices::snapshot(&self.owner, &self.browser, page);
        }
        let results = matches(&self.browser, page, &self.rows, &self.stored.layer, &self.query);
        self.history.choices.search(&self.query, page.is_none(), results.exact_command);
        let children = page.map_or(&self.browser.pages, |p| &p.children);
        let named = results.named_command(children, &self.rows, &self.query, self.history.choices.count());
        self.list.cancel_pending_open();
        self.list = ListModel::new(false);
        self.history.links = results.links;
        self.visible = results.actions;
        let (selected, offset) = previous.as_ref().map_or_else(
            || {
                let current = if self.query.is_empty() { self.history.choices.current() } else { None };
                (current.map(|n| self.history.links.len() + n).or(named).or_else(|| (self.total() != 0).then_some(0)), 0.)
            },
            |visit| self.history.restore(&self.browser, &self.rows, &self.visible, visit),
        );
        if let Some(index) = selected {
            self.list.select_row(index);
            if previous.is_none() && index > 0 {
                self.list.scroll().reveal_span(px(index as f32 * m::LIST_ROW), px((index + 1) as f32 * m::LIST_ROW));
            }
        }
        if offset < 0. {
            self.list.scroll().set_offset_once_laid_out(cx, olo_kit::point(px(0.), px(offset)));
        }
        if live && previous.is_some() && self.selected().is_some() {
            self.update_fields(cx);
            cx.invalidate();
        } else {
            self.choose(cx);
        }
    }

    pub(super) fn change_page(&mut self, forward: bool, cx: &mut Cx<Self>) {
        if self.busy || !EDITORS.lock().unwrap_or_else(|e| e.into_inner()).accepts(&self.browser) {
            return;
        }
        if forward {
            let Some(index) = self.list.selected_row() else { return };
            if let Some(target) = index.checked_sub(self.history.links.len()).and_then(|i| self.history.choices.target(i)) {
                let (command, args) = target.action();
                self.owner.run(command.to_owned(), Some(args));
                self.busy = true;
                cx.request_close();
                return;
            }
            let Some(next) = self.history.link(&self.browser, index).map(|page| page.id.clone()) else { return };
            self.bookmark(cx);
            self.history.path.push(next);
        } else {
            if self.history.path.is_empty() {
                self.busy = true;
                cx.request_close();
                return;
            }
            self.bookmark(cx);
            self.history.path.pop();
        }
        self.display(true, false, cx);
        self.filter.focus(cx);
    }

    pub(super) fn edit_selected(&mut self, cx: &mut Cx<Self>) {
        let Some(row) = self.selected().cloned() else { return };
        let owner = self.owner.clone();
        let dir = self.dir;
        let mut editors = EDITORS.lock().unwrap_or_else(|e| e.into_inner());
        if !editors.accepts(&self.browser) {
            return;
        }
        let browser = self.browser.clone();
        let options = window_options(Browser::Shortcuts, &browser);
        let window = olo_kit::open_window(options, move |cx| {
            let mut editor = Editor::new(owner, dir, Browser::Shortcuts, browser, cx);
            let index = editor
                .browser
                .categories
                .iter()
                .enumerate()
                .position(|(index, _)| editor.browser.visible(index, &editor.rows, &editor.stored.layer, "").iter().any(|&i| editor.rows.get(i) == Some(&row)));
            if let Some(index) = index {
                editor.category = index;
                editor.filter.update(cx, |f, cx| f.set_text(row.action.clone(), cx));
                editor.filter(Some(&row), true, cx);
                editor.choose(cx);
            } else {
                editor.list = ListModel::new(false);
                editor.choose(cx);
                editor.status = "This shortcut is no longer available.".into();
            }
            editor
        });
        editors.windows.push((Browser::Shortcuts, window));
        drop(editors);
        self.busy = true;
        cx.request_close();
    }

    pub(super) fn page_keys(&mut self, e: &KeyDownEvent, cx: &mut Cx<Self>) -> bool {
        let k = &e.keystroke;
        if !self.paged() || self.busy {
            return false;
        }
        if k.key == "escape" && !k.modifiers.modified() {
            cx.capture_press(e);
            if !e.is_held {
                if self.args.is_focused(cx) {
                    self.choose(cx);
                    self.filter.focus(cx);
                } else {
                    self.change_page(false, cx);
                }
            }
            return true;
        }
        if !self.filter.is_focused(cx) {
            return false;
        }
        if k.key == "enter" && k.modifiers == olo_kit::Modifiers::shift() && self.enabled(Tool::Edit) {
            cx.capture_press(e);
            if !e.is_held {
                self.activate(Tool::Edit, cx);
            }
            return true;
        }
        if k.modifiers.modified() {
            return false;
        }
        let page_size = f32::from(self.list.scroll().bounds().size.height) / m::LIST_ROW;
        let Some(index) = move_to(k.key.as_str(), self.list.selected_row(), self.total(), page_size.floor() as usize) else { return false };
        cx.stop_propagation();
        self.list.select_row(index);
        self.list.reveal(cx, index);
        self.choose(cx);
        true
    }
}

fn move_to(key: &str, selected: Option<usize>, count: usize, height: usize) -> Option<usize> {
    let end = count.checked_sub(1)?;
    let from = selected.unwrap_or_default().min(end);
    Some(match key {
        "home" => 0,
        "end" => end,
        "pageup" => from.saturating_sub(height.max(1)),
        "pagedown" => from.saturating_add(height.max(1)).min(end),
        _ => return None,
    })
}
