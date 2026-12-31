//! Activity as a child of a trusted window. The owner chooses the order
//! and current page. Samples, process identities and actions stay here.

use std::{
    any::Any,
    path::PathBuf,
    sync::atomic::{AtomicU64, Ordering},
};

use olo_kit::{
    Cx, Element, IntoElement as _, Menu, Messenger, WindowHandle, agent,
    app_access::RememberedAccess,
    metrics as m,
    widgets::{Alert, EmptyState, StringView, alert::open_protected_alert_over},
};

use crate::{Activity, Hub, Msg, Receivers, Section, Settings, Shared, helper, pollers, sample};

const LIVE: &str = "activity:live";
const LIVE_LABEL: &str = "Live process monitoring";

/// An inspector or a worker can outlive the view that asked for it.
/// Its messages belong to that view alone, even after a new one opens.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub(super) enum Route {
    Standalone,
    Live(u64),
    Example,
}

impl Route {
    // The same view may start a fresh session after permission is revoked.
    // Replies from its previous sampler and dialogs belong to the old one.
    pub(super) fn for_session(self, message: Msg) -> Msg {
        match self {
            Self::Live(id) => Msg::ForSession(id, Box::new(message)),
            _ => message,
        }
    }

    pub(super) fn send(self, message: Msg) {
        match self {
            Self::Standalone => crate::tell(message),
            Self::Live(_) => olo_kit::proxy().send(Event::Message(self, Box::new(message))),
            Self::Example => {}
        }
    }

    pub(super) fn can_act(self) -> bool {
        match self {
            Self::Standalone => true,
            Self::Live(_) => !agent::invoking(),
            Self::Example => false,
        }
    }

    pub(super) fn allows(self, command: &str) -> bool {
        self.can_act()
            || matches!(command, "tree" | "smooth" | "find" | "add-graph" | "close")
            || matches!(command.split_once(':'), Some(("section" | "span" | "interval" | "select" | "toggle" | "remove-graph", _)))
            || command == "inspect-process"
            || self == Self::Example && command.starts_with("inspect:")
    }

    // A command for an inspector must belong to its own current process
    // menu. The Inspect Parent button sends its request directly.
    pub(super) fn inspector_command(self, command: &str, menus: &[Menu]) -> bool {
        (self != Self::Example || command == "close") && self.allows(command) && menus.iter().any(|m| m.find_action(command).is_some_and(|a| a.enabled))
    }

    /// Resolve and start the trusted helper off the application looper.
    /// Publish its handle before forwarding anything it says.
    pub(super) fn request_helper(self, stop: std::sync::Arc<std::sync::atomic::AtomicBool>) {
        let started = std::thread::Builder::new().name("activity-helper".into()).spawn(move || match helper::Helper::open(helper::way(), Some(&stop)) {
            Ok((child, stdout)) => {
                olo_kit::proxy().send(Event::Helper(self, Ok(child)));
                helper::Helper::read(stdout, |m| self.send(Msg::Helper(m)));
            }
            Err(error) => olo_kit::proxy().send(Event::Helper(self, Err(error))),
        });
        if let Err(error) = started {
            olo_kit::proxy().send(Event::Helper(self, Err(error)));
        }
    }
}

/// The OTalk window's application ID already distinguishes profiles.
pub(super) fn preferences() -> PathBuf {
    let id: String = olo_kit::app_id().chars().filter(|c| c.is_ascii_alphanumeric() || *c == '.').collect();
    olo_xdg::config_dir().join(format!("activity-{id}.json"))
}

pub(super) struct MonitorTarget {
    pub(super) view: Messenger<Msg>,
    remembered: RememberedAccess,
    epoch: u64,
}

impl MonitorTarget {
    fn current(&self) -> bool {
        self.remembered.epoch(LIVE) == self.epoch
    }
}

struct Attachment {
    shared: Shared,
    control: sample::Control,
    receivers: Receivers,
    target: MonitorTarget,
}

enum Event {
    Open(Box<Attachment>),
    Message(Route, Box<Msg>),
    Helper(Route, std::io::Result<helper::Helper>),
    Close(Route),
}

/// Receives Activity's messages on the application looper. Creating it
/// starts no workers. Each live child has its own permission lifetime.
#[derive(Default)]
pub struct HostedActivity {
    windows: std::collections::HashMap<Route, Hub>,
}

impl HostedActivity {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn accepts(message: &(dyn Any + Send)) -> bool {
        message.is::<Event>() || message.is::<Msg>()
    }

    pub fn message(&mut self, message: Box<dyn Any + Send>) {
        let event = match message.downcast::<Event>() {
            Ok(event) => *event,
            Err(message) => {
                // A save error from the shared supervisor settings panel.
                if let Some(Msg::Alert(text)) = message.downcast_ref::<Msg>()
                    && let Some(hub) = self.windows.values().next()
                {
                    hub.alert(text.clone());
                }
                return;
            }
        };
        match event {
            Event::Open(attachment) => {
                let Attachment { shared, control, receivers, target } = *attachment;
                if control.stopped.load(Ordering::Acquire) || !target.current() || !matches!(shared.route, Route::Live(_)) {
                    return;
                }
                self.end(shared.route);
                let mut hub = Hub::start(shared, control, receivers);
                hub.attached = Some(target);
                self.windows.insert(hub.shared.route, hub);
            }
            Event::Message(route, message) => {
                if let Some(hub) = self.live(route) {
                    hub.receive(*message);
                }
            }
            Event::Helper(route, result) => {
                let Some(hub) = self.live(route) else { return };
                match result {
                    Ok(helper) => hub.helper = Some(helper),
                    Err(error) => {
                        hub.heard(None);
                        hub.alert(olo_kit::tr!("Full access couldn’t be asked for. {}", error));
                    }
                }
            }
            Event::Close(route) => {
                self.end(route);
            }
        }
    }

