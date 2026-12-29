//! Terminal's pane: everything of Terminal's that is set, in one place
//! (its first menu's Preferences…, ⌘,), as every app's is (Ben,
//! 2026-12-01). Its sections (`panel::Panel::sections`), each a [`Page`]
//! here:
//!
//! - **General**: where New Worktree… (a repository group's menu) makes
//!   a repository's worktrees; brush's suggestions from Olo's model
//!   (complete.rs); sudo's password asked for in a window.
//! - **Appearance**: the text and its colours, where a window's tabs
//!   are and whether the chosen one takes its group's colour
//!   (`term_look`; Terminal's Settings menu, until then).
//! - **Coding Agents**: whether they are told about the repositories in
//!   their tab's group, keep their tab's title current, are told to use
//!   Agent Screens, and what Keep It Going types to one that has stopped.
//!
//! And GitHub's account, which gives each tab its pull request
//! (Integrations' tab, shown here too). Terminal follows them live.

use std::{
    path::{Path, PathBuf},
    sync::{Arc, Mutex, mpsc},
};

use olo_kit::{ClickEvent, ParentElement as _, Styled as _, WindowCx, div, metrics as m, px, widgets::Button};
use olo_protocol::{Settings, TermFontWeight};

use crate::form::Ui;

/// The pane's own pages.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Page {
    General,
    Appearance,
    Agents,
}

/// Every page of the pane, one size (nothing moves from one section to
/// the next): as wide as Coding Agents' notes read well at, as tall as
/// its tallest (Appearance, including the installed font selector).
pub const SIZE: (u32, u32) = (600, 614);

pub fn ui(ui: &mut Ui, page: Page) {
    // (What they say of each setting in the small size, on its 15-point
    // line: at the panel's own size, three boxes of it read as walls of
    // grey prose: Opus's looks, 2026-11-28.)
    ui.small_notes(true);
    match page {
        // (Suggestions last: its box grows to the page's foot, whatever
        // its state says.)
        Page::General => {
            worktrees(ui);
            ui.bbox("Administrator Commands", |ui| {
                ui.check("Ask for sudo’s password in a window", ui.s.terminal.sudo_window, |s, v| s.terminal.sudo_window = v);
                ui.note("sudo typed at a shell asks in a window of Olo’s, where Touch ID and a security key answer too. A command with no terminal, as an agent’s, always asks there.");
            });
            crate::complete::ui(ui);
        }
        Page::Appearance => crate::term_look::ui_with_text(ui, olo_protocol::TERMINAL_TEXT_SIZE, &olo_protocol::TERMINAL_TEXT_SIZES, |s| &mut s.terminal.look, Some(font), Some(tint_chosen_tab)),
        Page::Agents => coding_agents(ui),
    }
}

/// Put `page`'s part of `settings` back to `from` (`panel::Page::reset`):
/// what the page shows and nothing else.
pub fn reset(page: Page, settings: &mut Settings, from: &Settings) {
    let (t, f) = (&mut settings.terminal, &from.terminal);
    match page {
        Page::General => {
            t.worktrees.clone_from(&f.worktrees);
            t.sudo_window = f.sudo_window;
        }
        Page::Appearance => {
            t.look.clone_from(&f.look);
            t.font_family.clone_from(&f.font_family);
            t.font_weight = f.font_weight;
            t.font_style.clone_from(&f.font_style);
            t.tint_chosen_tab = f.tint_chosen_tab;
        }
        Page::Agents => {
            (t.agent_context, t.agent_titles, t.agent_screens) = (f.agent_context, f.agent_titles, f.agent_screens);
            t.keep_going_says.clone_from(&f.keep_going_says);
        }
    }
}

