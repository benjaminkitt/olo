//! Get Info: an item's window of what it is, read-only (Tracker's, and the Armada app's
//! for an item on a host, with what the host says of it: [`Details`]).

use std::{
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::SystemTime,
};

use olo_kit::{
    Bounds, Cx, Element, FontWeight, InteractiveElement as _, IntoElement as _, MouseButton, MouseDownEvent, MouseMoveEvent, MouseUpEvent, ParentElement as _, Pixels, Point, Styled as _, View,
    canvas, div, icons, point, px, size,
    style::{self, Align},
    theme,
};
use olo_kit_base::metrics as m;

use crate::{
    FolderAsk, WinInfo, ask as to_hub,
    fs::{self, Entry},
    items, watch,
};

const INFO_ICON: f32 = 64.0;
/// Width of the right-aligned key column.
const INFO_KEY_WIDTH: f32 = 84.0;

/// The value next to a date label in the column preview or Get Info.
pub(crate) fn date_value(when: Option<SystemTime>) -> String {
    if when.is_some() { fs::format_time(when) } else { "—".to_owned() }
}

/// Height of a Get Info window's content for `rows` rows.
fn info_height(rows: usize) -> f32 {
    2.0 * m::WINDOW_INSET + INFO_ICON + 2.0 * m::SPACING + 2.0 + rows as f32 * (m::LABEL_ROW + m::TIGHT) - m::TIGHT
}

/// What a Get Info window is told.
pub enum InfoMsg {
    /// Its folder's size and how many items are in it, counted.
    DirSize(u64, u64),
    Project(Arc<AtomicBool>, Option<Arc<str>>),
    /// It is in the Trash: where it came from, and when it was put there.
    Trashed(PathBuf, Option<std::time::SystemTime>),
    /// Changes seen on disk.
    Changed(Arc<Vec<watch::Change>>),
    /// A drag out of it is over.
    DragOver,
    /// What its host says of it (an item on a host).
    Details(Details),
}

/// What a host says of an item besides its listing, for Get Info.
#[derive(Clone, Debug, Default)]
pub struct Details {
    pub created: Option<SystemTime>,
    /// Its owner and group (`ben · staff`).
    pub owner: Option<String>,
    /// A folder's items: how many, and whether there were more than were counted.
    pub items: Option<(u64, bool)>,
    /// In the Trash: where it came from (`~/src`), and when it went there.
    pub trashed: Option<(String, Option<SystemTime>)>,
    /// Where a link leads, as it says.
    pub link: Option<String>,
}

pub struct InfoWin {
    /// The app's number for this window.
    id: u64,
    pub entry: Entry,
    /// A folder's size and how many items are in it, once counted.
    pub size: Option<(u64, u64)>,
    /// In the Trash: where it came from and when it was put there (its
    /// record, read on a worker). Nothing else there says which of two
    /// items of one name is which before Restore (BUG-30).
    trashed: Option<(PathBuf, Option<std::time::SystemTime>)>,
    press: Option<Point<Pixels>>,
    told: bool,
    /// The host it is on, by name (none: this computer).
    host: Option<String>,
    /// What the host said of it, once it has.
    details: Option<Details>,
    project: Option<Arc<str>>,
    reading: Option<Arc<AtomicBool>>,
    language: u64,
}

impl InfoWin {
    pub fn new(id: u64, entry: Entry, cx: &mut Cx<Self>) -> InfoWin {
        // A local folder: what's in it, counted on a worker.
        if entry.is_dir && !fs::is_remote(&entry.path) {
            let (to, path) = (cx.messenger(), entry.path.clone());
            std::thread::spawn(move || {
                let mut limit = 200_000;
                let (b, f) = fs::dir_size(&path, &mut limit);
                to.send(InfoMsg::DirSize(b, f));
            });
        }
        if !fs::is_remote(&entry.path) && entry.path.parent() == Some(fs::trash_files().as_path()) {
            let (to, path) = (cx.messenger(), entry.path.clone());
            std::thread::spawn(move || {
                if let Some((from, when)) = fs::trashed_from(&path) {
                    to.send(InfoMsg::Trashed(from, when));
                }
            });
        }
        let mut v = InfoWin { id, entry, size: None, trashed: None, press: None, told: false, host: None, details: None, project: None, reading: None, language: olo_kit::words::generation() };
        v.read_project(cx);
        v
    }