    // A worker or an inspector can reply before the host has forwarded
    // a revocation to its view. Check here before handling that reply.
    fn live(&mut self, route: Route) -> Option<&mut Hub> {
        let hub = self.windows.get(&route)?;
        if hub.control.stopped.load(Ordering::Acquire) || hub.attached.as_ref().is_none_or(|target| !target.current()) {
            self.end(route);
            return None;
        }
        self.windows.get_mut(&route)
    }

    fn end(&mut self, route: Route) {
        if let Some(hub) = self.windows.remove(&route) {
            hub.control.stopped.store(true, Ordering::Release);
            for (_, inspector) in hub.inspectors {
                inspector.close();
            }
        }
    }
}

impl Drop for HostedActivity {
    fn drop(&mut self) {
        while let Some(route) = self.windows.keys().copied().next() {
            self.end(route);
        }
    }
}

pub(super) struct Browser {
    pub(super) card_scrolls: Vec<olo_kit::ScrollHandle>,
    pub(super) tree: Option<std::sync::Arc<olo_kit::parts::Part>>,
    receivers: Option<Receivers>,
    remembered: RememberedAccess,
    epoch: u64,
    app: String,
    prompt: Option<WindowHandle<Alert>>,
    loading: bool,
    unavailable: bool,
    requested: Option<Section>,
    order: Vec<Section>,
    pub(super) examples: Vec<(crate::Id, WindowHandle<crate::inspector::Inspector>)>,
}

fn section(name: &str) -> Option<Section> {
    Section::ALL.into_iter().find(|s| s.name().eq_ignore_ascii_case(name))
}

impl Browser {
    fn ask_to_monitor(&mut self, parent: olo_kit::WindowId, reply: impl Fn(Option<usize>) + Send + Sync + 'static) {
        let once = [olo_kit::words::en("Start Monitoring"), "Cancel"];
        let (message, buttons): (String, &[&str]) = if self.remembered.enabled() {
            let question = olo_kit::tr!("“{}” can inspect processes, open files and environment variables your account can read.", self.app);
            (format!("{}\n\n{}", question, olo_kit::tr!("Always Allow applies to all current and future windows of this app.")), &["Allow in This Window", "Always Allow", "Cancel"])
        } else {
            (olo_kit::words::en("Show live activity in this window? Activity can inspect processes, open files and environment variables that your account can read.").into(), &once)
        };
        self.prompt = Some(open_protected_alert_over(parent, "Activity (otalk)", "activity", &message, buttons, reply));
    }

    pub(super) fn order(&self, available: &mut [Section]) {
        available.sort_by_key(|s| self.order.iter().position(|item| item == s).unwrap_or(usize::MAX));
    }
}

impl Activity {
    /// Opening a page never starts monitoring. A person must use Start
    /// Monitoring even when the app has standing permission.
    pub fn embedded(cx: &mut Cx<Self>) -> Self {
        Self::embedded_with_access(cx, RememberedAccess::default(), String::new())
    }