fn font(ui: &mut Ui, divider: f32) {
    let fonts = {
        let mut p = crate::prefs();
        if p.fonts.is_none() && !p.fonts_loading {
            p.fonts_loading = true;
            let proxy = olo_kit::proxy();
            let fonts_proxy = proxy.clone();
            if let Err(error) = std::thread::Builder::new().name("font-families".into()).spawn(move || {
                let names = olo_kit::text_system().monospaced_font_names();
                fonts_proxy.send(crate::FontFamilies(Ok(names.into_iter().map(olo_kit::SharedString::new).collect())));
            }) {
                tracing::warn!("couldn't load installed fonts: {error}");
                proxy.send(crate::FontFamilies(Err(error.to_string())));
            }
        }
        p.fonts.clone()
    };
    let family = ui.s.terminal.font_family.clone();
    let families = fonts.as_ref().and_then(|result| result.as_ref().ok()).cloned().unwrap_or_default();
    let at = if family.is_empty() { 0 } else { families.iter().position(|name| name == &family).map_or(usize::MAX, |i| i + 1) };
    let mut names = Vec::with_capacity(families.len() + 1);
    names.push(olo_kit::tr!("{} (as it comes)", olo_kit::style::MONO_FONT).to_string().into());
    names.extend_from_slice(&families);
    let current = family.clone();
    ui.menu_with_probe(
        "terminal-font-family",
        (names, at),
        |f| f.label("Font:").divider(divider).width(480.0).empty(family.clone()),
        move |s| s.terminal.font_family.clone_from(&current),
        move |s, i| {
            if i == 0 {
                s.terminal.font_family.clear();
            } else if let Some(name) = families.get(i - 1) {
                s.terminal.font_family = name.to_string();
            }
        },
    );
    font_style(ui, divider, &family, matches!(fonts, Some(Ok(_))) && at != usize::MAX);
    match fonts {
        None => ui.note("Loading installed fonts…"),
        Some(Err(error)) => ui.note(olo_kit::tr!("Couldn’t load installed fonts: {}", error)),
        Some(Ok(_)) if at == usize::MAX => ui.note("This font is missing or not monospaced. Choose another font."),
        Some(Ok(_)) => ui.note("Choose a monospaced font. All open terminals follow this setting."),
    }
}

fn font_style(ui: &mut Ui, divider: f32, family: &str, fonts_loaded: bool) {
    let family = if family.is_empty() { olo_kit::style::MONO_FONT } else { family };
    let styles = {
        let mut p = crate::prefs();
        if fonts_loaded && !p.font_styles.contains_key(family) && p.font_styles_loading.insert(family.to_owned()) {
            let family = family.to_owned();
            let proxy = olo_kit::proxy();
            let worker_proxy = proxy.clone();
            let worker_family = family.clone();
            if let Err(error) = std::thread::Builder::new().name("font-styles".into()).spawn(move || {
                let styles = olo_kit::text_system().monospaced_font_styles(&worker_family).map(std::sync::Arc::new).map_err(|error| {
                    tracing::warn!("couldn't load font styles: {error}");
                    error.to_string()
                });
                worker_proxy.send(crate::FontStyles(worker_family, styles));
            }) {
                tracing::warn!("couldn't load font styles: {error}");
                proxy.send(crate::FontStyles(family, Err(error.to_string())));
            }
        }
        p.font_styles.get(family).cloned()
    };
    let saved = ui.s.terminal.font_style.clone();
    let weight = ui.s.terminal.font_weight;
    let catalog = styles.as_ref().and_then(|s| s.as_ref().ok()).cloned();
    let selection = catalog.as_ref().and_then(|c| c.select(&saved, olo_kit::FontWeight(weight as u16 as f32)));
    let at = selection.as_ref().and_then(|chosen| catalog.as_ref()?.styles.iter().position(|s| s == chosen.normal)).unwrap_or(usize::MAX);
    let note = match &styles {
        None if fonts_loaded => Some((olo_kit::tr!("Loading font styles…").to_string(), false)),
        Some(Err(error)) => Some((olo_kit::tr!("Couldn’t load font styles: {}", error).to_string(), true)),
        _ => selection.as_ref().filter(|s| s.missing).map(|s| (olo_kit::tr!("Style missing; using {}.", s.normal.name).to_string(), false)),
    };
    let options: Vec<olo_kit::SharedString> = catalog.as_ref().map(|c| c.styles.iter().map(|s| s.name.clone().into()).collect()).unwrap_or_default();
    let available = selection.is_some();
    ui.row(|ui| {
        let current = saved.clone();
        ui.enabled_if(available, |ui| {
            ui.menu_with_probe(
                "terminal-font-style",
                (options, at),
                |f| f.label("Style:").divider(divider).empty(saved).notify_reselect(true),
                move |s| {
                    s.terminal.font_style.clone_from(&current);
                    s.terminal.font_weight = weight;
                },
                move |s, i| {
                    if let Some(style) = catalog.as_ref().and_then(|c| c.styles.get(i)) {
                        s.terminal.font_style.clone_from(&style.name);
                        s.terminal.font_weight = TermFontWeight::Normal;
                    }
                },
            )
        });
        if let Some((note, problem)) = note {
            let mut text = olo_kit::widgets::StringView::new(note).size(olo_kit::style::DETAIL_SIZE).dim(true).wrap(true);
            if problem {
                text = text.color(olo_kit::style::c(olo_kit::theme::palette().failure));
            }
            ui.add(div().flex_1().min_w_0().child(text));
        }
    });
}