    fn read_project(&mut self, cx: &mut Cx<Self>) {
        if let Some(previous) = self.reading.take() {
            previous.store(true, Ordering::Release);
        }
        self.project = None;
        if self.host.is_some() || !self.entry.kind.is_project() || self.entry.broken || self.entry.downloading.is_some() || fs::is_remote(&self.entry.path) {
            return;
        }
        let cancel = Arc::new(AtomicBool::new(false));
        self.reading = Some(cancel.clone());
        let entry = self.entry.clone();
        cx.work(
            move || {
                let summary = crate::holder().project_summary(&entry, &cancel);
                (cancel, summary)
            },
            |(cancel, summary)| InfoMsg::Project(cancel, summary),
        );
    }

    /// Of an item on host `host` (by its name), whose [`Details`] come by
    /// [`InfoMsg::Details`].
    pub fn on_host(mut self, host: String) -> InfoWin {
        self.host = Some(host);
        self
    }

    /// An item on a host: what its rows say, from what the host said.
    fn host_rows(&self, host: &str) -> Vec<(&'static str, String)> {
        let e = &self.entry;
        let none = || "—".to_owned();
        let details = self.details.as_ref();
        let size_text = if e.is_dir {
            match details.map(|d| d.items) {
                None => olo_kit::words::tr("Calculating…").to_owned(),
                Some(Some((n, false))) => olo_kit::words::grouped_count(n, "1 item", "{n} items"),
                Some(Some((n, true))) => olo_kit::tr!("More than {} items", style::thousands(n as usize)),
                Some(None) => none(),
            }
        } else if e.size < 1024 {
            e.size_text()
        } else {
            format!("{} ({})", fs::format_size(e.size), olo_kit::files::byte_count(e.size))
        };
        let mut rows = vec![("Size:", size_text)];
        // (This computer's own items say no host.)
        if !host.is_empty() {
            rows.push(("Host:", host.to_owned()));
        }
        match details.and_then(|d| d.trashed.as_ref()) {
            Some((from, when)) => {
                rows.push(("Where:", olo_kit::words::tr("Trash").to_string()));
                rows.push(("Came from:", from.rsplit_once('/').map_or(from.as_str(), |(folder, _)| folder).to_owned()));
                rows.push(("Deleted:", date_value(*when)));
            }
            None => rows.push(("Where:", fs::parent_of(&e.path).and_then(|p| fs::rex_path(&p)).map_or_else(none, |r| r.path))),
        }
        let created = date_value(details.and_then(|d| d.created));
        let owner = details.and_then(|d| d.owner.clone()).unwrap_or_else(none);
        rows.extend([("Created:", created), ("Modified:", date_value(e.modified)), ("Owner:", owner), ("Permissions:", fs::permissions_string(e.mode, e.is_dir))]);
        if e.is_link {
            rows.push(("Link to:", details.and_then(|d| d.link.clone()).or_else(|| e.leads_out.clone()).unwrap_or_else(none)));
        }
        rows
    }

    fn rows(&self) -> Vec<(&'static str, String)> {
        if let Some(host) = &self.host {
            return self.host_rows(host);
        }
        let e = &self.entry;
        let remote = fs::is_remote(&e.path);
        let size_text = if e.is_dir {
            if remote {
                "—".into()
            } else {
                match self.size {
                    Some((b, n)) => format!("{} ({})", fs::format_size(b), olo_kit::words::grouped_count(n, "1 item", "{n} items")),
                    None => olo_kit::words::tr("Calculating…").to_owned(),
                }
            }
        } else if e.size < 1024 || e.downloading.is_some() {
            e.size_text()
        } else {
            format!("{} ({})", fs::format_size(e.size), olo_kit::files::byte_count(e.size))
        };
        let location = fs::parent_of(&e.path).map(|p| fs::display_path(&p)).unwrap_or_default();
        let mut rows = vec![("Size:", size_text)];
        if let Some(summary) = &self.project {
            rows.push(("Project:", summary.to_string()));
        }
        match &self.trashed {
            // (In the Trash: where it was, and when it went there, not the
            // Trash's own folder, which says nothing.)
            Some((from, when)) => {
                rows.push(("Where:", olo_kit::words::tr("Trash").to_string()));
                rows.push(("Came from:", fs::parent_of(from).map(|p| fs::display_path(&p)).unwrap_or_default()));
                rows.push(("Deleted:", date_value(*when)));
            }
            None => rows.push(("Where:", location)),
        }
        rows.extend([("Created:", date_value(e.shown.created)), ("Modified:", date_value(e.modified)), ("Permissions:", fs::permissions_string(e.mode, e.is_dir))]);
        if let Some(t) = e.shown.link() {
            rows.push(("Link to:", t.display().to_string()));
        }
        rows
    }
}