    pub fn embedded_with_access(cx: &mut Cx<Self>, remembered: RememberedAccess, app: String) -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(1);
        let mut view = Self::browser(Route::Live(NEXT.fetch_add(1, Ordering::Relaxed)), cx);
        let browser = view.browser.as_mut().unwrap();
        browser.epoch = remembered.epoch(LIVE);
        browser.remembered = remembered;
        browser.app = app;
        view
    }

    /// Revocation closes the sampler, helper and inspectors through the
    /// same path as closing this view. Keep the app's chosen layout.
    pub fn access_changed(&mut self, cx: &mut Cx<Self>) {
        let Some(browser) = &mut self.browser else { return };
        if !matches!(self.route, Route::Live(_)) {
            return;
        }
        if browser.epoch == browser.remembered.epoch(LIVE) {
            // Another window can grant monitoring without changing the
            // epoch. Once monitoring starts, the prompt is for Full Access.
            if browser.receivers.is_some()
                && browser.remembered.allows(LIVE)
                && let Some(prompt) = browser.prompt.take()
            {
                prompt.close();
            }
            return;
        }
        let mut next = Self::embedded_with_access(cx, browser.remembered.clone(), browser.app.clone());
        let fresh = next.browser.as_mut().unwrap();
        fresh.order = std::mem::take(&mut browser.order);
        fresh.requested = browser.requested;
        fresh.tree = browser.tree.take();
        next.settings.section = self.settings.section;
        if let Some(dialog) = self.tune.take() {
            dialog.close(cx);
        }
        *self = next;
        cx.invalidate();
    }

    /// Fixed local readings for previews and isolated screens.
    pub fn example(cx: &mut Cx<Self>) -> Self {
        let mut app = Self::browser(Route::Example, cx);
        crate::example::populate(&mut app, cx);
        app
    }

    fn browser(route: Route, cx: &mut Cx<Self>) -> Self {
        let settings = Settings { ask_full_access: false, helper_available: Some(false), ..Default::default() };
        let control = sample::Control::new(settings.interval_ms);
        let (pollers, receivers) = pollers();
        let mut app = Self::new(Shared::new(settings, route), control, Default::default(), pollers, cx);
        let receivers = (route != Route::Example).then_some(receivers);
        app.browser = Some(Browser {
            card_scrolls: Vec::new(),
            tree: None,
            receivers,
            remembered: Default::default(),
            epoch: 0,
            app: String::new(),
            prompt: None,
            loading: false,
            unavailable: false,
            requested: None,
            order: Vec::new(),
            examples: Vec::new(),
        });
        app
    }

    pub(super) fn example_data(&self) -> bool {
        self.route == Route::Example
    }

    pub(super) fn example_label(&self) -> Option<Element> {
        self.example_data().then(|| StringView::new("Example data").small(true).cut(true).centred(true).height(m::LABEL_ROW).into_element())
    }

    pub(super) fn waiting_for_start(&self) -> bool {
        self.browser.as_ref().is_some_and(|b| b.receivers.is_some())
    }

    pub(super) fn start_panel(&self, cx: &mut Cx<Self>) -> Option<Element> {
        let browser = self.browser.as_ref()?;
        if !self.sources.is_empty() {
            return None;
        }
        if browser.loading || browser.receivers.is_none() {
            return Some(EmptyState::new("Reading activity…").into_element());
        }
        let mut panel = EmptyState::new("Monitoring is off")
            .compact(f32::from(cx.viewport_size().height) < 300.)
            .icon("activity")
            .detail("Activity will show running processes, their commands and the resources they use.");
        if !cfg!(test) && !browser.unavailable && std::env::var_os("OLO_SCREEN").is_none() {
            panel = panel.action(
                "Start Monitoring…",
                cx.listener(|a: &mut Self, _, cx| {
                    a.access_changed(cx);
                    let Some(browser) = a.browser.as_mut() else { return };
                    if browser.loading || browser.receivers.is_none() || browser.prompt.is_some() || agent::invoking() || !cx.is_window_active() {
                        return;
                    }
                    if browser.remembered.allows(LIVE) {
                        a.prepare_monitoring(false, cx);
                        return;
                    }
                    let route = a.route;
                    let reply = cx.messenger();
                    browser.ask_to_monitor(cx.window_id(), move |choice| {
                        reply.send(route.for_session(Msg::MonitoringApproved(choice)));
                    });
                }),
            );
        } else {
            panel = panel.detail("Open Activity Monitor on your desktop to read live data.");
        }
        Some(panel.into_element())
    }

    pub(super) fn monitoring_approved(&mut self, choice: Option<usize>, cx: &mut Cx<Self>) {
        let Some(browser) = self.browser.as_mut() else { return };
        if browser.receivers.is_none() || browser.prompt.take().is_none() || cfg!(test) {
            return;
        }
        let enabled = browser.remembered.enabled();
        match choice {
            Some(0) => self.prepare_monitoring(false, cx),
            Some(1) if enabled => self.prepare_monitoring(true, cx),
            _ => {}
        }
    }

    fn prepare_monitoring(&mut self, persist: bool, cx: &mut Cx<Self>) {
        let Some(browser) = self.browser.as_mut() else { return };
        browser.loading = true;
        let remembered = browser.remembered.clone();
        let epoch = browser.epoch;
        let route = self.route;
        let stopped = self.control.stopped.clone();
        cx.invalidate();
        cx.work(
            move || {
                if !olo_system::env::at_the_computer() || stopped.load(Ordering::Acquire) || remembered.epoch(LIVE) != epoch {
                    return Ok(None);
                }
                if persist {
                    remembered.remember_at(LIVE, LIVE_LABEL, epoch)?;
                }
                let mut settings = olo_kit::store::load::<Settings>(&preferences()).map(Settings::migrate).unwrap_or_else(|| Settings { ask_full_access: false, ..Default::default() });
                settings.helper_available = Some(helper::way() == helper::Way::Pkexec);
                Ok(Some(Box::new(settings)))
            },
            move |settings| route.for_session(Msg::Preferences(settings)),
        );
    }

    pub(super) fn start_embedded(&mut self, settings: Result<Option<Box<Settings>>, String>, cx: &mut Cx<Self>) {
        let Some(browser) = self.browser.as_mut().filter(|b| b.loading) else { return };
        browser.loading = false;
        cx.invalidate();
        let settings = match settings {
            Ok(settings) => settings,
            Err(message) => return crate::alert(&message, cx),
        };
        let Some(mut settings) = settings else {
            browser.unavailable = true;
            return;
        };
        let Some(receivers) = browser.receivers.take() else { return };
        settings.section = self.settings.section;
        let search = settings.search.clone();
        self.search.update(cx, |s, cx| s.set_text(search, cx));
        self.settings = *settings;
        let shared = Shared::new(self.settings.clone(), self.route);
        self.clock = shared.clock;
        self.control.interval_ms.store(self.settings.interval_ms, Ordering::Relaxed);
        let target = MonitorTarget { view: cx.messenger(), remembered: browser.remembered.clone(), epoch: browser.epoch };
        olo_kit::proxy().send(Event::Open(Box::new(Attachment { shared, control: self.control.clone(), receivers, target })));
        self.wants_changed();
        if self.settings.ask_full_access && self.settings.can_ask() {
            let route = self.route;
            let prompt = open_protected_alert_over(
                cx.window_id(),
                "Activity (otalk)",
                "authentication",
                olo_kit::words::en("Full access lets Activity inspect and change other users’ processes."),
                &["Get Full Access…", "Cancel"],
                move |choice| {
                    if choice == Some(0) {
                        route.send(Msg::GetAccess(Vec::new()));
                    }
                },
            );
            if let Some(browser) = &mut self.browser {
                browser.prompt = Some(prompt);
            }
        }
    }

    /// The app owns navigation. Unrecognized words are never commands.
    /// Pages missing from the supplied order follow in native order.
    pub fn configure(&mut self, selected: &str, sections: &[String], cx: &mut Cx<Self>) {
        let Some(browser) = &mut self.browser else { return };
        let mut order = Vec::new();
        for name in sections.iter().take(Section::ALL.len()) {
            if let Some(page) = section(name)
                && !order.contains(&page)
            {
                order.push(page);
            }
        }
        if order != browser.order {
            browser.order = order;
            cx.invalidate();
        }
        let chosen = section(selected).unwrap_or_default();
        if browser.requested.replace(chosen) != Some(chosen) && chosen != self.settings.section {
            self.select_section(chosen, false, cx);
        }
    }

    pub fn otalk_menus(&self) -> Vec<Menu> {
        let mut menus = self.menus();
        if self.waiting_for_start() || self.example_data() {
            for menu in &mut menus {
                menu.dim(&|cmd| !matches!(cmd, "close" | "quit") && (self.waiting_for_start() || !self.route.allows(cmd)));
            }
        }
        menus
    }

    /// Only a command from the current native menus can enter here. The
    /// parent owns its window and handles Close and Quit itself.
    pub fn otalk_command(&mut self, cmd: &str, cx: &mut Cx<Self>) -> bool {
        if self.waiting_for_start() || matches!(cmd, "close" | "quit") || !self.route.allows(cmd) {
            return false;
        }
        if !self.otalk_menus().iter().any(|m| m.entries("").entries.iter().any(|item| item.enabled && item.command == cmd)) {
            return false;
        }
        self.run(cmd, cx);
        true
    }
}