/// Under where the tabs go: the chosen tab in its group's colour.
fn tint_chosen_tab(ui: &mut Ui) {
    ui.check("Fill the chosen tab with its group’s colour", ui.s.terminal.tint_chosen_tab(), |s, v| s.terminal.tint_chosen_tab = Some(v));
    ui.note("In a dimmed shade, so the chosen tab stands out in dark colours. A tab in no group keeps the terminal’s colours.");
}

/// Terminal makes missing folders. A file or a dangling link in their
/// place blocks it. Choose can still open at the nearest real folder.
#[derive(Clone, PartialEq, Eq)]
struct Folder {
    at: PathBuf,
    problem: Option<&'static str>,
}

fn check_folder(path: &Path) -> Folder {
    use std::{ffi::CString, io::ErrorKind, os::unix::ffi::OsStrExt};

    let mut blocked = false;
    if path.is_absolute() {
        for at in path.ancestors() {
            match at.metadata() {
                Ok(m) if m.is_dir() => {
                    let writable = CString::new(at.as_os_str().as_bytes()).is_ok_and(|p| {
                        // SAFETY: p holds the path through the call.
                        unsafe { libc::access(p.as_ptr(), libc::W_OK | libc::X_OK) == 0 }
                    });
                    return Folder { at: at.into(), problem: (blocked || !writable).then_some("The folder can’t be written to.") };
                }
                Err(e) if e.kind() == ErrorKind::NotFound && at.symlink_metadata().is_err_and(|e| e.kind() == ErrorKind::NotFound) => {}
                _ => blocked = true,
            }
        }
    }
    Folder { at: std::env::var_os("HOME").unwrap_or_default().into(), problem: Some("Choose an absolute folder path.") }
}

struct FolderCheck {
    current: Mutex<(PathBuf, Option<Folder>)>,
    check: mpsc::SyncSender<()>,
}

#[cfg(test)]
static PRIVATE_FOLDERS: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// A slow disk needn't hold up typing. Only the latest path matters,
/// with one lookup in progress and at most one more waiting.
fn folder_checked(ui: &mut Ui, path: PathBuf) -> Option<Folder> {
    // The layout lint runs without a home folder of its own.
    #[cfg(test)]
    if !PRIVATE_FOLDERS.load(std::sync::atomic::Ordering::Relaxed) {
        return Some(Folder { at: path, problem: None });
    }
    let panel = ui.cx.messenger();
    let slot = ui.cx.window_state::<Option<Arc<FolderCheck>>>().get_or_insert_with(|| {
        let (check, changes) = mpsc::sync_channel(1);
        let slot = Arc::new(FolderCheck { current: Mutex::new((path.clone(), None)), check });
        let _ = slot.check.try_send(());
        let active = Arc::downgrade(&slot);
        std::thread::spawn(move || {
            let refresh = active.clone();
            let watch = olo_kit::watch::watch_dir_entries([], &[], move |paths| {
                let Some(slot) = refresh.upgrade() else { return };
                let current = slot.current.lock().unwrap();
                // An intermediate file can disappear while the destination
                // stays missing. Terminal can now create the whole path.
                let relevant = |p: &PathBuf| current.0.starts_with(p) && current.1.as_ref().is_none_or(|folder| p.starts_with(&folder.at));
                if paths.iter().any(relevant) {
                    let _ = slot.check.try_send(());
                }
            });
            while changes.recv().is_ok() {
                let Some(slot) = active.upgrade() else { return };
                let path = slot.current.lock().unwrap().0.clone();
                drop(slot);
                if let Some(watch) = &watch {
                    watch.set(path.ancestors().take_while(|p| p.is_absolute() && p.parent().is_some()).map(Path::to_owned));
                }
                let found = check_folder(&path);
                let Some(slot) = active.upgrade() else { return };
                let mut current = slot.current.lock().unwrap();
                if current.0 != path || current.1.as_ref() == Some(&found) {
                    continue;
                }
                current.1 = Some(found);
                drop(current);
                if !panel.send(crate::PanelMsg::Redraw) {
                    return;
                }
            }
        });
        slot
    });
    let mut current = slot.current.lock().unwrap();
    if current.0 != path {
        *current = (path, None);
        let _ = slot.check.try_send(());
    }
    current.1.clone()
}

