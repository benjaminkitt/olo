//! A menu belongs to the windows that were there when it opened. A
//! change of focus cannot redirect an edit to a different document.

use std::{
    os::unix::fs::PermissionsExt,
    sync::atomic::{AtomicBool, Ordering},
};

use olo_kit::{
    app_kit::pool,
    commands::{self, InWindow},
    window_actions::{Activation, Authoring},
};

use super::*;

pub(super) const CREATE: &str = "otalk-new-app";

pub(super) fn app_name(app: &str, entry: Option<&DesktopEntry>, windows: &[WindowInfo]) -> (String, Option<String>) {
    if entry.is_none() && Authoring::supports(app) {
        // A private otalk window publishes only its manifest title. The
        // custom name belongs to this window alone.
        // Restoring the Source or Access window first must not rename
        // the app. Use the shorter title only if a sibling publishes it.
        let mut titles = windows.iter().filter(|w| w.app_id == app).map(|w| w.title.trim()).filter(|t| !t.is_empty());
        let mut title = titles.next().unwrap_or("otalk");
        for sibling in titles {
            if title.strip_prefix(sibling).is_some_and(|tail| tail.starts_with(" · ")) {
                title = sibling;
            }
        }
        return (Authoring::display_name(title), Some("application".into()));
    }
    olo_xdg::apps::app_name(app, entry)
}

// The compositor names a window by id. The kit names it by the program
// and its Wayland surface. Either number can be reused after a close.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Window {
    id: u64,
    pid: u32,
    surface: u32,
    app: String,
}

impl Window {
    fn of(w: &WindowInfo) -> Option<Self> {
        if !Authoring::supports(&w.app_id) || w.unplaced {
            return None;
        }
        let pid = u32::try_from(w.pid?).ok()?;
        let surface = w.surface?;
        (pid != 0 && surface != 0).then(|| Self { id: w.id, pid, surface, app: w.app_id.clone() })
    }

    fn matches(&self, w: &WindowInfo) -> bool {
        w.id == self.id && w.app_id == self.app && w.pid.and_then(|pid| u32::try_from(pid).ok()) == Some(self.pid) && w.surface == Some(self.surface) && !w.unplaced
    }

    fn present(&self, windows: &[WindowInfo]) -> bool {
        windows.iter().any(|w| self.matches(w))
    }
}

fn windows() -> Vec<WindowInfo> {
    let Ok(mut server) = Client::connect_until(Instant::now() + Duration::from_millis(400)) else { return Vec::new() };
    match server.request(&Request::ListWindows) {
        Ok(Reply::Windows { windows }) => windows,
        _ => Vec::new(),
    }
}

#[derive(Default)]
pub(super) struct Recent(Vec<Window>);

impl Recent {
    pub(super) fn observe(&mut self, windows: &[WindowInfo]) {
        self.0.retain(|w| w.present(windows));
        if let Some(w) = windows.iter().find(|w| w.focused)
            && self.0.first().is_none_or(|latest| !latest.matches(w))
            && let Some(focused) = Window::of(w)
        {
            self.0.retain(|w| w != &focused);
            self.0.insert(0, focused);
        }
    }

    fn ordered<'a>(&self, windows: impl Iterator<Item = &'a WindowInfo>) -> Vec<Window> {
        let mut selected: Vec<_> = windows.filter_map(Window::of).collect();
        selected.sort_by_key(|w| self.0.iter().position(|other| other == w).unwrap_or(usize::MAX));
        selected
    }
}

#[derive(Clone)]
pub(super) struct Target {
    window: Window,
    actions: Authoring,
    pub(super) new_window: bool,
    title: String,
}

impl Target {
    pub(super) fn append(&self, menu: Menu) -> Menu {
        self.actions.append(menu, Some(&self.title))
    }

    fn invoke(&self, command: &str, access: &OTalk, activation: Option<Activation>) {
        let activation = activation.and_then(Activation::wait);
        // Listing the windows can outlast a settings change.
        if !self.window.present(&windows()) || !access.enabled() {
            return;
        }
        if command == "new-window" && self.new_window {
            let _ = commands::invoke_window(self.window.pid, self.window.surface, command);
        } else {
            self.actions.invoke_with_activation(command, activation);
        }
    }
}

