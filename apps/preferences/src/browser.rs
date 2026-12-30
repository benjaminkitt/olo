//! Browser reads its engine and memory limits at startup. Other choices apply to
//! open windows. A block here also ends an existing grant.

use crate::{PanelMsg, PanelView, form::Ui, panel};
use olo_kit::{
    Cx, FontWeight, InteractiveElement as _, LocalWindow, ParentElement as _, Styled as _, div, metrics as m, px,
    settings::light_sites,
    style,
    widgets::{Alert, Button, Column, ColumnListView, ListModel, open_alert},
    words::{self, tr},
};
use olo_protocol::Settings;
use olo_protocol::browser::{Engine, MemoryLimits, Search, Sleep};
use olo_system::session_groups;
use std::{
    fs::{File, TryLockError},
    os::unix::fs::{FileExt, OpenOptionsExt},
    path::{Path, PathBuf},
    sync::{
        Arc, OnceLock,
        atomic::{AtomicU32, Ordering},
    },
};

struct Memory {
    ceiling: u64,
    running: AtomicU32,
    _watch: Option<olo_kit::watch::Watch>,
}

pub struct State {
    memory: Arc<OnceLock<Memory>>,
    sites: Option<Arc<light_sites::List>>,
    rows: Arc<Vec<String>>,
    list: ListModel,
    /// The alert for a site that could not be removed, while it is open.
    site_alert: Option<LocalWindow<Alert>>,
}

/// The row stays in the list, so the panel's window says why.
pub fn site_unsaved(v: &mut PanelView, why: light_sites::Unsaved, cx: &mut Cx<PanelView>) {
    let title = v.panel.window_title();
    let panel::State::Browser(state) = &mut v.state else { return };
    if state.site_alert.as_ref().is_some_and(|alert| alert.is_open(cx)) {
        return;
    }
    let reason = match why {
        light_sites::Unsaved::Busy => tr("Browser is still changing the site list. The site stays in the list. Try again in a moment."),
        light_sites::Unsaved::Failed => tr("The site list couldn’t be written to disk. The site stays in the list."),
    };
    let text = format!("{}\n\n{reason}", tr("Preferences couldn’t remove this site."));
    state.site_alert = open_alert(cx, &title, "warning", &text, &["OK"], |_, _| {});
}

fn running_limit(path: &Path) -> Option<u32> {
    let file = File::options().read(true).custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_NOCTTY).open(path).ok()?;
    if !file.metadata().ok()?.is_file() || !matches!(file.try_lock_shared(), Err(TryLockError::WouldBlock)) {
        return None;
    }
    let mut reading = [0; 4];
    file.read_exact_at(&mut reading, 0).ok()?;
    Some(u32::from_le_bytes(reading))
}

impl State {
    pub fn new() -> Self {
        let memory = Arc::new(OnceLock::<Memory>::new());
        if cfg!(test) {
            // Let the panel checks include the restart notice.
            let _ = memory.set(Memory { ceiling: 48 << 30, running: AtomicU32::new(512), _watch: None });
        } else {
            let proxy = olo_kit::proxy();
            let reader = memory.clone();
            std::thread::Builder::new()
                .name("Browser memory".into())
                .spawn(move || {
                    let ceiling = session_groups::memory_ceiling(session_groups::own_directory().as_deref());
                    let path = MemoryLimits::path();
                    let weak = Arc::downgrade(&reader);
                    let follow = path.clone();
                    let update = move |_: &[PathBuf]| {
                        if let Some(memory) = weak.upgrade()
                            && let Some(state) = memory.get()
                        {
                            state.running.store(running_limit(&path).unwrap_or_default(), Ordering::Relaxed);
                            proxy.send(crate::Msg::Redraw);
                        }
                    };
                    let watch = olo_kit::watch::watch([follow], update.clone());
                    let _ = reader.set(Memory { ceiling, running: AtomicU32::default(), _watch: watch });
                    update(&[]);
                })
                .expect("thread");
        }
        Self { memory, sites: None, rows: Arc::default(), list: ListModel::new(false), site_alert: None }
    }

    fn memory(&self, ui: &mut Ui) {
        let Some(state) = self.memory.get() else {
            ui.note("Reading memory use…");
            return;
        };
        let saved = ui.s.browser.page_limit_mib;
        let limits = MemoryLimits::new(state.ceiling, saved);
        let mut sizes = vec![0, 512, 1024, 2048, 4096, 8192, 16384];
        sizes.retain(|&mib| mib < limits.maximum_mib);
        sizes.push(limits.maximum_mib);
        // Keep a choice made on another computer visible until it changes.
        let current = saved.unwrap_or_default();
        let selected = sizes.binary_search(&current).unwrap_or_else(|at| {
            sizes.insert(at, current);
            at
        });
        let display = |mib| MemoryLimits::display(mib, style::decimal);
        let options = sizes.iter().map(|&mib| if mib == 0 { tr("Automatic").into() } else { display(mib).into() }).collect();
        ui.menu_with_probe("browser-page-limit", (options, selected), |f| f.label("Limit per page"), move |s| s.browser.page_limit_mib = saved, move |s, i| s.browser.page_limit_mib = Some(sizes[i]));
        let running = state.running.load(Ordering::Relaxed);
        let next = display(limits.page_mib);
        ui.note(if running != 0 && running != limits.page_mib {
            olo_kit::tr!("The limit is {} per page until Browser restarts, then {}.", display(running), next)
        } else if current > limits.maximum_mib {
            olo_kit::tr!("This computer allows {} per page, so that is the limit.", next)
        } else {
            olo_kit::tr!("The limit is {} per page.", next)
        });
        ui.note("If a page uses more, Browser stops it and you can reload it. Even the highest limit leaves room for other apps.");
    }