fn worktrees(ui: &mut Ui) {
    let t = ui.s.terminal.clone();
    ui.bbox("Git Worktrees", |ui| {
        // (In the panel's own face, as every field of Preferences: a
        // folder is chosen and read here, not typed as a command. Opus's
        // look, 2026-11-28: "Use the UI font in both text fields.")
        ui.field("worktrees", &t.worktrees, |f| f.hint("~/worktrees").name("New ones go in"), |s, v| s.terminal.worktrees = v);
        let base = if t.worktrees.is_empty() { "~/worktrees" } else { &t.worktrees };
        let home = PathBuf::from(std::env::var_os("HOME").unwrap_or_default());
        let path = match base.strip_prefix('~') {
            Some(rest) => home.join(rest.trim_start_matches('/')),
            None => PathBuf::from(base),
        };
        let checked = folder_checked(ui, path);
        // The folder chosen in a panel too (Ben, 2026-11-17: "the
        // worktrees location should also have a button to pick the
        // folder"): opened at the one set, or the nearest folder above
        // it that there is.
        let at = checked.as_ref().map(|f| f.at.clone());
        let choose = move |_: &ClickEvent, _: &mut WindowCx| {
            let Some(at) = at.clone() else { return };
            let home = home.clone();
            // (The field shows it: without the keyboard, it follows
            // the setting.)
            olo_kit::file_panel::show("Choose Where Worktrees Go", olo_kit::file_panel::FilePanel::folder(at), move |a| {
                if let olo_kit::file_panel::PanelResult::Chosen(path) = a.result {
                    let folder = tilde(&path, &home);
                    crate::prefs().edit_as("", "Worktrees", move |s| s.terminal.worktrees = folder);
                }
            });
        };
        let enabled = ui.enabled();
        ui.add(
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(m::SPACING))
                .child(div().flex_1().min_w_0().child(ui.control_of("worktrees").label("New ones go in:").divider(100.0)))
                .child(Button::new("Choose…").id("worktrees-choose").enabled(enabled && checked.is_some()).on_click(choose)),
        );
        match checked {
            None => ui.note("Checking…"),
            Some(Folder { problem: Some(why), .. }) => ui.problem_note(why),
            Some(_) => ui.note(olo_kit::tr!("Each repository gets a folder in there: olo’s worktree fix-tabs goes in {}/olo/fix-tabs.", base.trim_end_matches('/'))),
        }
    });
}

fn coding_agents(ui: &mut Ui) {
    let t = ui.s.terminal.clone();
    ui.bbox("Coding Agents", |ui| {
        ui.check("Tell coding agents about the repositories in their tab group", t.agent_context, |s, v| s.terminal.agent_context = v);
        ui.note(
            "Claude Code and Codex started in a tab of a group whose tabs are in more than one repository are told the group’s name and those repositories and worktrees, theirs marked. Codex asks you once to trust Terminal’s hook (/hooks).",
        );
        ui.check("Let coding agents keep their tab’s title current", t.agent_titles, |s, v| s.terminal.agent_titles = v);
        ui.note("Claude Code and Codex get a tool to title their tab with what they’re working on, and are asked to keep it current. They see the tool from their next start.");
        ui.check("Tell coding agents to use Olo’s Agent Screens", t.agent_screens, |s, v| s.terminal.agent_screens = v);
        ui.note("Claude Code and Codex are told, as they start, to test and use desktop apps and web pages on screens of their own that you can watch and take over, never on yours, and how: Olo’s Chrome included, so they never start one on your screen.");
        // What Keep It Going types (Ben, 2026-11-08: "make the keep going
        // message configurable, by default it should be "Please continue"
        // … as well as revert back to the default").
        let default = olo_protocol::TerminalSettings::KEEP_GOING_SAYS;
        let field = ui.field("keep-going-says", &t.keep_going_says, |f| f.hint(default).name("Keep It Going says"), |s, v| s.terminal.keep_going_says = v);
        let changed = t.keep_going_says != default;
        let set_default = ui.edit_click(move |s| s.terminal.keep_going_says = default.into());
        // (The field too: it keeps what's typed while it has the keyboard.)
        let shown = field;
        let use_default = move |e: &ClickEvent, cx: &mut WindowCx| {
            shown.update(cx, |f, cx| f.set_text(default.to_owned(), cx));
            set_default(e, cx);
        };
        let enabled = ui.enabled();
        ui.add(
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(m::SPACING))
                .child(div().flex_1().min_w_0().child(ui.control_of("keep-going-says").label("Keep It Going says:").divider(130.0)))
                .child(Button::new("Use Default").id("keep-going-default").enabled(enabled && changed).on_click(use_default)),
        );
        ui.note("Keep It Going, in a tab’s menu, types this to the coding agent in the tab when it has stopped: after two quiet minutes, at most once an hour. Left empty, it says “Please continue”.");
    });
}