#[derive(Default)]
struct Answers {
    public: Vec<Window>,
    private: Vec<Window>,
    target: Option<Target>,
}

impl Answers {
    fn read(candidates: Vec<Window>, create: bool, cancel: &AtomicBool, access: &OTalk) -> Self {
        if !access.enabled() {
            return Self::default();
        }
        let current = windows();
        let mut answers = Self::default();
        for candidate in candidates {
            if cancel.load(Ordering::Acquire) || !access.enabled() {
                break;
            }
            let Some(w) = current.iter().find(|w| candidate.matches(w)) else { continue };
            if let InWindow::Done(menus) = commands::menus_window(candidate.pid, candidate.surface)
                && menus.app_id == candidate.app
            {
                answers.record(candidate, w, &menus.entries, create);
                if create && answers.target.is_some() {
                    break;
                }
            }
        }
        answers
    }

    fn record(&mut self, candidate: Window, w: &WindowInfo, entries: &[commands::Entry], create: bool) {
        if entries.is_empty() {
            self.private.push(candidate);
            return;
        }
        self.public.push(candidate.clone());
        if self.target.is_none()
            && let Some(actions) = Authoring::from_entries(candidate.pid, candidate.surface, &candidate.app, entries)
            && (!create || actions.can_create())
        {
            let new_window = entries.iter().any(|e| e.command == "new-window" && e.enabled);
            let title = w.name.as_ref().unwrap_or(&w.title).replace(['\n', '\r'], " ");
            self.target = Some(Target { window: candidate, actions, new_window, title });
        }
    }

    fn team(self, team: &mut Team, current: &[WindowInfo], access: &OTalk) -> Option<Target> {
        // This also covers titles in Show on AirPlay. A missing reply
        // gives us no permission to show a custom name or emoji.
        let current = if access.enabled() { current } else { &[] };
        for w in &mut team.windows {
            if self.public.iter().any(|window| window.matches(w) && window.present(current)) {
                w.title = w.title.replace(['\n', '\r'], " ");
                w.name = w.name.take().map(|s| s.replace(['\n', '\r'], " "));
                continue;
            }
            w.name = None;
            w.emoji = None;
            w.title = if self.private.iter().any(|window| window.matches(w)) { olo_kit::tr!("Private Window") } else { olo_kit::tr!("Window") }.into();
        }
        self.target.filter(|t| t.window.present(current))
    }

    fn launch(self, fallback: Option<PathBuf>) -> Option<Launch> {
        // If the active app disappeared or failed to answer, do not
        // silently switch the request to a different profile.
        if self.public.is_empty() && self.private.is_empty() {
            return None;
        }
        self.target.map(Launch::Active).or_else(|| fallback.map(Launch::Pilot))
    }
}

// A slow window must not hold up the ordinary Show, Hide and Close
// commands. Give them a menu without private names if the read times out.
type Show = Box<dyn FnOnce(Answers, OTalk, &mut Cx<BarView>)>;

pub(super) struct Lookup {
    access: OTalk,
    stop: Arc<AtomicBool>,
    timer: olo_kit::TimerId,
    open: Show,
}

impl BarView {
    pub(super) fn check_otalk(&mut self, cx: &mut Cx<Self>) {
        if self.lookup.as_ref().is_some_and(|query| !query.access.enabled()) {
            self.cancel_lookup(cx);
        }
        if self.otalk_menu.as_ref().is_some_and(|(access, _)| !access.enabled())
            && let Some((_, popup)) = self.otalk_menu.take()
        {
            self.open = None;
            popup.update(cx, |menu, cx| menu.close(cx));
        }
    }

    pub(super) fn cancel_lookup(&mut self, cx: &mut Cx<Self>) {
        if let Some(query) = self.lookup.take() {
            query.stop.store(true, Ordering::Release);
            cx.cancel(query.timer);
            self.open = None;
            cx.invalidate();
        }
    }