impl Drop for Activity {
    fn drop(&mut self) {
        if let Some(browser) = &mut self.browser {
            for (_, inspector) in browser.examples.drain(..) {
                inspector.close();
            }
        }
        if matches!(self.route, Route::Live(_)) {
            self.control.stopped.store(true, Ordering::Release);
            if let Some(prompt) = self.browser.as_mut().and_then(|b| b.prompt.take()) {
                prompt.close();
            }
            self.palm_watch.want(false, |_| {});
            olo_kit::proxy().send(Event::Close(self.route));
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::mpsc;

    use olo_kit::{
        Child, View, WindowOptions,
        lint::{self, Lint},
    };

    use super::*;

    struct Parent(Child<Activity>);

    impl View for Parent {
        type Message = ();

        fn body(&mut self, _: &mut Cx<Self>) -> Element {
            self.0.element()
        }
    }

    #[test]
    fn opening_or_reordering_the_browser_never_starts_monitoring() {
        let (tx, rx) = mpsc::channel();
        Lint::new().tree_after(
            &WindowOptions::new("Activity (otalk)", 900., 620.),
            |cx| Parent(cx.new_view(Activity::embedded)),
            move |parent, cx| {
                parent.0.update(cx, |app, cx| {
                    app.configure("Processes", &["Processes".into(), "Processes".into(), "CPU".into()], cx);
                    let order = app.sections();
                    app.configure("full-access", &["signal:12:15".into()], cx);
                    tx.send((order, app.settings.section, app.waiting_for_start(), app.access, app.sources.is_empty())).unwrap();
                })
            },
        );
        let (order, page, waiting, access, empty) = rx.recv_timeout(lint::HANG_GUARD).unwrap();
        assert_eq!(&order[..3], &[Section::Processes, Section::Cpu, Section::Overview]);
        assert_eq!(page, Section::Overview);
        assert!(waiting && empty);
        assert_eq!(access, crate::Access::Mine);
    }

    #[test]
    fn an_unavailable_page_stays_in_the_browser_only_while_selected() {
        let (tx, rx) = mpsc::channel();
        Lint::new().tree_after(
            &WindowOptions::new("Activity (otalk)", 900., 620.),
            |cx| Parent(cx.new_view(Activity::embedded)),
            move |parent, cx| {
                parent.0.update(cx, |app, cx| {
                    let order = ["Memory".into(), "GPU".into(), "CPU".into()];
                    app.configure("GPU", &order, cx);
                    let restored = app.sections();
                    app.configure("Memory", &order, cx);
                    tx.send((restored, app.sections(), app.waiting_for_start())).unwrap();
                });
            },
        );
        let (restored, after_back, waiting) = rx.recv_timeout(lint::HANG_GUARD).unwrap();
        assert_eq!(&restored[..3], &[Section::Memory, Section::Gpu, Section::Cpu]);
        assert!(!after_back.contains(&Section::Gpu));
        assert!(waiting);
    }

    #[test]
    fn the_example_has_all_pages_and_reports_only_user_navigation() {
        let (tx, rx) = mpsc::channel();
        let (seen, events) = mpsc::channel();
        let nodes = Lint::new().tree_after(
            &WindowOptions::new("Activity (otalk)", 900., 620.),
            move |cx| {
                let child = cx.new_view(Activity::example);
                let seen = seen.clone();
                cx.subscribe(&child, move |_: &mut Parent, name: &String, _| {
                    seen.send(name.clone()).unwrap();
                });
                Parent(child)
            },
            move |parent, cx| {
                parent.0.update(cx, |app, cx| {
                    app.configure("CPU", &[], cx);
                    let navigated = app.otalk_command("section:processes", cx);
                    app.configure("Processes", &[], cx);
                    tx.send((app.sections(), navigated, app.settings.section, app.generation)).unwrap();
                })
            },
        );
        let (sections, navigated, selected, generation) = rx.recv_timeout(lint::HANG_GUARD).unwrap();
        assert_eq!(sections, Section::ALL);
        assert!(navigated);
        assert_eq!((selected, generation), (Section::Processes, 1));
        assert_eq!(events.try_iter().collect::<Vec<_>>(), ["Processes"]);
        assert!(nodes.iter().any(|n| n.name.as_deref() == Some("Example data")));
        assert!(nodes.iter().any(|n| n.role == "Row" && n.name.as_deref().is_some_and(|name| name.contains("Map Studio"))));
    }

    #[test]
    fn a_scrolling_sidebar_keeps_section_names_and_reports_the_full_reading() {
        crate::test_language::in_language("en", || {
            let _lint = Lint::new();
            let window = olo_kit::open_window(WindowOptions::new("Activity", 618., 331.), |cx| Parent(cx.new_view(Activity::example)));
            for scale in [1., 1.25, 1.5, 1.75, 2.] {
                lint::drawn(&window, move |cx| cx.set_headless_scale(scale));
                lint::until_drawn(&window, "Activity's scale", move |_, cx| cx.scale_factor() == scale);
                let mut before = None;
                for dropped in [7, 1234] {
                    window.update(move |host, cx| {
                        host.0.update(cx, |app, cx| {
                            app.displays[0].late_minute = dropped;
                            cx.invalidate();
                        })
                    });
                    lint::settle(&window);
                    let (nodes, ink) = lint::drawn(&window, |cx| (agent::tree(cx).nodes, olo_kit::review::drawn_text(cx)));
                    let sidebar = |label: &str| ink.iter().find(|t| t.left < crate::SIDEBAR_WIDTH && t.label == label);
                    let row = nodes.iter().find(|n| n.role == "ListItem" && n.name.as_deref() == Some("Displays")).unwrap();
                    assert!(row.width <= crate::SIDEBAR_WIDTH - olo_kit::widgets::SCROLL_BAR, "no scrollbar at {scale}×");
                    let value = olo_kit::words::grouped_count(dropped.into(), "1 dropped", "{n} dropped");
                    assert_eq!(row.value.as_deref(), Some(value.as_str()));
                    assert!(sidebar("Network").is_some() && sidebar("Displays").is_some(), "a name was shortened at {scale}×");
                    let reading = sidebar(&value);
                    assert_eq!(reading.is_some(), dropped == 7);
                    let cuts = lint::drawn(&window, |cx| cx.cut_texts());
                    let tip = format!("Displays · {value}");
                    assert_eq!(cuts.iter().any(|(_, text)| text.as_str() == tip), reading.is_none());
                    let rate = sidebar("533 KB/s").unwrap();
                    assert!(rate.rect.right() <= row.x + row.width - m::TIGHT + 0.01);
                    if let Some(t) = reading {
                        assert!((t.rect.right() - rate.rect.right()).abs() * scale <= 1.01);
                    }
                    let cpu = nodes.iter().find(|n| n.role == "Button" && n.name.as_deref() == Some("CPU")).unwrap();
                    let geometry = (row.x, row.width, cpu.x);
                    if let Some(previous) = before.replace(geometry) {
                        assert_eq!(previous, geometry, "reading changed the sidebar or the first card at {scale}×");
                    }
                }
            }
            window.close();
        });
    }

    #[test]
    fn moving_network_to_the_top_keeps_the_selection_without_repeating_hardware() {
        let nodes = Lint::new().tree_after(
            &WindowOptions::new("Activity (otalk)", 900., 620.),
            |cx| Parent(cx.new_view(Activity::example)),
            |parent, cx| parent.0.update(cx, |app, cx| app.configure("Overview", &["Network".into()], cx)),
        );
        let mut pages = nodes.iter().filter(|n| n.role == "ListItem");
        assert_eq!(pages.next().and_then(|n| n.name.as_deref()), Some("Network"));
        assert!(pages.next().is_some_and(|n| n.name.as_deref() == Some("Overview") && n.selected == Some(true)));
        assert!(!nodes.iter().any(|n| n.role == "Heading" && n.name.as_deref() == Some("Hardware")));
    }

    #[test]
    fn the_process_list_keeps_the_requested_graph_and_tile_in_script_order() {
        use olo_kit::parts::Part;
        let part = |kind: &str| Part { kind: kind.into(), key: kind.into(), ..Default::default() };
        let mut graph = part("ResourceGraph");
        graph.props.insert("sources".into(), serde_json::json!(["cpu"]));
        let mut memory = part("ResourceTile");
        memory.props.insert("source".into(), "Memory".into());
        let layout = Part { children: vec![graph, part("ProcessList"), memory], ..part("MonitorModel") };
        crate::monitor::validate_monitor(&layout).unwrap();
        let nodes = Lint::new().tree_after(
            &WindowOptions::new("Resource detail", 800., 800.),
            |cx| Parent(cx.new_view(Activity::example)),
            move |parent, cx| {
                parent.0.update(cx, |app, cx| app.set_composition(Some(std::sync::Arc::new(layout)), cx));
            },
        );
        let position =
            |role: &str, name: &str| nodes.iter().position(|node| node.role == role && node.name.as_deref().is_some_and(|s| s.contains(name))).unwrap_or_else(|| panic!("Missing {name} in {role}"));
        let row = position("Row", "Map Studio");
        assert!(position("Heading", "CPU") < row && row < position("Heading", "Memory"));
        assert!(!nodes.iter().any(|n| n.role == "Heading" && n.name.as_deref() == Some("Disks")));
    }

    fn on_processes<T: Send + 'static>(window: &WindowHandle<Parent>, f: impl FnOnce(&mut Activity, &mut Cx<Activity>) -> T + Send + 'static) -> T {
        lint::drawn(window, move |cx| cx.update_main_view(|parent: &mut Parent, cx| parent.0.update(cx, f)).unwrap())
    }

    fn monitoring_question(store: RememberedAccess) -> (WindowHandle<Parent>, WindowHandle<Alert>, mpsc::Receiver<Option<usize>>) {
        let parent = olo_kit::open_window(WindowOptions::new("Activity (otalk)", 900., 620.), move |cx| Parent(cx.new_view(move |cx| Activity::embedded_with_access(cx, store, "Test".into()))));
        let (reply, answer) = mpsc::channel();
        let alert = on_processes(&parent, move |app, cx| {
            let browser = app.browser.as_mut().unwrap();
            browser.ask_to_monitor(cx.window_id(), move |choice| {
                let _ = reply.send(choice);
            });
            browser.prompt.clone().unwrap()
        });
        (parent, alert, answer)
    }

    #[test]
    fn the_one_window_monitoring_question_offers_a_private_cancel_in_german() {
        crate::test_language::in_language("de", || {
            let _lint = Lint::new();
            let (parent, question, answer) = monitoring_question(RememberedAccess::default());
            assert!(lint::nodes(&question).is_empty());
            lint::drawn(&question, |cx| {
                assert_eq!(cx.window_title().as_ref(), "Aktivität (otalk)");
                let nodes = cx.agent_nodes();
                let buttons: Vec<_> = nodes.iter().filter(|n| n.role == "Button").collect();
                assert_eq!(buttons.iter().filter_map(|n| n.name.as_ref().map(|s| s.as_str())).collect::<Vec<_>>(), ["Überwachung starten", "Abbrechen"]);
                cx.click_at(buttons[1].bounds.center());
            });
            assert_eq!(answer.recv_timeout(lint::HANG_GUARD).unwrap(), Some(1));
            parent.close();
        });
    }

    #[test]
    fn always_allow_in_a_second_window_closes_the_first_question_without_starting_its_sampler() {
        let _lint = Lint::new();
        let dir = crate::test_dir::new("monitor-overlap");
        let access = RememberedAccess::open(dir.path(), "test", "monitor", "example");
        let (a, pending, first) = monitoring_question(access.clone());
        let (b, question, second) = monitoring_question(access.clone());
        access.remember("activity:snapshot", "CPU, memory and process readings").unwrap();
        on_processes(&a, |app, cx| app.access_changed(cx));
        lint::drawn(&pending, |_| ());

        // Exercise the protected choice and commit it to the private
        // store without reading any processes or starting a helper.
        lint::drawn(&question, |cx| {
            let nodes = cx.agent_nodes();
            let button = nodes.iter().find(|n| n.role == "Button" && n.name.as_ref().is_some_and(|s| s.as_str() == olo_kit::tr!("Always Allow"))).unwrap();
            cx.click_at(button.bounds.center());
        });
        assert_eq!(second.recv_timeout(lint::HANG_GUARD).unwrap(), Some(1));
        access.remember(LIVE, LIVE_LABEL).unwrap();
        let idle = on_processes(&a, |app, cx| {
            app.access_changed(cx);
            let browser = app.browser.as_ref().unwrap();
            browser.prompt.is_none() && !browser.loading && app.waiting_for_start() && app.sources.is_empty()
        });
        assert!(idle, "the first question should close with monitoring still off");
        assert_eq!(first.recv_timeout(lint::HANG_GUARD), Err(mpsc::RecvTimeoutError::Disconnected));
        a.close();
        b.close();
    }

    #[test]
    fn revoking_live_access_stops_the_session_and_rejects_late_replies() {
        let _lint = Lint::new();
        let dir = crate::test_dir::new("monitor-access");
        let access = RememberedAccess::open(dir.path(), "test", "monitor", "example");
        access.remember(LIVE, LIVE_LABEL).unwrap();
        let current = access.clone();
        let window = olo_kit::open_window(WindowOptions::new("Activity (otalk)", 900., 620.), move |cx| Parent(cx.new_view(move |cx| Activity::embedded_with_access(cx, current, "Test".into()))));
        let (route, stopped) = on_processes(&window, |app, cx| {
            app.configure("Processes", &[], cx);
            app.browser.as_mut().unwrap().receivers.take();
            app.message(app.route.for_session(Msg::Background(vec!["Example".to_owned()].into())), cx);
            assert!(!app.background.is_empty());
            (app.route, app.control.stopped.clone())
        });
        access.revoke(LIVE).unwrap();
        on_processes(&window, move |app, cx| {
            app.access_changed(cx);
            app.message(route.for_session(Msg::Background(vec!["Late".to_owned()].into())), cx);
            app.message(route.for_session(Msg::Access(crate::Access::Full)), cx);
            assert!(app.waiting_for_start() && app.background.is_empty());
            assert_eq!(app.access, crate::Access::Mine);
            assert_eq!(app.settings.section, Section::Processes);
            assert!(!app.otalk_command("full-access", cx));
        });
        assert!(stopped.load(Ordering::Acquire));
        window.close();
    }

    fn press(window: &WindowHandle<Parent>, key: &'static str) {
        lint::drawn(window, move |cx| cx.headless_key(key)).recv_timeout(lint::HANG_GUARD).unwrap();
    }

    fn selected_rows(window: &WindowHandle<Parent>) -> Vec<String> {
        lint::drawn(window, |cx| {
            agent::tree(cx).nodes.into_iter().filter(|n| n.role == "Row" && n.selected == Some(true)).filter_map(|n| n.name).map(|row| row.split("  ").next().unwrap().to_owned()).collect()
        })
    }

    fn process_list() -> WindowHandle<Parent> {
        let window = olo_kit::open_window(WindowOptions::new("Activity (otalk)", 900., 620.), |cx| {
            Parent(cx.new_view(|cx| {
                let mut app = Activity::example(cx);
                app.processes.truncate(3);
                app.configure("Processes", &[], cx);
                app
            }))
        });
        on_processes(&window, |app, cx| app.list.focus(cx));
        window
    }

    fn process_range() -> WindowHandle<Parent> {
        let window = process_list();
        press(&window, "home");
        press(&window, "shift-down");
        assert_eq!(selected_rows(&window), ["Map Studio", "Sound Desk"]);
        window
    }

    fn sound_desk_sample(window: &WindowHandle<Parent>, cpu: f64) {
        on_processes(window, move |app, cx| {
            let mut rows = app.processes.clone();
            rows[1].cpu = cpu;
            let sample = sample::Sample { processes: Some(rows), system: app.system.clone(), ..Default::default() };
            app.message(Msg::Sample(Box::new(sample), false), cx);
        });
    }

    #[test]
    fn process_range_select_all_follows_the_first_process() {
        let _lint = Lint::new();
        let window = process_list();
        press(&window, "ctrl-a");
        assert_eq!(selected_rows(&window), ["Map Studio", "Sound Desk", "Atlas"]);
        let ends = on_processes(&window, |app, _| {
            let state = app.list.state();
            (state.cursor(), state.anchor)
        });
        sound_desk_sample(&window, 75.);
        press(&window, "shift-end");
        let selected = selected_rows(&window);
        window.close();
        assert_eq!(ends, (Some(0), Some(0)));
        assert_eq!(selected, ["Map Studio", "Atlas"]);
    }

    #[test]
    fn process_range_a_click_below_the_last_row_forgets_the_shift_anchor() {
        let _lint = Lint::new();
        let window = process_list();
        press(&window, "home");
        press(&window, "down");
        assert_eq!(selected_rows(&window), ["Sound Desk"]);
        let at = on_processes(&window, |app, _| {
            let blank = app.list.row_bounds(4).center();
            assert!(app.list.rows_bounds().contains(&blank));
            blank
        });
        for down in [true, false] {
            lint::drawn(&window, move |cx| cx.headless_button(at, olo_kit::MouseButton::Left, down)).recv_timeout(lint::HANG_GUARD).unwrap();
        }
        assert!(selected_rows(&window).is_empty());
        press(&window, "shift-end");
        let selected = selected_rows(&window);
        window.close();
        assert_eq!(selected, ["Atlas"]);
    }

    /// A tree longer than its window: a process with forty children, the
    /// third with a child of its own (row 3).
    fn process_tree() -> WindowHandle<Parent> {
        let window = process_list();
        on_processes(&window, |app, cx| {
            let model = app.processes[0].clone();
            let process = |pid: i32, ppid: i32| sample::Proc { pid, ppid, name: format!("Process {pid}"), cpu: f64::from(300 - pid), ..model.clone() };
            let mut processes: Vec<_> = (201..=240).map(|pid| process(pid, 200)).collect();
            processes.push(process(200, 1));
            processes.push(process(241, 203));
            app.settings.tree = true;
            let sample = sample::Sample { processes: Some(processes), system: app.system.clone(), ..Default::default() };
            app.message(Msg::Sample(Box::new(sample), false), cx);
        });
        window
    }

    /// Clicks the triangle of row `row`, `depth` deep, where the list shows
    /// it now, and says whether a process is folded after.
    fn click_triangle(window: &WindowHandle<Parent>, row: usize, depth: u16) -> bool {
        let at = on_processes(window, move |app, _| {
            let shown = app.list.row_bounds(row);
            let left = shown.left() + app.list.scroll().offset().x;
            olo_kit::point(left + olo_kit::px(m::CELL_INSET + 2. + 14. * f32::from(depth)), shown.center().y)
        });
        for down in [true, false] {
            lint::drawn(window, move |cx| cx.headless_button(at, olo_kit::MouseButton::Left, down)).recv_timeout(lint::HANG_GUARD).unwrap();
        }
        on_processes(window, |app, _| !app.collapsed.is_empty())
    }

    #[test]
    fn process_links_reveal_the_target_inside_folded_branches() {
        let _lint = Lint::new();
        let window = process_tree();
        assert!(click_triangle(&window, 3, 1));
        assert!(click_triangle(&window, 0, 0));
        let follow = |pid| {
            on_processes(&window, move |app, cx| {
                let target = app.processes.iter().find(|p| p.pid == pid).unwrap().id();
                app.set_section(Section::Overview, cx);
                app.run(&format!("select:{target}"), cx);
            });
            assert_eq!(selected_rows(&window), [format!("Process {pid}")]);
            on_processes(&window, |app, cx| app.search.read(cx).text(cx).to_owned())
        };
        on_processes(&window, |app, cx| app.search.update(cx, |field, cx| field.choose("pid:241", cx)));
        assert_eq!(follow(241), "pid:241");
        assert_eq!(follow(202), "");
        window.close();
    }

    /// A row that scrolls is moved as it was drawn, not drawn again.
    #[test]
    fn a_tree_row_folds_and_opens_wherever_the_list_is_scrolled() {
        let _lint = Lint::new();
        let window = process_tree();
        let folds = [click_triangle(&window, 3, 1), click_triangle(&window, 3, 1)];
        let mut scrolled = Vec::new();
        for (x, y) in [(0., 30.), (14., 0.)] {
            let before = on_processes(&window, |app, _| app.list.scroll().offset());
            let at = on_processes(&window, |app, _| app.list.rows_bounds().center());
            lint::drawn(&window, move |cx| cx.headless_wheel(at, olo_kit::point(olo_kit::px(x), olo_kit::px(y)))).recv_timeout(lint::HANG_GUARD).unwrap();
            let after = on_processes(&window, |app, _| app.list.scroll().offset());
            scrolled.push((before != after, click_triangle(&window, 3, 1), click_triangle(&window, 3, 1)));
        }
        window.close();
        assert_eq!(folds, [true, false], "not scrolled");
        assert_eq!(scrolled[0], (true, true, false), "scrolled down");
        assert_eq!(scrolled[1], (true, true, false), "scrolled sideways too");
    }

    #[test]
    fn process_range_flat_rows_ignore_the_old_tree_controls() {
        let _lint = Lint::new();
        let window = process_list();
        // Sound Desk has a child, so a tree draws it a triangle.
        on_processes(&window, |app, cx| {
            let mut rows = app.processes.clone();
            rows[2].ppid = rows[1].pid;
            let sample = sample::Sample { processes: Some(rows), system: app.system.clone(), ..Default::default() };
            app.message(Msg::Sample(Box::new(sample), false), cx);
            app.run("tree", cx);
        });
        on_processes(&window, |app, cx| app.run("tree", cx));
        let folded = click_triangle(&window, 1, 0);
        let selected = selected_rows(&window);
        window.close();
        assert_eq!(selected, ["Sound Desk"]);
        assert!(!folded);
    }

    #[test]
    fn process_range_release_does_not_pick_a_replacement() {
        let _lint = Lint::new();
        let window = process_range();
        let click = |cpu| {
            let at = on_processes(&window, |app, _| app.list.row_bounds(0).center());
            let button = |down| lint::drawn(&window, move |cx| cx.headless_button(at, olo_kit::MouseButton::Left, down)).recv_timeout(lint::HANG_GUARD).unwrap();
            button(true);
            sound_desk_sample(&window, cpu);
            button(false);
            selected_rows(&window)
        };
        // The first reading leaves Map Studio first. The second moves it under Sound Desk.
        assert_eq!(click(40.), ["Map Studio"]);
        let selected = click(75.);
        let chosen = on_processes(&window, |app, _| app.chosen() == [app.processes[0].id()]);
        window.close();
        assert_eq!(selected, ["Map Studio"]);
        assert!(chosen);
    }

    #[test]
    fn process_range_follows_a_new_sample() {
        let _lint = Lint::new();
        let window = process_range();
        sound_desk_sample(&window, 75.);
        let ends = on_processes(&window, |app, _| {
            let state = app.list.state();
            (state.cursor(), state.anchor)
        });
        press(&window, "shift-end");
        let selected = selected_rows(&window);
        window.close();
        assert_eq!(ends, (Some(0), Some(1)));
        assert_eq!(selected, ["Map Studio", "Atlas"]);
    }

    #[test]
    fn process_range_follows_a_header_sort() {
        let _lint = Lint::new();
        let window = process_range();
        assert!(on_processes(&window, |app, cx| app.list.focus_header(cx)));
        press(&window, "space");
        press(&window, "down");
        press(&window, "shift-home");
        let selected = selected_rows(&window);
        window.close();
        assert_eq!(selected, ["Atlas", "Sound Desk", "Map Studio"]);
    }

    #[test]
    fn process_range_keeps_the_cursor_on_an_unselected_process() {
        let _lint = Lint::new();
        let window = process_range();
        on_processes(&window, |app, cx| {
            // Move the cursor to Atlas without changing the selection.
            app.list.state_mut().move_cursor(2);
            cx.invalidate();
        });
        let cursor = || on_processes(&window, |app, _| app.list.state().cursor());
        let redrawn = cursor();
        assert!(on_processes(&window, |app, cx| app.list.focus_header(cx)));
        press(&window, "space");
        press(&window, "down");
        let sorted = cursor();
        let selected = selected_rows(&window);
        window.close();
        assert_eq!(redrawn, Some(2));
        assert_eq!(sorted, Some(0));
        assert_eq!(selected, ["Sound Desk", "Map Studio"]);
    }

    #[test]
    fn process_range_drops_filtered_rows_before_the_buttons_are_drawn() {
        let _lint = Lint::new();
        let window = process_range();
        let (tx, rx) = mpsc::channel();
        on_processes(&window, move |app, cx| {
            app.search.update(cx, |field, cx| field.choose("pid:103", cx));
            cx.after_flush(move |cx| {
                let tree = agent::tree(cx);
                let inspect = tree.nodes.iter().find(|n| n.role == "Button" && n.name.as_deref() == Some(olo_kit::words::tr("Inspect")));
                tx.send(inspect.map(|n| n.enabled)).unwrap();
            });
        });
        let enabled = rx.recv_timeout(lint::HANG_GUARD).unwrap();
        let selected = selected_rows(&window);
        window.close();
        assert!(selected.is_empty());
        assert_eq!(enabled, Some(false));
    }

    #[test]
    fn inspector_commands_follow_the_current_menu() {
        let menus = [Menu::new("File").item("Close", "close").item("Inspect", "inspect-process").enabled(false)];
        for route in [Route::Live(1), Route::Example] {
            assert!(route.inspector_command("close", &menus));
            assert!(!route.inspector_command("inspect-process", &menus));
            assert!(!route.inspector_command("inspect:12", &menus));
        }
    }

    #[test]
    fn an_example_can_navigate_but_cannot_change_the_system() {
        for cmd in ["section:graphs", "add-graph", "span:300", "tree", "find", "inspect-process"] {
            assert!(Route::Example.allows(cmd));
        }
        for cmd in ["full-access", "ask-full-access", "quit-process", "signal:4:15", "nice:4:1", "tune:value", "supervisor-preferences", "background:4:on", "open-path:file"] {
            assert!(!Route::Example.allows(cmd));
        }
    }
}