/// `path` as the setting has it: under the home folder, from `~`.
pub(crate) fn tilde(path: &std::path::Path, home: &std::path::Path) -> String {
    match path.strip_prefix(home) {
        Ok(rest) if !home.as_os_str().is_empty() && rest.as_os_str().is_empty() => "~".into(),
        Ok(rest) if !home.as_os_str().is_empty() => format!("~/{}", rest.display()),
        _ => path.display().to_string(),
    }
}

#[cfg(test)]
#[path = "../../../tools/dev/test_dir.rs"]
mod test_dir;

#[cfg(test)]
mod tests {
    use std::path::Path;

    #[test]
    fn worktrees_warn_if_a_file_blocks_a_new_folder() {
        use olo_kit::{WindowOptions, lint};
        use std::{fs, sync::mpsc};

        let mut scratch = None;
        let ran = lint::own_program_with(std::thread::current().name().unwrap(), |child| {
            let home = scratch.insert(super::test_dir::new("worktrees-")).path();
            child.env_clear().env("HOME", home).env("TMPDIR", home).env("XDG_RUNTIME_DIR", home).current_dir(home);
        });
        if ran.is_some() {
            return;
        }
        let _lint = lint::Lint::new();
        super::PRIVATE_FOLDERS.store(true, std::sync::atomic::Ordering::Relaxed);
        fs::write("Work trees", "a file").unwrap();
        let mut settings = olo_protocol::Settings::default();
        settings.terminal.worktrees = "~/Work trees/Projects".into();
        crate::set_for_tests(crate::Prefs { settings: Some(settings.clone()), ..crate::lint::fresh_prefs() });
        let panel = crate::Panel::Terminal;
        let (w, h) = panel.design();
        let window = olo_kit::open_window(WindowOptions::new(panel.window_title(), w, h).fits_content(), move |cx| crate::PanelView::new(panel, settings, cx));
        crate::prefs().windows.push(crate::Shown::Panel(panel, window.clone()));
        window.messenger().send(crate::PanelMsg::Redraw);
        let (tx, rx) = mpsc::channel();
        lint::until_drawn(&window, "the worktree folder check", move |_, cx| {
            let tree = olo_kit::agent::tree(cx);
            let names = tree.nodes.iter().filter_map(|n| n.name.as_deref());
            let blocked = names.clone().any(|n| n == "The folder can’t be written to.");
            if !blocked && !names.clone().any(|n| n.contains("/olo/fix-tabs")) {
                return false;
            }
            tx.send(blocked).is_ok()
        });
        assert!(rx.try_recv().unwrap(), "Terminal can’t create a folder below a file");
        fs::remove_file("Work trees").unwrap();
        lint::until_drawn(&window, "the example for a folder Terminal can create", move |_, cx| {
            olo_kit::agent::tree(cx).nodes.iter().any(|n| n.name.as_deref().is_some_and(|s| s.contains("~/Work trees/Projects/olo/fix-tabs")))
        });
        assert!(!Path::new("Work trees").exists(), "checking the path shouldn’t create it");
        window.close();
    }

    #[test]
    fn appearance_reset_restores_font_without_changing_other_pages() {
        let defaults = olo_protocol::Settings::default();
        let mut settings = defaults.clone();
        settings.terminal.font_family = "DejaVu Sans Mono".into();
        settings.terminal.font_weight = olo_protocol::TermFontWeight::Medium;
        settings.terminal.font_style = "Medium".into();
        settings.terminal.tint_chosen_tab = Some(false);
        settings.terminal.look.text_size = 18.0;
        settings.terminal.worktrees = "/work/trees".into();
        super::reset(super::Page::Appearance, &mut settings, &defaults);
        assert_eq!(settings.terminal.font_family, defaults.terminal.font_family);
        assert_eq!(settings.terminal.font_weight, defaults.terminal.font_weight);
        assert_eq!(settings.terminal.font_style, defaults.terminal.font_style);
        assert_eq!(settings.terminal.tint_chosen_tab, Some(true));
        assert_eq!(settings.terminal.look, defaults.terminal.look);
        assert_eq!(settings.terminal.worktrees, "/work/trees");
    }

    #[test]
    fn a_folder_under_home_is_written_from_the_tilde() {
        let home = Path::new("/home/mira");
        assert_eq!(super::tilde(Path::new("/home/mira/src/trees"), home), "~/src/trees");
        assert_eq!(super::tilde(Path::new("/home/mira"), home), "~");
        assert_eq!(super::tilde(Path::new("/srv/trees"), home), "/srv/trees");
        assert_eq!(super::tilde(Path::new("/home/mirabel/trees"), home), "/home/mirabel/trees");
        assert_eq!(super::tilde(Path::new("/srv/trees"), Path::new("")), "/srv/trees");
    }
}