impl View for InfoWin {
    type Message = InfoMsg;

    fn message(&mut self, message: InfoMsg, cx: &mut Cx<Self>) {
        match message {
            InfoMsg::DirSize(b, n) => self.size = Some((b, n)),
            InfoMsg::Project(cancel, summary) => {
                if cancel.load(Ordering::Acquire) {
                    return;
                }
                self.reading = None;
                self.project = summary;
            }
            InfoMsg::Trashed(from, when) => self.trashed = Some((from, when)),
            InfoMsg::Changed(changes) => {
                let mut reread = Vec::new();
                match crate::now_on_disk(&changes, &self.entry.path, &mut reread) {
                    Some(None) => return cx.close_window(),
                    Some(Some(e)) => {
                        let changed = self.entry.path != e.path
                            || self.entry.modified != e.modified
                            || self.entry.shown.thumbnail != e.shown.thumbnail
                            || self.entry.size != e.size
                            || self.entry.kind != e.kind
                            || self.entry.ident != e.ident
                            || self.entry.downloading != e.downloading
                            || self.entry.broken != e.broken;
                        self.entry = e;
                        if changed {
                            self.read_project(cx);
                        }
                    }
                    None => {
                        if !reread.is_empty() {
                            to_hub(FolderAsk::Reread(reread));
                        }
                        return;
                    }
                }
            }
            InfoMsg::DragOver => self.press = None,
            InfoMsg::Details(details) => self.details = Some(details),
        }
        cx.invalidate();
    }

    fn window_closing(&mut self, _: &mut Cx<Self>) {
        if let Some(previous) = self.reading.take() {
            previous.store(true, Ordering::Release);
        }
        to_hub(FolderAsk::Closed(self.id));
    }