    fn sites(&mut self, ui: &mut Ui) {
        if !cfg!(test) && self.sites.is_none() {
            let proxy = olo_kit::proxy();
            self.sites = Some(light_sites::List::open(&olo_xdg::data_dir().join("Browser"), light_sites::Keeps::Desktop, move |_| {
                proxy.send(crate::Msg::Redraw);
            }));
        }
        if let Some(rows) = self.sites.as_ref().and_then(|s| s.hosts())
            && !Arc::ptr_eq(&rows, &self.rows)
        {
            // Browser may have added a row above the selection. Keep the
            // same site selected, or its neighbour if it went away.
            if let Some(host) = self.list.selected_row().and_then(|i| self.rows.get(i)) {
                if rows.is_empty() {
                    self.list.state_mut().selected.clear();
                } else {
                    let next = rows.binary_search(host).unwrap_or_else(|i| i.min(rows.len() - 1));
                    self.list.select_row(next);
                    let list = self.list.clone();
                    ui.cx.on_next_frame(move |cx| list.reveal(cx, next));
                }
            }
            self.rows = rows;
        }
        let selected = self.list.selected_row().and_then(|i| self.rows.get(i)).cloned();
        let enabled = selected.is_some();
        let sites = self.sites.clone();
        let window = ui.cx.messenger();
        let remove = move || {
            if let (Some(sites), Some(host)) = (&sites, &selected) {
                let window = window.clone();
                sites.remove(host.clone(), move |why| {
                    window.send(PanelMsg::SiteUnsaved(why));
                });
            }
        };
        let rows = self.rows.clone();
        let columns = vec![Column::new("Sites left as they are", 24.).no_sort().fits_title()];
        let list = ColumnListView::new(ui.cx, "browser-light-sites", &self.list, columns, rows.len(), move |_: &PanelView, cell, g| {
            cell.name_with(g, rows[cell.row].clone(), style::ui_font(FontWeight::NORMAL), cell.text_color);
        })
        .empty_text("No sites yet.")
        .on_select(ui.on_view(|_, _: &(), cx| cx.notify()));
        let delete = remove.clone();
        ui.add(div().h(px(olo_kit::widgets::list_height(4, m::LIST_ROW, true))).child(list).capture_key_down(ui.on_view(move |_, e: &olo_kit::KeyDownEvent, cx| {
            if matches!(e.keystroke.key.as_str(), "delete" | "backspace") {
                delete();
                cx.stop_propagation();
            }
        })));
        ui.add(div().flex().child(Button::new("Remove").enabled(enabled).on_click(move |_, _| remove())));
        ui.note("If a darkened site looks wrong, turn off Darken This Site in Browser’s View menu. The site then appears in this list.");
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Page {
    General,
    Appearance,
    Tabs,
    Privacy,
    Permissions,
    Downloads,
}

impl Page {
    pub fn ui(self, ui: &mut Ui, state: &mut State) {
        let b = ui.s.browser;
        match self {
            Self::General => {
                // Keep the two fields in line and leave room for the open menu's check mark.
                let divider = crate::form::divider_for(&["Browser engine", "Search provider"]) + m::SPACING;
                let engines = Engine::ALL.map(|e| (e, e.name()));
                let providers = Search::ALL.map(|p| (p, p.name()));
                ui.bbox("Web Pages", |ui| {
                    ui.choose(
                        "browser-engine",
                        &engines,
                        &b.engine.unwrap_or_default(),
                        |f| f.label("Browser engine").divider(divider).room_for(providers.map(|(_, name)| words::of(name))),
                        |s, engine| s.browser.engine = Some(engine),
                    );
                    ui.note("Quit and reopen Browser to switch engines. Each engine keeps its own cookies and site data.");
                });
                ui.bbox("Address Bar", |ui| {
                    ui.choose(
                        "browser-provider",
                        &providers,
                        &b.search,
                        |f| f.label("Search provider").divider(divider).room_for(engines.map(|(_, name)| words::of(name))),
                        |s, p| s.browser.search = p,
                    );
                    ui.note("Press Enter to search with this provider. Browser keeps your typing private until you search.");
                    ui.check_wrapped("Suggest tabs, bookmarks and history as I type", b.local_suggestions, |s, on| s.browser.local_suggestions = on);
                });
            }
            Self::Appearance => ui.bbox("Dark Pages", |ui| {
                ui.check_wrapped("Darken light pages when the desktop is dark", b.auto_dark.unwrap_or(true), |s, on| s.browser.auto_dark = Some(on));
                ui.note("Pages with their own dark version use it. Browser darkens the others and leaves photos and video as they are.");
                state.sites(ui);
            }),
            Self::Tabs => {
                ui.bbox("Memory", |ui| state.memory(ui));
                ui.bbox("Inactive Tabs", |ui| {
                    let times = [(Sleep::OneMinute, "1 minute"), (Sleep::FiveMinutes, "5 minutes"), (Sleep::FifteenMinutes, "15 minutes")];
                    ui.choose("browser-sleep", &times, &b.sleep, |f| f.label("Put tabs to sleep after"), |s, time| s.browser.sleep = time);
                    ui.note("Tabs with sound, a camera or unsaved changes stay awake. You can also choose Keep Awake from the Tabs menu.");
                    ui.check_wrapped("Free memory after 20 minutes in the background", b.release_sleepers, |s, on| s.browser.release_sleepers = on);
                    ui.note("Browser reloads these pages when you return. If memory runs low, it can free sleeping tabs sooner.");
                });
            }
            Self::Privacy => {
                ui.bbox("History", |ui| {
                    ui.check_wrapped("Add pages I visit to History", b.visits, |s, on| s.browser.visits = on);
                    ui.note("Open tabs stay in your session. Private windows leave no history or session.");
                });
                ui.bbox("Olo Passwords", |ui| {
                    ui.check_wrapped("Offer saved logins and verification codes", b.accounts, |s, on| s.browser.accounts = on);
                    ui.check_wrapped("Ask to save or update passwords", b.save_logins, |s, on| s.browser.save_logins = on);
                });
            }
            Self::Permissions => ui.bbox("Block on All Sites", |ui| {
                ui.check("Camera", b.blocks.camera, |s, on| s.browser.blocks.camera = on);
                ui.check("Microphone", b.blocks.microphone, |s, on| s.browser.blocks.microphone = on);
                ui.check("Location", b.blocks.location, |s, on| s.browser.blocks.location = on);
                ui.check("Notifications", b.blocks.notifications, |s, on| s.browser.blocks.notifications = on);
                ui.check("Clipboard access", b.blocks.clipboard, |s, on| s.browser.blocks.clipboard = on);
                ui.check("Screen sharing", b.blocks.display, |s, on| s.browser.blocks.display = on);
                ui.note("Clearing a block lets sites ask for permission. To change one site’s access, open Site Permissions in Browser.");
            }),
            Self::Downloads => ui.bbox("Downloads", |ui| {
                ui.note("Browser saves downloads in your Downloads folder.");
                ui.check_wrapped("Show Downloads when a transfer starts", b.show_downloads, |s, on| s.browser.show_downloads = on);
                ui.check_wrapped("Notify me when a download finishes", b.download_notifications, |s, on| s.browser.download_notifications = on);
            }),
        }
    }

    pub fn reset(self, settings: &mut Settings, from: &Settings) {
        let b = &mut settings.browser;
        let old = from.browser;
        match self {
            Self::General => {
                // Older servers omit the engine. Sending None would keep the current choice.
                if b.engine != old.engine {
                    b.engine = Some(old.engine.unwrap_or_default());
                }
                b.search = old.search;
                b.local_suggestions = old.local_suggestions;
            }
            Self::Appearance => b.auto_dark = old.auto_dark,
            Self::Tabs => {
                b.page_limit_mib = old.page_limit_mib;
                b.sleep = old.sleep;
                b.release_sleepers = old.release_sleepers;
            }
            Self::Privacy => {
                b.visits = old.visits;
                b.accounts = old.accounts;
                b.save_logins = old.save_logins;
            }
            Self::Permissions => b.blocks = old.blocks,
            Self::Downloads => {
                b.show_downloads = old.show_downloads;
                b.download_notifications = old.download_notifications;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn general_resets_the_engine_without_changing_site_permissions() {
        let defaults = Settings::default();
        let mut opened = defaults.clone();
        opened.browser.engine = Some(Engine::Chromium);
        let mut settings = opened.clone();
        settings.browser.blocks.camera = true;
        let page = panel::Page::Browser(Page::General);
        page.reset(&mut settings, &defaults, true);
        assert_eq!(settings.browser.engine, Some(Engine::Ask));
        page.reset(&mut settings, &opened, false);
        assert_eq!(settings.browser.engine, Some(Engine::Chromium));
        opened.browser.engine = None;
        page.reset(&mut settings, &opened, false);
        assert_eq!(settings.browser.engine, Some(Engine::Ask));
        assert!(settings.browser.blocks.camera);
    }
}