    fn finish_lookup(&mut self, token: &Arc<AtomicBool>, answers: Answers, cx: &mut Cx<Self>) {
        if self.lookup.as_ref().is_some_and(|q| Arc::ptr_eq(&q.stop, token))
            && let Some(query) = self.lookup.take()
        {
            query.stop.store(true, Ordering::Release);
            cx.cancel(query.timer);
            self.open = None;
            cx.invalidate();
            if query.access.enabled() {
                (query.open)(answers, query.access, cx);
            }
        }
    }
}

fn lookup(cx: &mut WindowCx, view: &ViewRef<BarView>, key: String, candidates: Vec<Window>, create: bool, access: OTalk, open: impl FnOnce(Answers, OTalk, &mut Cx<BarView>) + 'static) {
    view.update(cx, move |bar, cx| {
        bar.cancel_lookup(cx);
        let stop = Arc::<AtomicBool>::default();
        let waiting = stop.clone();
        let timer = cx.after_do(Duration::from_millis(500), move |bar, cx| bar.finish_lookup(&waiting, Answers::default(), cx));
        bar.lookup = Some(Lookup { access: access.clone(), stop: stop.clone(), timer, open: Box::new(open) });
        bar.open = Some(key.into());
        cx.invalidate();
        let to = cx.doer();
        pool::run(move || {
            let answers = Answers::read(candidates, create, &stop, &access);
            if !stop.load(Ordering::Acquire) {
                to.run(move |bar, cx| bar.finish_lookup(&stop, answers, cx));
            }
        })
        .detach();
    });
}

pub(super) fn team_menu(cx: &mut WindowCx, view: &ViewRef<BarView>, model: &Model, key: &str, r: Bounds<Pixels>, team: &Team) {
    if !Authoring::supports(team.app_id()) || team.windows.is_empty() {
        return show_team(cx, view, model, key, r, team, None);
    }
    let access = model.read().launchers.access();
    if !access.enabled() {
        // Without a reply from the window, keep its private names out of
        // the ordinary Show, Hide, Close and Quit menu.
        let mut team = team.clone();
        let _ = Answers::default().team(&mut team, &[], &access);
        return show_team(cx, view, model, key, r, &team, None);
    }
    let candidates = model.read().recent.ordered(team.windows.iter());
    let (mut team, key, model) = (team.clone(), key.to_owned(), model.clone());
    lookup(cx, view, key.clone(), candidates, false, access, move |answers, access, cx| {
        let target = answers.team(&mut team, &model.read().windows, &access).map(|target| (access, target));
        let view = cx.view_ref();
        show_team(cx, &view, &model, &key, r, &team, target);
    });
}

fn show_team(cx: &mut WindowCx, view: &ViewRef<BarView>, model: &Model, key: &str, r: Bounds<Pixels>, team: &Team, target: Option<(OTalk, Target)>) {
    let menu = model.read().team_menu(team, target.as_ref().map(|(_, target)| target));
    let (model, team_key) = (model.clone(), team.key.clone());
    let drawn: Vec<u64> = team.windows.iter().map(|w| w.id).collect();
    open_menu_for(cx, view, key, r, menu, target.as_ref().map(|(access, _)| access.clone()), move |cmd, cx| {
        if cmd.starts_with("authoring:") || (cmd == "new-window" && target.is_some()) {
            if let Some((access, target)) = target.clone() {
                let activation = target.actions.activation(cmd, cx);
                let cmd = cmd.to_owned();
                pool::run(move || target.invoke(&cmd, &access, activation)).detach();
            }
        } else {
            model.update(|d| d.team_command(&team_key, cmd, &drawn));
        }
    });
}

pub(super) fn pilot() -> Option<PathBuf> {
    olo_xdg::find_program(olo_xdg::experimental::otalk_program()).filter(|path| path.is_absolute() && path.metadata().is_ok_and(|m| m.permissions().mode() & 0o111 != 0))
}

enum Launch {
    Active(Target),
    Pilot(PathBuf),
}

impl Launch {
    fn start(&self, access: &OTalk) {
        match self {
            Self::Active(target) => target.invoke("authoring:otalk-new-app", access, None),
            Self::Pilot(path) if pilot().as_ref() == Some(path) && access.enabled() => {
                if let Err(e) = olo_xdg::open::spawn(&[path.clone().into_os_string(), "new-app".into()]) {
                    tracing::warn!("launch otalk: {e}");
                }
            }
            Self::Pilot(_) => {}
        }
    }
}