    fn body(&mut self, cx: &mut Cx<Self>) -> Element {
        let language = olo_kit::words::generation();
        if self.language != language {
            self.language = language;
            cx.set_window_title(olo_kit::tr!("{} Info", self.entry.name));
            self.entry.shown.clear();
            self.read_project(cx);
        }
        fs::refresh_launchers([&mut self.entry]);
        // An item's Info follows it: its folder is watched.
        if !self.told {
            self.told = true;
            crate::publish(
                self.id,
                WinInfo {
                    path: self.entry.path.clone(),
                    surface: cx.surface_id(),
                    watched: if fs::is_remote(&self.entry.path) { Vec::new() } else { self.entry.path.parent().map(Path::to_owned).into_iter().collect() },
                    selected: None,
                    folder: None,
                    find: false,
                },
            );
        }
        let (e, rows) = (self.entry.clone(), self.rows());
        // Leave room for the widest translated label, including “Berechtigungen:”.
        let font = || style::ui_font(FontWeight::NORMAL);
        let keys: Vec<&str> = rows.iter().map(|(k, _)| olo_kit::words::tr(k)).collect();
        let key_width = keys.iter().map(|k| style::text_width(k.to_string(), style::PLAIN_SIZE, font())).fold(px(INFO_KEY_WIDTH), |a, b| a.max(b)).ceil();
        let leading = style::line_row(style::PLAIN_SIZE);
        let project = if let Some((_, value)) = rows.iter().find(|(key, _)| *key == "Project:") {
            let width = (cx.viewport_size().width - px(2.0 * m::WINDOW_INSET + m::LABEL_GAP) - key_width).max(px(1.0));
            items::project_lines(e.kind, value, width, 3)
        } else {
            Vec::new()
        };
        let extra = leading * project.len().saturating_sub(1) as f32;
        let height = (info_height(rows.len()) + extra).ceil();
        let content = canvas(move |g, b| {
            let p = theme::palette();
            let area = Bounds::from_corners(point(b.left() + px(m::WINDOW_INSET), b.top() + px(m::WINDOW_INSET)), point(b.right() - px(m::WINDOW_INSET), b.bottom() - px(m::WINDOW_INSET)));
            // Header: the icon, with the name and kind centred beside it.
            let icon = Bounds { origin: area.origin, size: size(px(INFO_ICON), px(INFO_ICON)) };
            icons::paint(g, icon, items::icon_of(&e));
            let tx = icon.right() + px(m::SPACING);
            let cy = icon.center().y;
            let half = px((m::LABEL_ROW + m::TIGHT) / 2.0);
            let name = style::one_line(e.label()).into_owned();
            let at = style::label_fit_name(g, tx, cy - half, Align::Left, name, style::PLAIN_SIZE, style::ui_font(FontWeight::BOLD), style::c(p.panel_text), area.right() - tx);
            olo_kit::agent::record(g, olo_kit::agent::Node::label(e.label().to_owned(), at));
            // (Its kind, told to agents as its name is: drawn alone, "Text"
            // was in no tree. QA 003.)
            let kind_at = style::label(g, tx, cy + half, Align::Left, e.kind_text(), style::PLAIN_SIZE, style::ui_font(FontWeight::NORMAL), style::disabled_text(&p));
            olo_kit::agent::record(g, olo_kit::agent::Node::label(e.kind_text().to_string(), kind_at));
            // An etched rule, then the rows on an exact grid.
            let y = style::snap_coord(g, icon.bottom() + px(m::SPACING));
            style::hline(g, area.left(), area.right(), y, style::shade(&p, p.panel_background, 1.2));
            let lit = y + style::hairline(g);
            style::hline(g, area.left(), area.right(), lit, style::c(p.shine));
            let mut y = y + px(2.0 + m::SPACING);
            for (k, (key, v)) in keys.iter().zip(&rows) {
                let cy = y + px(m::LABEL_ROW / 2.0);
                let kx = area.left() + key_width;
                style::label(g, kx, cy, Align::Right, *k, style::PLAIN_SIZE, font(), style::disabled_text(&p));
                let vx = kx + px(m::LABEL_GAP);
                let width = (area.right() - vx).max(px(0.0));
                let at = if *key == "Project:"
                    && let Some(at) = items::paint_project(g, &project, point(vx, cy), Align::Left, width, leading, style::c(p.panel_text))
                {
                    y += px(extra);
                    at
                } else {
                    style::label_fit(g, vx, cy, Align::Left, v.clone(), style::PLAIN_SIZE, font(), style::c(p.panel_text), width)
                };
                olo_kit::agent::record(g, olo_kit::agent::Node::label(format!("{k} {v}"), at));
                y += px(m::LABEL_ROW + m::TIGHT);
            }
        })
        .size_full();
        // The icon is the item: it drags out, as from a folder window.
        let grab = div()
            .absolute()
            .left(px(m::WINDOW_INSET))
            .top(px(m::WINDOW_INSET))
            .w(px(INFO_ICON))
            .h(px(INFO_ICON))
            .on_mouse_down(MouseButton::Left, cx.listener(|i: &mut InfoWin, ev: &MouseDownEvent, _| i.press = Some(ev.position)))
            .on_window_mouse_up(cx.listener(|i: &mut InfoWin, _: &MouseUpEvent, _| i.press = None))
            .on_drag_move(cx.listener(|i: &mut InfoWin, ev: &MouseMoveEvent, cx| {
                let Some(at) = i.press.filter(|_| ev.pressed_button == Some(MouseButton::Left)) else { return };
                if (ev.position - at).magnitude() < 3.0 {
                    return;
                }
                i.press = None;
                let icon = cx.listener_bounds();
                let e = i.entry.clone();
                let hotspot = point((at.x - icon.left()).clamp(px(0.0), px(INFO_ICON)), (at.y - icon.top()).clamp(px(0.0), px(INFO_ICON)));
                let d = items::Drag { paths: vec![e.path.clone()], icon: items::icon_of(&e).to_owned(), size: INFO_ICON, hotspot, ask: false, name: e.label().to_owned() };
                items::start(cx, i.id, d, || InfoMsg::DragOver);
            }));
        div().w_full().h(px(height)).relative().child(content).child(grab).into_any_element()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use olo_kit::{WindowOptions, lint, tr};

    #[test]
    fn get_info_shows_the_sheet_count_after_a_long_workbook_title() {
        crate::test_language::in_language("en", || {
            let _lint = lint::Lint::new();
            let dir = crate::test_dir::new("workbook-info-");
            let path = dir.path().join("Orders.olotables");
            std::fs::write(&path, b"").unwrap();
            let entry = fs::entry(&path).unwrap();
            let options = WindowOptions::new("Get Info", 360., 80.).min_size(300., 80.).fits_content().floating();
            let window = olo_kit::open_window(options, move |cx| InfoWin::new(1, entry, cx));
            lint::drawn(&window, |cx| cx.set_headless_scale(1.5));
            lint::until_drawn(&window, "initial Get Info", |v, cx| v.reading.is_none() && !cx.resize_pending());

            let long = format!("Sep. · East\u{2028}Dock {}", "W".repeat(46));
            for (language, title, count, group) in [("en", "Ferry terminal stock by week 20".to_owned(), 2, "2 sheets"), ("de", long, 18, "Blätter 18")] {
                if olo_kit::words::set(language) {
                    window.update(|_, cx| cx.invalidate());
                    lint::until_drawn(&window, "Get Info in the new language", |v, _| v.reading.is_none());
                }
                let summary = tr!("{} · {} × {} · {} sheets", title, 4, 2, count);
                let full = format!("{} {summary}", tr!("Project:"));
                window.messenger().send(InfoMsg::Project(Arc::new(AtomicBool::new(false)), Some(summary.into())));
                lint::until_drawn(&window, "updated project details", move |_, cx| {
                    !cx.resize_pending() && cx.agent_nodes().iter().any(|n| n.name.as_ref().is_some_and(|s| s.as_str() == full.as_str()))
                });

                // The full agent label alone cannot reveal a split count or an ellipsis.
                let lines = lint::drawn(&window, |cx| {
                    let nodes = cx.agent_nodes();
                    let row = |key: &str| nodes.iter().find(|n| n.name.as_ref().is_some_and(|s| s.as_str().starts_with(key))).unwrap().bounds;
                    let project = row(tr!("Project:"));
                    assert!(project.bottom() <= row(tr!("Where:")).top());
                    olo_kit::review::drawn_text(cx)
                        .into_iter()
                        .filter(|t| px(t.left) >= project.left() && px(t.middle) >= project.top() && px(t.middle) <= project.bottom())
                        .map(|t| t.label)
                        .collect::<Vec<_>>()
                });
                assert!(lines.len() <= 3 && lines.last().is_some_and(|line| line.ends_with(group)), "{lines:?}");
                if language == "de" {
                    assert!(lines[0].starts_with("Sep. · East Dock"), "{lines:?}");
                }
            }
            window.close();
        });
    }

    #[test]
    fn get_info_marks_missing_dates_without_hiding_the_known_one() {
        crate::test_language::in_language("en", || {
            let scratch = crate::test_dir::new("info-dates-");
            let path = scratch.path().join("Notes.txt");
            std::fs::write(&path, "Notes").unwrap();
            let mut lint = olo_kit::lint::Lint::new();
            for hosted in [false, true] {
                let mut entry = fs::entry(&path).unwrap();
                let stamp = Some(std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_798_672_500));
                entry.shown.created = None;
                entry.modified = if hosted { None } else { stamp };
                let tree = lint.tree_after(
                    &olo_kit::WindowOptions::new("Info", 420., 380.),
                    move |cx| {
                        let win = InfoWin::new(1, entry.clone(), cx);
                        if hosted { win.on_host("Studio".into()) } else { win }
                    },
                    move |win, cx| {
                        if hosted {
                            win.message(InfoMsg::Details(Details { created: stamp, trashed: Some(("/Work/Notes.txt".into(), None)), ..Default::default() }), cx);
                        } else {
                            win.message(InfoMsg::Trashed(PathBuf::from("/Work/Notes.txt"), None), cx);
                        }
                    },
                );
                let date = fs::format_time(stamp);
                let (created, modified) = if hosted { (date.as_str(), "—") } else { ("—", date.as_str()) };
                for label in [format!("Created: {created}"), format!("Modified: {modified}"), "Deleted: —".to_owned()] {
                    assert!(tree.iter().any(|n| n.name.as_deref() == Some(label.as_str()) && n.width > 0.), "missing {label:?}, hosted={hosted}");
                }
            }
        });
    }
}