fn front(model: &Model) -> (OTalk, Vec<Window>, Option<PathBuf>) {
    let d = model.read();
    creation_source(&d.launchers, &d.recent, &d.windows, d.focused_window())
}

fn creation_source(launchers: &Launchers, recent: &Recent, windows: &[WindowInfo], focused: Option<u64>) -> (OTalk, Vec<Window>, Option<PathBuf>) {
    let access = launchers.access();
    if !access.enabled() {
        return (access, Vec::new(), None);
    }
    let app = focused.and_then(|id| windows.iter().find(|w| w.id == id && Authoring::supports(&w.app_id)));
    let windows = app.map_or_else(Vec::new, |active| recent.ordered(windows.iter().filter(|w| w.app_id == active.app_id)));
    (access, windows, launchers.installed.otalk.clone())
}

pub(super) fn new_app(model: &Model) -> bool {
    let (access, windows, fallback) = front(model);
    if windows.is_empty() && fallback.is_none() {
        return false;
    }
    pool::run(move || {
        let launch = if windows.is_empty() { fallback.map(Launch::Pilot) } else { Answers::read(windows, true, &AtomicBool::new(false), &access).launch(fallback) };
        if let Some(launch) = launch {
            launch.start(&access);
        }
    })
    .detach();
    true
}

pub(super) fn olo_footer(menu: Menu, create: Option<&OTalk>) -> Menu {
    if create.is_some_and(OTalk::enabled) { menu.separator().item("New App…", CREATE).icon("application") } else { menu }
}

pub(super) fn olo_menu(cx: &mut WindowCx, view: &ViewRef<BarView>, model: &Model, tile: Bounds<Pixels>, display: Option<String>, mode: WindowingMode) {
    let (access, windows, fallback) = front(model);
    if windows.is_empty() {
        return show_olo(cx, view, model, tile, display, mode, fallback.map(|path| (access, Launch::Pilot(path))));
    }
    let model = model.clone();
    lookup(cx, view, "tile".into(), windows, true, access, move |answer, access, cx| {
        let launch = answer.launch(fallback).map(|launch| (access, launch));
        let view = cx.view_ref();
        show_olo(cx, &view, &model, tile, display, mode, launch);
    });
}

fn show_olo(cx: &mut WindowCx, view: &ViewRef<BarView>, model: &Model, tile: Bounds<Pixels>, display: Option<String>, mode: WindowingMode, launch: Option<(OTalk, Launch)>) {
    let (menu, home, access) = model.update(|d| {
        d.menu_output = display;
        d.menu_workspace = None;
        let access = d.launchers.access();
        (d.olo_menu(mode, launch.as_ref().map(|(a, _)| a)), d.home.clone(), access.enabled().then_some(access))
    });
    let model = model.clone();
    let launch = launch.map(|(access, launch)| (access, Arc::new(launch)));
    open_menu_for(cx, view, "tile", tile, menu, access, move |cmd, cx| {
        if cmd == CREATE {
            if let Some((access, launch)) = launch.clone() {
                pool::run(move || launch.start(&access)).detach();
            }
        } else if let Some(selection) = cmd.strip_prefix("home:") {
            home.open(selection);
        } else {
            run(&model, cmd, cx);
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    const APP: &str = "olo.otalk.0123456789abcdef01234567";

    fn window(id: u64, title: &str) -> WindowInfo {
        serde_json::from_value(serde_json::json!({
            "id": id, "app_id": APP, "title": title, "pid": 32, "surface": 100 + id,
            "workspace": 0, "minimized": false, "focused": false
        }))
        .unwrap()
    }

    fn entry(command: &str) -> commands::Entry {
        commands::Entry { path: vec![], label: command.into(), command: command.into(), keys: None, enabled: true, checked: false }
    }

    fn team(windows: &[WindowInfo]) -> Team {
        Team { name: "Hours".into(), icon: None, key: APP.into(), windows: windows.to_vec() }
    }

    fn enabled() -> Launchers {
        let mut apps = Launchers::default();
        apps.set_otalk(true);
        apps
    }

    #[test]
    fn the_app_row_prefers_its_entry_then_its_own_title() {
        let mut w = window(1, "Hours");
        w.name = Some("Personal diary".into());
        let windows = [window(2, "Hours · Source"), w];
        assert_eq!(app_name(APP, None, &windows), ("Hours".into(), Some("application".into())));
        let custom = [window(3, "Family · Trips"), window(4, "Family · Trips · Source")];
        assert_eq!(app_name(APP, None, &custom).0, "Family · Trips");
        let installed = DesktopEntry { name: "Timesheet".into(), icon: Some("calendar".into()), ..Default::default() };
        assert_eq!(app_name(APP, Some(&installed), &windows), ("Timesheet".into(), Some("calendar".into())));
        assert_eq!(app_name("olo.otalk.new-app", None, &windows), olo_xdg::apps::app_name("olo.otalk.new-app", None));
    }

    #[test]
    fn the_last_public_window_owns_the_rule_menu_even_after_focus_moves() {
        let mut windows = [window(1, "Today"), window(2, "Week"), window(3, "Private notes")];
        windows[2].name = Some("Personal".into());
        windows[2].emoji = Some("🔒".into());
        let mut recent = Recent::default();
        for i in [0, 1, 2] {
            windows[i].focused = true;
            recent.observe(&windows);
            windows[i].focused = false;
        }
        let mut answers = Answers::default();
        for candidate in recent.ordered(windows.iter()) {
            let w = windows.iter().find(|w| candidate.matches(w)).unwrap();
            let entries = [entry("new-window"), entry("otalk-ask"), entry("otalk-rule:week"), entry(CREATE)];
            answers.record(candidate, w, if w.id == 3 { &[] } else { &entries }, false);
        }
        let mut shown = team(&windows);
        windows[0].focused = true;
        recent.observe(&windows);
        let target = answers.team(&mut shown, &windows, &enabled().access()).unwrap();
        assert_eq!((target.actions.pid(), target.actions.surface()), (32, 102));
        assert!(target.new_window && target.actions.can_create());
        assert_eq!(shown.windows[2].title, olo_kit::tr!("Private Window"));
        assert!(shown.windows[2].emoji.is_none() && shown.windows[2].name.is_none());
        let menu = target.append(Menu::new("Hours").item("Move All", "move")).separator().item("Close All", "close-all");
        let Some(MenuItem::Submenu(changes)) = menu.items.get(2) else { panic!("Expected Change App") };
        assert_eq!(changes.title, olo_kit::tr!("Change App"));
        assert!(changes.items.iter().any(|item| matches!(item, MenuItem::Submenu(s) if s.detail.as_ref().is_some_and(|title| title == "Week"))));
        assert!(!menu.items.iter().any(|item| matches!(item, MenuItem::Action(a) if a.command.contains(CREATE))));
        assert!(matches!(menu.items.last(), Some(MenuItem::Action(a)) if a.command == "close-all"));
    }

    #[test]
    fn a_closed_or_replaced_window_cannot_receive_the_selection() {
        let original = window(1, "Week");
        let selected = Window::of(&original).unwrap();
        let mut other = window(2, "Another");
        other.surface = original.surface;
        assert!(!selected.present(&[other]));
        let mut moved = original.clone();
        moved.pid = Some(99);
        assert!(!selected.matches(&moved));
        moved = original.clone();
        moved.surface = Some(88);
        assert!(!selected.matches(&moved));
        moved = original.clone();
        moved.app_id = "olo.tracker".into();
        assert!(!selected.matches(&moved));
        assert!(Window::of(&moved).is_none());
        let mut answers = Answers::default();
        answers.record(selected, &original, &[entry("otalk-source")], false);
        let mut shown = team(&[original]);
        assert!(answers.team(&mut shown, &[], &enabled().access()).is_none());
        assert_eq!(shown.windows[0].title, olo_kit::tr!("Window"));
    }

    #[test]
    fn private_and_unanswered_windows_offer_no_authoring() {
        crate::test_language::in_language("de", || {
            let windows = [window(1, "Private notes"), window(2, "No reply"), window(3, "Save")];
            let mut answers = Answers::default();
            answers.record(Window::of(&windows[0]).unwrap(), &windows[0], &[], false);
            answers.record(Window::of(&windows[2]).unwrap(), &windows[2], &[entry("undo")], false);
            let mut shown = team(&windows);
            assert!(answers.team(&mut shown, &windows, &enabled().access()).is_none());
            // Only the placeholders belong to Deskbar. The public title is app data.
            assert_eq!(shown.windows.iter().map(|w| w.title.as_str()).collect::<Vec<_>>(), ["Privates Fenster", "Fenster", "Save"]);
        });
    }

    #[test]
    fn a_late_reply_cannot_put_change_app_back_in_the_window_menu() {
        let mut apps = enabled();
        let previous = apps.access();
        let mut w = window(1, "Timesheet");
        w.name = Some("Week".into());
        let windows = [w];
        let answer = || {
            let mut answers = Answers::default();
            answers.record(Window::of(&windows[0]).unwrap(), &windows[0], &[entry("new-window"), entry("otalk-source")], false);
            answers
        };
        apps.set_otalk(false);
        apps.set_otalk(true);
        let mut shown = team(&windows);
        assert!(answer().team(&mut shown, &windows, &previous).is_none());
        assert_eq!(shown.windows[0].id, 1);
        assert_eq!(shown.windows[0].title, olo_kit::tr!("Window"));
        assert!(shown.windows[0].name.is_none());
        let mut shown = team(&windows);
        let current = answer().team(&mut shown, &windows, &apps.access()).unwrap();
        assert!(current.new_window);
        assert!(current.append(Menu::new("Hours")).items.iter().any(|i| matches!(i, MenuItem::Submenu(m) if m.title == olo_kit::tr!("Change App"))));
    }

    #[test]
    fn new_app_needs_a_current_opt_in_even_with_a_host_and_a_focused_window() {
        let original = Menu::new("Olo").item("About Olo Desktop", "about");
        let mut launchers = Launchers::default();
        let host = PathBuf::from("/test/otalk");
        launchers.installed.otalk = Some(host.clone());
        let windows = [window(1, "Hours")];
        let source = |apps: &Launchers| creation_source(apps, &Recent::default(), &windows, Some(1));
        let (off, candidates, fallback) = source(&launchers);
        assert!(candidates.is_empty() && fallback.is_none());
        assert_eq!(olo_footer(original.clone(), Some(&off)), original);

        assert!(launchers.set_otalk(true));
        let (active, candidates, fallback) = source(&launchers);
        assert_eq!(candidates, [Window::of(&windows[0]).unwrap()]);
        assert_eq!(fallback, Some(host));
        let menu = olo_footer(original.clone(), Some(&active));
        assert!(matches!(&menu.items[..], [MenuItem::Action(first), MenuItem::Separator, MenuItem::Action(next)] if first.command == "about" && next.command == CREATE));
        assert_eq!(olo_footer(original.clone(), None), original);

        // A menu reply from before the switch cannot offer New App again.
        assert!(launchers.set_otalk(false));
        assert!(launchers.set_otalk(true));
        assert_eq!(olo_footer(original.clone(), Some(&active)), original);
        assert!(source(&launchers).0.enabled());
    }

    #[test]
    fn new_app_keeps_the_active_profile_and_does_not_retry_a_vanished_window() {
        let pilot = Some(PathBuf::from("/test/otalk"));
        assert!(Answers::default().launch(pilot.clone()).is_none());
        let w = window(2, "Hours");
        let mut answers = Answers::default();
        answers.record(Window::of(&w).unwrap(), &w, &[entry(CREATE)], true);
        assert!(matches!(answers.launch(pilot.clone()), Some(Launch::Active(t)) if t.window.id == 2));
        let mut private = Answers::default();
        private.record(Window::of(&w).unwrap(), &w, &[], true);
        assert!(matches!(private.launch(pilot), Some(Launch::Pilot(_))));
    }
}
