//! Following app_server's look: the palette (the theme as the person
//! has it, light or dark) every window draws from, its icon set, the keyboard profile (for menus'
//! keys, `olo_kit_base::keys`), and the person's choice of how text is
//! drawn on each display (Preferences ▸ Display,
//! `olo_protocol::panels`), and where windows go on each display (what a
//! window that fits what it shows fits in: [`usable_area_in`]). A thread
//! listens for app_server's events (it sleeps until one comes); when the
//! look changes, every window draws itself again. Outside Olo (no `$OLO_SOCKET`), the default look, or
//! the one `$OLO_LOOK` (a theme's id) and `$OLO_THEME` (`light`, `dark`)
//! name.

use std::{
    sync::Arc,
    time::{Duration, Instant},
};

use olo_kit_base::words::{self, PreparedLanguage, StartupLanguage};
use olo_protocol::{Appearance, Client, ClientError, Event, EventKind, OutputInfo, Reply, Request, Settings, UsableArea};
use olo_sync::RwLock;
use olo_theme::{Palette, ThemeMode};

pub use olo_interface::reduce_motion;

static PALETTE: RwLock<Option<Arc<Palette>>> = RwLock::new(None);
static INITIAL_SETTINGS: olo_sync::Mutex<()> = olo_sync::Mutex::new(());

/// Where windows go on each display, as app_server last said
/// (`Request::UsableAreas`, `Event::UsableAreasChanged`): empty until it
/// has, or from an app_server that doesn't say.
static USABLE: RwLock<Vec<UsableArea>> = RwLock::new(Vec::new());

/// The room for windows on the display whose bounds (in the desktop's
/// points) are `display`: all of it but Deskbar's column and its gap (all
/// of its width with Deskbar folded away) and the panels' zones, as
/// app_server last said. None until it has said.
pub(crate) fn usable_area_in(display: olo_interface::Bounds<olo_interface::Pixels>) -> Option<olo_protocol::Frame> {
    area_in(display, |u| Some(u.area))
}

fn area_in<T>(display: olo_interface::Bounds<olo_interface::Pixels>, pick: impl FnOnce(&UsableArea) -> Option<T>) -> Option<T> {
    let (x, y) = (f32::from(display.origin.x), f32::from(display.origin.y));
    let (w, h) = (f32::from(display.size.width), f32::from(display.size.height));
    // (The one whose middle is on that display: an area is always within
    // its own.)
    let on = |a: &olo_protocol::Frame| {
        let (mx, my) = (a.x as f32 + a.width as f32 / 2.0, a.y as f32 + a.height as f32 / 2.0);
        (x..x + w).contains(&mx) && (y..y + h).contains(&my)
    };
    USABLE.read().unwrap_or_else(|e| e.into_inner()).iter().find(|u| on(&u.area)).and_then(pick)
}

/// Space for desktop icons, relative to the display's top left.
/// This includes Deskbar's corner column but excludes rows and other
/// panels. An older window server supplies only the area for windows.
pub fn free_area_in(display: olo_interface::Bounds<olo_interface::Pixels>) -> Option<olo_interface::Bounds<olo_interface::Pixels>> {
    area_in(display, |u| u.free).map(|free| local_rect(display, free))
}

fn local_rect(display: olo_interface::Bounds<olo_interface::Pixels>, frame: olo_protocol::Frame) -> olo_interface::Bounds<olo_interface::Pixels> {
    use olo_interface::{Bounds, point, px, size};
    Bounds::new(point(px(frame.x as f32), px(frame.y as f32)) - display.origin, size(px(frame.width as f32), px(frame.height as f32)))
}

/// Room for desktop icons, relative to the display's top left.
#[derive(Default, PartialEq)]
pub struct DesktopArea {
    /// Space between edge panels. Older servers can omit it.
    pub free: Option<olo_interface::Bounds<olo_interface::Pixels>>,
    /// Areas where Bottom surfaces take clicks from the desktop.
    pub exclusions: Vec<olo_interface::Bounds<olo_interface::Pixels>>,
}

/// Read the panels and Bottom surfaces from the same layout.
pub fn desktop_area_in(display: olo_interface::Bounds<olo_interface::Pixels>) -> DesktopArea {
    area_in(display, |area| Some(DesktopArea { free: area.free.map(|f| local_rect(display, f)), exclusions: area.desktop_exclusions.iter().map(|&f| local_rect(display, f)).collect() }))
        .unwrap_or_default()
}

type Hook = Arc<dyn Fn() + Send + Sync>;

static FREE_AREAS_CHANGED: olo_sync::Mutex<Vec<Hook>> = olo_sync::Mutex::new(Vec::new());

/// The kit calls `f` when a display's free area changes. Send a message
/// to the window that draws there. If the kit already has the first
/// reply, registration calls `f` on the calling thread too.
pub fn on_free_areas_changed(f: impl Fn() + Send + Sync + 'static) {
    let f: Hook = Arc::new(f);
    FREE_AREAS_CHANGED.lock().unwrap_or_else(|e| e.into_inner()).push(f.clone());
    if USABLE.read().unwrap_or_else(|e| e.into_inner()).iter().any(|u| u.free.is_some()) {
        f();
    }
}

/// Where windows go now, kept: if it changed, the windows that fit what
/// they show fit it again (their frames, each on its looper).
fn apply_usable(areas: Vec<UsableArea>) {
    let (windows_changed, free_changed) = {
        let mut kept = USABLE.write().unwrap_or_else(|e| e.into_inner());
        if *kept == areas {
            return;
        }
        let outputs = kept.len() != areas.len() || kept.iter().zip(&areas).any(|(a, b)| a.output != b.output);
        let windows = outputs || kept.iter().zip(&areas).any(|(a, b)| a.area != b.area);
        let icons = outputs || kept.iter().zip(&areas).any(|(a, b)| a.free != b.free || a.desktop_exclusions != b.desktop_exclusions);
        *kept = areas;
        (windows, icons)
    };
    if windows_changed {
        olo_interface::all_windows(|cx| cx.send_root::<crate::app::Frame>(crate::app::FrameMessage::Displays));
    }
    if free_changed {
        let hooks: Vec<Hook> = FREE_AREAS_CHANGED.lock().unwrap_or_else(|e| e.into_inner()).clone();
        for hook in hooks {
            hook();
        }
    }
}

// A cold palette can set the language for the whole test process. Only
// tests with private servers should read desktop settings or OLO_LANGUAGE.
#[cfg(test)]
static TEST_SERVER: std::sync::OnceLock<()> = std::sync::OnceLock::new();

#[cfg(test)]
pub(crate) fn enable_test_server() {
    TEST_SERVER.set(()).unwrap();
}

#[cfg(test)]
fn has_test_server() -> bool {
    TEST_SERVER.get().is_some()
}

fn desktop_settings() -> Option<Settings> {
    #[cfg(test)]
    if !has_test_server() {
        return None;
    }
    #[cfg(feature = "lint")]
    if crate::lint::resident() {
        return None;
    }
    olo_kit_base::settings::current()
}

/// The palette windows draw in. From any thread: a looper reads it as it
/// draws, and is told to draw again when it changes.
pub fn palette() -> Arc<Palette> {
    let base = desktop_palette();
    let colors = olo_interface::control_colors();
    if colors == Default::default() {
        return base;
    }
    type Tinted = (Arc<Palette>, olo_interface::ControlColors, Arc<Palette>);
    thread_local! {static TINTED: std::cell::RefCell<Option<Tinted>>=const {std::cell::RefCell::new(None)};}
    TINTED.with_borrow_mut(|last| {
        if let Some((old, key, value)) = last
            && Arc::ptr_eq(old, &base)
            && *key == colors
        {
            return value.clone();
        }
        let value = Arc::new(tinted(&base, colors));
        *last = Some((base, colors, value.clone()));
        value
    })
}

fn tinted(base: &Palette, colors: olo_interface::ControlColors) -> Palette {
    use olo_theme::{BLACK, WHITE, contrast, mix};
    let mut p = base.clone();
    let readable = |fill| {
        let ink = base.ink_on(fill);
        if contrast(ink, fill) >= 4.5 {
            ink
        } else if contrast(WHITE, fill) > contrast(BLACK, fill) {
            WHITE
        } else {
            BLACK
        }
    };
    if let Some([r, g, b]) = colors.menu_highlight {
        p.menu_selected_background = [r, g, b, 255];
        p.menu_selected_item_text = readable(p.menu_selected_background);
    }
    if let Some([r, g, b]) = colors.focus_ring {
        // Keep the ring visible even when a light color follows a
        // session from a dark window to a light one, or vice versa.
        let color = [r, g, b, 255];
        let ink = readable(base.panel_background);
        p.keyboard_navigation = (0..=20).map(|i| mix(color, ink, i as f32 / 20.)).find(|&rgb| contrast(rgb, base.panel_background) >= 3.).unwrap_or(ink);
    }
    p
}

fn desktop_palette() -> Arc<Palette> {
    if let Some(palette) = kept_palette() {
        return palette;
    }
    // (Asked before the program has started following the look: the
    // look it starts with.)
    let startup = StartupLanguage::capture();
    let settings = desktop_settings();
    if let Some(palette) = kept_palette() {
        return palette;
    }
    let language = startup_words(startup, settings.as_ref());
    let _initial = INITIAL_SETTINGS.lock().unwrap_or_else(|e| e.into_inner());
    // Init can publish while the catalog is being prepared.
    if let Some(palette) = kept_palette() {
        return palette;
    }
    let palette = Arc::new(initial(settings.as_ref(), language).palette());
    PALETTE.write().unwrap_or_else(|e| e.into_inner()).get_or_insert(palette).clone()
}

fn kept_palette() -> Option<Arc<Palette>> {
    PALETTE.read().unwrap_or_else(|e| e.into_inner()).clone()
}

pub(crate) fn set_palette(palette: Arc<Palette>) -> bool {
    let mut slot = PALETTE.write().unwrap_or_else(|e| e.into_inner());
    if slot.as_ref().is_some_and(|p| **p == *palette) {
        return false;
    }
    *slot = Some(palette);
    true
}

/// Services and glance providers refresh the clock and the language
/// together. Keep both if the server is between runs.
pub(crate) fn choose_language() {
    #[cfg(test)]
    if !has_test_server() {
        return;
    }
    let setting = desktop_settings().map(|s| {
        crate::when::set_twenty_four_hour(s.clock.twenty_four_hour);
        s.language
    });
    if setting.is_some() || std::env::var_os("OLO_LANGUAGE").is_some_and(|v| !v.is_empty()) {
        words::start(setting.as_deref().unwrap_or(""));
    }
}

fn startup_words(startup: StartupLanguage, settings: Option<&Settings>) -> Option<PreparedLanguage> {
    #[cfg(test)]
    if !has_test_server() {
        return None;
    }
    // The resident lint already chose its language at startup. Its
    // first window can have selected another one before asking for colors.
    #[cfg(feature = "lint")]
    if crate::lint::resident() {
        return None;
    }
    Some(startup.prepare(settings.map_or("", |s| s.language.as_str())))
}

fn initial(settings: Option<&Settings>, language: Option<PreparedLanguage>) -> Appearance {
    let env = |k: &str| std::env::var(k).ok().filter(|v| !v.is_empty());
    if let Some(s) = settings {
        olo_xdg::experimental::set_otalk_enabled(s.otalk_enabled());
        set_keys(&s.keyboard);
        crate::tip::set_delay(s.tip_delay_ms);
        crate::when::set_twenty_four_hour(s.clock.twenty_four_hour);
        olo_interface::set_natural_swiping(s.touchpad.natural_swiping());
        olo_interface::set_wheel_speed(s.wheel_speed);
        olo_interface::set_reduce_motion(s.appearance.reduce_motion());
        crate::widgets::strip::set_dot_fade(s.unread_dot_fade());
    }
    // (The words' language with the look: before any window is made.)
    if let Some(language) = language {
        language.apply();
    }
    // (Outside Olo, for tests and screenshots: `$OLO_LOOK` names the theme.)
    let mut a = settings.map(|s| s.appearance.clone()).unwrap_or_else(|| Appearance { look: env("OLO_LOOK").unwrap_or_else(|| olo_theme::looks::DEFAULT.into()), ..Appearance::default() });
    if let Some(mode) = env("OLO_THEME") {
        a.effective_theme = if mode == "dark" { ThemeMode::Dark } else { ThemeMode::Light };
    }
    a
}

#[derive(Default)]
struct Snapshot {
    settings: Option<Settings>,
    outputs: Vec<OutputInfo>,
    usable: Vec<UsableArea>,
}

fn subscribe(client: &mut Client) -> Option<()> {
    let kinds: &[EventKind] = &[EventKind::Settings, EventKind::Outputs, EventKind::UsableAreas];
    for kinds in [kinds, &kinds[..2]] {
        match client.subscribe_to(kinds) {
            Ok(()) => return Some(()),
            Err(ClientError::Server(_)) => {}
            Err(_) => return None,
        }
    }
    client.subscribe().ok()
}

fn feed() -> Option<(Client, Snapshot)> {
    let mut client = Client::connect_until(Instant::now() + Duration::from_secs(3)).ok()?;
    subscribe(&mut client)?;
    let mut snapshot = Snapshot::default();
    // The server writes replies and events in order on this socket. Each
    // reply replaces earlier events of its kind. Updates to other kinds
    // still count while we wait for the remaining replies.
    for request in [Request::GetSettings, Request::UsableAreas, Request::Outputs] {
        client.send(&request).ok()?;
        let reply = loop {
            match client.read().ok()? {
                Reply::Event { event: Event::SettingsChanged { settings } } => snapshot.settings = Some(settings),
                Reply::Event { event: Event::OutputsChanged { outputs } } => snapshot.outputs = outputs,
                Reply::Event { event: Event::UsableAreasChanged { areas } } => snapshot.usable = areas,
                Reply::Event { .. } => {}
                reply => break reply,
            }
        };
        match (request, reply) {
            (Request::GetSettings, Reply::Settings { settings }) => snapshot.settings = Some(settings),
            (Request::Outputs, Reply::Outputs { outputs }) => snapshot.outputs = outputs,
            (Request::UsableAreas, Reply::UsableAreas { areas }) => snapshot.usable = areas,
            (Request::UsableAreas, Reply::Error { .. }) => {}
            _ => return None,
        }
    }
    client.clear_deadline().ok()?;
    Some((client, snapshot))
}

/// Follow app_server's look and give the application the settings
/// that went into its first frame.
pub(crate) fn init() -> Option<Settings> {
    let startup = StartupLanguage::capture();
    let follows = olo_protocol::socket_path().is_some();
    #[cfg(test)]
    let follows = follows && has_test_server();
    let (mut first, snapshot) = if follows { feed() } else { None }.map(|(client, snapshot)| (Some(client), snapshot)).unwrap_or_default();
    let language = startup_words(startup, snapshot.settings.as_ref());
    {
        let _initial = INITIAL_SETTINGS.lock().unwrap_or_else(|e| e.into_inner());
        let appearance = initial(snapshot.settings.as_ref(), language);
        olo_xdg::themes::set(appearance.icons());
        set_palette(Arc::new(appearance.palette()));
    }
    apply_outputs(&snapshot.outputs);
    apply_usable(snapshot.usable);
    if !follows {
        return snapshot.settings;
    }
    std::thread::Builder::new()
        .name("theme-watch".into())
        .spawn(move || {
            loop {
                let client = first.take().or_else(|| {
                    let (client, snapshot) = feed()?;
                    if let Some(settings) = snapshot.settings {
                        look(settings);
                    }
                    follow_outputs(&snapshot.outputs);
                    apply_usable(snapshot.usable);
                    Some(client)
                });
                if let Some(client) = client {
                    for event in client.into_subscribed_events() {
                        match event {
                            Ok(Event::SettingsChanged { settings }) => look(settings),
                            Ok(Event::OutputsChanged { outputs }) => follow_outputs(&outputs),
                            Ok(Event::UsableAreasChanged { areas }) => apply_usable(areas),
                            _ => continue,
                        }
                    }
                }
                std::thread::sleep(Duration::from_millis(500));
            }
        })
        .ok();
    snapshot.settings
}

fn follow_outputs(outputs: &[OutputInfo]) {
    if apply_outputs(outputs) {
        olo_interface::refresh_all_windows();
    }
}

/// What the shortcuts are, and which keys the person's own programs have.
fn set_keys(keyboard: &olo_protocol::KeyboardSettings) {
    olo_protocol::shortcuts::set_command_keys(&keyboard.command_keys);
    olo_kit_base::keys::set(&keyboard.profile);
}

/// The settings as they are now: the windows draw again if the look
/// changed.
fn look(settings: Settings) {
    let keys = olo_kit_base::keys::generation();
    let apps_changed = olo_xdg::experimental::set_otalk_enabled(settings.otalk_enabled());
    set_keys(&settings.keyboard);
    // (How long a tip waits: the desktop's, for every program at once.)
    crate::tip::set_delay(settings.tip_delay_ms);
    // (And which way a swipe goes Back: the touchpad's natural swiping.)
    olo_interface::set_natural_swiping(settings.touchpad.natural_swiping());
    olo_interface::set_wheel_speed(settings.wheel_speed);
    let motion_changed = olo_interface::set_reduce_motion(settings.appearance.reduce_motion());
    // (And whether a tab's red dot fades once read, and over how long.)
    crate::widgets::strip::set_dot_fade(settings.unread_dot_fade());
    // (And the clock's 12 or 24 hours: every time said again in them.)
    let clock = crate::when::set_twenty_four_hour(settings.clock.twenty_four_hour);
    let a = settings.appearance;
    tracing::debug!("look: {:?}", a.effective_theme);
    // (The icons can change with the colours as they are: the person
    // gave the theme another set.)
    let (colours, icons) = (set_palette(Arc::new(a.palette())), olo_xdg::themes::set(a.icons()));
    // (Another language: every window says its words again.)
    let words = std::env::var_os("OLO_LANGUAGE").is_none_or(|v| v.is_empty()) && olo_kit_base::words::set(&settings.language);
    if colours || icons || words || clock || apps_changed || motion_changed || keys != olo_kit_base::keys::generation() {
        olo_interface::refresh_all_windows();
    }
}

/// The person's choices of how text is drawn on each display, for the
/// windows on them: whether any changed.
fn apply_outputs(outputs: &[OutputInfo]) -> bool {
    use olo_interface::{SubpixelLayout, TextRendering};
    use olo_protocol::panels::{Source, Subpixel, TextMode};
    let mut changed = false;
    for o in outputs {
        let chosen = o.panel.as_ref().filter(|p| p.text_from == Source::Setting).and_then(|p| p.text);
        let rendering = chosen.map(|t| match t {
            TextMode::Unhinted => TextRendering::Unhinted,
            TextMode::Subpixel(Subpixel::Bgr) => TextRendering::Subpixel(SubpixelLayout::Bgr),
            TextMode::Subpixel(_) => TextRendering::Subpixel(SubpixelLayout::Rgb),
            TextMode::Hinted | TextMode::Auto => TextRendering::Hinted,
        });
        changed |= olo_interface::set_display_text_rendering(&o.name, rendering);
        // (Windows on it may draw HDR pictures as HDR.)
        olo_interface::set_display_hdr(&o.name, o.hdr == Some(true));
    }
    changed
}

/// Switch Light / Dark / Night theme directly when running standalone outside
/// Olo Desktop (no `$OLO_SOCKET`), redrawing every open window immediately.
pub fn set_standalone_mode(mode: ThemeMode) {
    let mut a = Appearance::default();
    a.effective_theme = mode;
    if set_palette(Arc::new(a.palette())) {
        olo_interface::refresh_all_windows();
    }
}

/// Whether the process is running standalone outside an Olo Desktop session.
pub fn is_standalone() -> bool {
    #[cfg(not(target_os = "linux"))]
    {
        true
    }
    #[cfg(target_os = "linux")]
    {
        std::env::var_os("OLO_SOCKET").is_none_or(|v| v.is_empty())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use olo_interface::{Bounds, point, px, size};
    use std::{
        io::{BufRead, BufReader, Read, Write},
        os::{
            fd::AsRawFd,
            unix::net::{UnixListener, UnixStream},
        },
        path::PathBuf,
        sync::mpsc,
    };

    const TEST_GUARD: Duration = Duration::from_secs(30);

    fn in_private_session(cases: &[&str], body: impl FnOnce(&str, PathBuf)) {
        in_session("OLO_TEST_THEME_WATCH", cases, &[], |case, socket| {
            enable_test_server();
            body(case, socket);
        });
    }

    fn in_session(marker: &str, cases: &[&str], environment: &[(&str, &str)], body: impl FnOnce(&str, PathBuf)) {
        let thread = std::thread::current();
        let test = thread.name().unwrap();
        let invocation = crate::test_invocation::Invocation { marker: "OLO_TEST_THEME_PARENT", test, args: &["--exact", test, "--nocapture"] };
        if !invocation.is_child() {
            for case in cases {
                let dir = tempfile::tempdir().unwrap();
                let mut cmd = std::process::Command::new(std::env::current_exe().unwrap());
                let output = invocation
                    .prepare(cmd.env_clear())
                    .current_dir(dir.path())
                    .envs(environment.iter().copied())
                    .env(marker, case)
                    .env("HOME", dir.path())
                    .env("TMPDIR", dir.path())
                    .env("XDG_RUNTIME_DIR", dir.path())
                    .env("OLO_DATA", dir.path())
                    .env("OLO_SOCKET", "theme.sock")
                    .output()
                    .unwrap();
                let report = String::from_utf8_lossy(&output.stdout);
                assert!(output.status.success() && report.contains("test result: ok. 1 passed;"), "{case}: {report}{}", String::from_utf8_lossy(&output.stderr));
            }
            return;
        }
        let case = std::env::var(marker).unwrap();
        std::thread::spawn(|| {
            std::thread::sleep(TEST_GUARD);
            std::process::exit(2);
        });
        body(&case, olo_protocol::socket_path().unwrap());
    }

    fn connect(listener: &UnixListener) -> BufReader<UnixStream> {
        let (stream, _) = listener.accept().unwrap();
        stream.set_read_timeout(Some(TEST_GUARD)).unwrap();
        BufReader::new(stream)
    }

    fn heard(conn: &mut BufReader<UnixStream>) -> Request {
        let mut line = String::new();
        conn.read_line(&mut line).unwrap();
        serde_json::from_str(&line).unwrap()
    }

    fn answer(conn: &mut BufReader<UnixStream>, replies: impl IntoIterator<Item = Reply>) {
        let mut bytes = Vec::new();
        for reply in replies {
            serde_json::to_writer(&mut bytes, &reply).unwrap();
            bytes.push(b'\n');
        }
        conn.get_mut().write_all(&bytes).unwrap();
    }

    fn tell_settings(language: &str, mode: ThemeMode) -> olo_protocol::Settings {
        olo_protocol::Settings { language: language.into(), appearance: Appearance { effective_theme: mode, ..Appearance::default() }, ..Default::default() }
    }

    fn area(width: i32) -> Vec<UsableArea> {
        let area = olo_protocol::Frame { x: 0, y: 0, width, height: 800 };
        vec![UsableArea { output: "test-output".into(), area, free: Some(area), desktop_exclusions: Vec::new() }]
    }

    fn output(hdr: bool) -> Vec<OutputInfo> {
        vec![
            serde_json::from_value(serde_json::json!({
                "name": "test-output", "make": "", "model": "", "physical_size_mm": [0, 0],
                "modes": [], "current_mode": null, "scale": 1.0, "position": [0, 0], "hdr": hdr,
            }))
            .unwrap(),
        ]
    }

    fn expect_subscription(conn: &mut BufReader<UnixStream>) {
        let req = heard(conn);
        assert!(
            matches!(&req, Request::SubscribeTo { events } if [EventKind::Settings, EventKind::Outputs, EventKind::UsableAreas].iter().all(|kind| events.contains(kind))),
            "the theme must subscribe before taking its snapshot, got {req:?}",
        );
    }

    fn theme_cycle(listener: &UnixListener, width: i32, language: &str, mode: ThemeMode) {
        let mut conn = connect(listener);
        expect_subscription(&mut conn);
        answer(&mut conn, [Reply::Ok, Reply::Event { event: Event::UsableAreasChanged { areas: area(width - 20) } }]);
        assert!(matches!(heard(&mut conn), Request::GetSettings));
        answer(&mut conn, [Reply::Event { event: Event::SettingsChanged { settings: tell_settings("de", ThemeMode::Light) } }, Reply::Settings { settings: tell_settings("en", ThemeMode::Light) }]);
        assert!(matches!(heard(&mut conn), Request::UsableAreas));
        answer(&mut conn, [Reply::UsableAreas { areas: area(width - 10) }]);
        assert!(matches!(heard(&mut conn), Request::Outputs));
        answer(
            &mut conn,
            [
                Reply::Event { event: Event::SettingsChanged { settings: tell_settings(language, mode) } },
                Reply::Event { event: Event::UsableAreasChanged { areas: area(width) } },
                Reply::Event { event: Event::OutputsChanged { outputs: output(true) } },
                Reply::Outputs { outputs: output(false) },
                Reply::Event { event: Event::OutputsChanged { outputs: output(true) } },
                Reply::Event { event: Event::UsableAreasChanged { areas: area(width + 1) } },
            ],
        );
    }

    #[test]
    fn kit_tests_ignore_the_desktop_they_inherit() {
        let german = [("OLO_LANGUAGE", "de"), ("LC_ALL", "de_DE.UTF-8"), ("OLO_TEST_THEME_WATCH", "stale"), ("OLO_TEST_GLANCE_CLOCK", "stale")];
        in_session("OLO_TEST_INHERITED_DESKTOP", &["German desktop"], &german, |_, socket| {
            let listener = UnixListener::bind(&socket).unwrap();
            let server = std::thread::spawn(move || {
                let mut client = connect(&listener);
                let mut request = String::new();
                if client.read_line(&mut request).unwrap() != 0 {
                    answer(&mut client, [Reply::Settings { settings: tell_settings("de", ThemeMode::Dark) }]);
                }
                request
            });
            palette();
            assert_eq!(words::current().code, "en");
            choose_language();
            assert_eq!(words::current().code, "en");
            init();
            assert_eq!(words::current().code, "en");
            // An empty connection ends the server if the kit left it alone.
            drop(UnixStream::connect(socket).unwrap());
            assert_eq!(server.join().unwrap(), "");
        });
    }

    #[test]
    fn theme_startup_skips_a_named_pipe_in_the_catalog_search_path() {
        in_private_session(&["French catalog"], |_, socket| {
            // The launcher gives this child a private HOME and working directory.
            std::fs::create_dir_all(".local/share/olo/words").unwrap();
            std::fs::write(".local/share/olo/words/fr.txt", "Save\nEnregistrer\n").unwrap();
            std::fs::create_dir("words").unwrap();
            let pipe = c"words/fr.txt";
            // SAFETY: This is a NUL-terminated name in the child's private directory.
            assert_eq!(unsafe { libc::mkfifo(pipe.as_ptr(), 0o600) }, 0);
            let listener = UnixListener::bind(socket).unwrap();
            let server = std::thread::spawn(move || theme_cycle(&listener, 1280, "fr", ThemeMode::Dark));
            init();
            server.join().unwrap();
            assert_eq!(palette().mode, ThemeMode::Dark);
            assert_eq!(olo_kit_base::words::current().code, "fr");
            assert_eq!(olo_kit_base::words::tr("Save"), "Enregistrer");
        });
    }

    #[test]
    fn a_cold_palette_keeps_the_language_chosen_while_waiting_for_settings() {
        in_private_session(&["explicit choice during startup"], |_, socket| {
            std::fs::create_dir("words").unwrap();
            std::fs::write("words/de.txt", "Save\nSichern\n").unwrap();
            std::fs::write("words/fr.txt", "Save\nEnregistrer\n").unwrap();
            let listener = UnixListener::bind(socket).unwrap();
            let cold = std::thread::spawn(palette);
            let mut client = connect(&listener);
            assert!(matches!(heard(&mut client), Request::GetSettings));
            assert!(words::set("de"));
            answer(&mut client, [Reply::Settings { settings: tell_settings("fr", ThemeMode::Dark) }]);
            assert_eq!(cold.join().unwrap().mode, ThemeMode::Dark);
            assert_eq!(words::tr("Save"), "Sichern");
        });
    }

    #[test]
    fn a_late_cold_palette_read_keeps_the_settings_installed_at_startup() {
        in_private_session(&["cold palette"], |_, socket| {
            let listener = UnixListener::bind(socket).unwrap();
            let (pending, pending_rx) = mpsc::channel();
            let (release, release_rx) = mpsc::channel();
            let (checked, checked_rx) = mpsc::channel();
            let server = std::thread::spawn(move || {
                let mut cold = connect(&listener);
                assert!(matches!(heard(&mut cold), Request::GetSettings));
                pending.send(()).unwrap();

                let mut startup = connect(&listener);
                expect_subscription(&mut startup);
                answer(&mut startup, [Reply::Ok]);
                assert!(matches!(heard(&mut startup), Request::GetSettings));
                let mut newer = tell_settings("fr", ThemeMode::Dark);
                newer.clock.twenty_four_hour = true;
                newer.keyboard.profile.command_key = olo_protocol::CommandKey::Alt;
                answer(&mut startup, [Reply::Settings { settings: newer }]);
                assert!(matches!(heard(&mut startup), Request::UsableAreas));
                answer(&mut startup, [Reply::UsableAreas { areas: Vec::new() }]);
                assert!(matches!(heard(&mut startup), Request::Outputs));
                answer(&mut startup, [Reply::Outputs { outputs: Vec::new() }]);

                release_rx.recv_timeout(TEST_GUARD).unwrap();
                answer(&mut cold, [Reply::Settings { settings: tell_settings("de", ThemeMode::Light) }]);
                checked_rx.recv_timeout(TEST_GUARD).unwrap();
            });
            let cold = std::thread::spawn(palette);
            pending_rx.recv_timeout(TEST_GUARD).unwrap();
            init();
            let settings_now = || (olo_kit_base::words::current().code, crate::when::twenty_four_hour(), olo_kit_base::keys::profile().command_key);
            let startup = settings_now();
            release.send(()).unwrap();
            let mode = cold.join().unwrap().mode;
            let after = settings_now();
            checked.send(()).unwrap();
            server.join().unwrap();

            assert_eq!(startup, ("fr", true, olo_protocol::CommandKey::Alt));
            assert_eq!(mode, ThemeMode::Dark);
            assert_eq!(after, startup, "the cold palette reply restored older settings");
        });
    }

    #[test]
    fn motion_follows_appearance_without_a_palette_change() {
        in_private_session(&["motion"], |_, _| {
            let mut settings = tell_settings("en", ThemeMode::Light);
            assert!(!reduce_motion());
            settings.appearance.reduce_motion = Some(true);
            initial(Some(&settings), None);
            assert!(reduce_motion());
            settings.appearance.reduce_motion = Some(false);
            look(settings.clone());
            assert!(!reduce_motion());
            settings.appearance.reduce_motion = Some(true);
            look(settings);
            assert!(reduce_motion());
        });
    }

    #[test]
    fn reduce_motion_keeps_direct_and_momentum_scroll_but_stops_the_bounce() {
        use olo_interface::{Elastic, ScrollKind, TouchPhase};
        in_private_session(&["bounce"], |_, _| {
            let mut scroll = Elastic::default();
            let mut at = point(px(0.), px(0.));
            scroll.set_extent(size(px(50.), px(100.)), size(px(100.), px(100.)));
            let outside = point(px(30.), px(15.));
            scroll.scroll(&mut at, outside, ScrollKind::Fingers, TouchPhase::Moved);
            assert!(scroll.stretched());
            let mut settings = tell_settings("en", ThemeMode::Light);
            settings.appearance.reduce_motion = Some(true);
            look(settings.clone());
            assert_eq!(scroll.offset(at), (at, false));
            assert!(!scroll.stretched());
            assert!(!scroll.scroll(&mut at, outside, ScrollKind::Fingers, TouchPhase::Moved));
            assert!(scroll.scroll(&mut at, point(px(-10.), px(-15.)), ScrollKind::Fingers, TouchPhase::Moved));
            assert_eq!(at, point(px(-10.), px(-15.)));
            assert!(scroll.scroll(&mut at, point(px(-100.), px(-200.)), ScrollKind::Glide, TouchPhase::Moved));
            assert_eq!(at, point(px(-50.), px(-100.)));
            settings.appearance.reduce_motion = Some(false);
            look(settings);
            assert_eq!(scroll.offset(at), (at, false));
            assert!(!scroll.stretched());
        });
    }

    #[test]
    fn desktop_subscribers_follow_a_bottom_surface_without_a_panel_change() {
        in_private_session(&["Bottom"], |_, _| {
            let display = Bounds::new(point(px(0.), px(0.)), size(px(1280.), px(800.)));
            let (tx, rx) = mpsc::channel();
            let mut layout = area(1280);
            layout[0].desktop_exclusions.push(olo_protocol::Frame { x: 1080, y: 650, width: 200, height: 150 });
            apply_usable(layout);
            on_free_areas_changed(move || tx.send(desktop_area_in(display).exclusions).unwrap());
            assert_eq!(rx.recv_timeout(TEST_GUARD).unwrap(), [Bounds::new(point(px(1080.), px(650.)), size(px(200.), px(150.)))]);
            apply_usable(area(1280));
            assert!(rx.recv_timeout(TEST_GUARD).unwrap().is_empty());
        });
    }

    #[test]
    fn tracker_and_deskbar_start_with_the_settings_received_during_setup() {
        in_private_session(&["one connection"], |_, socket| {
            let listener = UnixListener::bind(&socket).unwrap();
            let server = std::thread::spawn(move || {
                let mut conn = connect(&listener);
                // The open connection still works. A second settings
                // request from the window loop can no longer reach it.
                std::fs::remove_file(&socket).unwrap();
                expect_subscription(&mut conn);
                answer(&mut conn, [Reply::Ok]);
                assert!(matches!(heard(&mut conn), Request::GetSettings));
                answer(&mut conn, [Reply::Settings { settings: Settings::default() }]);
                assert!(matches!(heard(&mut conn), Request::UsableAreas));
                answer(&mut conn, [Reply::UsableAreas { areas: area(600) }]);
                assert!(matches!(heard(&mut conn), Request::Outputs));
                let mut settings = Settings::default();
                settings.tracker.column_width = 316;
                settings.deskbar.main_display_only = true;
                answer(&mut conn, [Reply::Event { event: Event::SettingsChanged { settings } }, Reply::Outputs { outputs: output(false) }]);
            });
            let (send, received) = mpsc::channel();
            crate::app::run_with_settings("olo.test.startup-settings", move |app, settings| {
                send.send(settings.map(|s| (s.tracker.column_width, s.deskbar.main_display_only))).unwrap();
                app.quit();
            });
            server.join().unwrap();
            assert_eq!(received.recv_timeout(TEST_GUARD).unwrap(), Some((316, true)));
        });
    }

    #[test]
    fn the_theme_follows_changes_during_startup_and_reconnect() {
        in_private_session(&["reconnect"], |_, socket| {
            let listener = UnixListener::bind(socket).unwrap();
            let server = std::thread::spawn(move || {
                theme_cycle(&listener, 600, "fr", ThemeMode::Dark);
                theme_cycle(&listener, 700, "ja", ThemeMode::Light);
            });
            let (tx, rx) = mpsc::channel();
            on_free_areas_changed(move || {
                let display = Bounds::new(point(px(0.0), px(0.0)), size(px(1280.0), px(800.0)));
                let width = usable_area_in(display).unwrap().width;
                let correct_hdr = !olo_interface::set_display_hdr("test-output", width % 2 == 1);
                let _ = tx.send((width, olo_kit_base::words::current().code, palette().mode, correct_hdr));
            });
            init();
            server.join().unwrap();
            for expected in [(600, "fr", ThemeMode::Dark, true), (601, "fr", ThemeMode::Dark, true), (700, "ja", ThemeMode::Light, true), (701, "ja", ThemeMode::Light, true)] {
                assert_eq!(rx.recv_timeout(TEST_GUARD).unwrap(), expected);
            }
        });
    }

    #[test]
    fn the_theme_recovers_after_a_failed_startup_handshake() {
        in_private_session(&["timeout", "eof", "missing socket"], |case, socket| {
            let listener = (case != "missing socket").then(|| UnixListener::bind(&socket).unwrap());
            let eof = case == "eof";
            let typed = case != "timeout";
            let (resume, resume_rx) = mpsc::channel();
            let server = std::thread::spawn(move || {
                if let Some(listener) = &listener {
                    let mut stalled = connect(listener);
                    expect_subscription(&mut stalled);
                    answer(&mut stalled, [Reply::Ok]);
                    assert!(matches!(heard(&mut stalled), Request::GetSettings));
                    if eof {
                        stalled.get_ref().shutdown(std::net::Shutdown::Write).unwrap();
                    }
                    assert_eq!(stalled.read(&mut [0]).unwrap(), 0);
                }
                resume_rx.recv_timeout(TEST_GUARD).unwrap();

                let listener = listener.unwrap_or_else(|| UnixListener::bind(socket).unwrap());
                let mut older = connect(&listener);
                expect_subscription(&mut older);
                answer(&mut older, [Reply::Error { message: "unknown usable areas".into() }]);
                assert!(matches!(heard(&mut older), Request::SubscribeTo { events } if events == [EventKind::Settings, EventKind::Outputs]));
                if !typed {
                    answer(&mut older, [Reply::Error { message: "unknown subscribe_to".into() }]);
                    assert!(matches!(heard(&mut older), Request::Subscribe));
                }
                answer(&mut older, [Reply::Ok]);
                assert!(matches!(heard(&mut older), Request::GetSettings));
                answer(&mut older, [Reply::Settings { settings: tell_settings("fr", ThemeMode::Dark) }]);
                assert!(matches!(heard(&mut older), Request::UsableAreas));
                answer(&mut older, [Reply::Error { message: "unknown usable_areas".into() }]);
                assert!(matches!(heard(&mut older), Request::Outputs));
                answer(&mut older, [Reply::Outputs { outputs: Vec::new() }, Reply::Event { event: Event::SettingsChanged { settings: tell_settings("de", ThemeMode::Dark) } }]);
            });
            init();
            assert_eq!(olo_kit_base::words::current().code, "en");
            resume.send(()).unwrap();
            server.join().unwrap();
            wait_for_language("de");
            assert!(USABLE.read().unwrap().is_empty());
        });
    }

    fn wait_for_language(language: &str) {
        let until = Instant::now() + TEST_GUARD;
        while olo_kit_base::words::current().code != language && Instant::now() < until {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(olo_kit_base::words::current().code, language);
    }

    #[test]
    fn the_theme_starts_and_retries_when_the_socket_queue_is_full() {
        in_private_session(&["full queue"], |_, socket| {
            let listener = UnixListener::bind(&socket).unwrap();
            // SAFETY: listener owns a live Unix socket. Linux allows one
            // connection to wait to be accepted with this backlog.
            assert_eq!(unsafe { libc::listen(listener.as_raw_fd(), 0) }, 0);
            let queued = UnixStream::connect(socket).unwrap();
            let (started, startup) = mpsc::channel();
            std::thread::spawn(move || {
                init();
                started.send(()).unwrap();
            });
            startup.recv_timeout(Duration::from_secs(7)).expect("theme startup blocked on a full accept queue");
            assert_eq!(olo_kit_base::words::current().code, "en");
            drop(queued);
            drop(listener.accept().unwrap());
            theme_cycle(&listener, 600, "fr", ThemeMode::Dark);
            wait_for_language("fr");
        });
    }

    #[test]
    fn the_theme_times_out_a_snapshot_with_a_trickling_reply() {
        in_private_session(&["partial reply"], |_, socket| {
            let listener = UnixListener::bind(socket).unwrap();
            let (resume, resume_rx) = mpsc::channel();
            let server = std::thread::spawn(move || {
                let mut slow = connect(&listener);
                expect_subscription(&mut slow);
                answer(&mut slow, [Reply::Ok]);
                assert!(matches!(heard(&mut slow), Request::GetSettings));
                answer(&mut slow, [Reply::Settings { settings: tell_settings("de", ThemeMode::Dark) }]);
                assert!(matches!(heard(&mut slow), Request::UsableAreas));
                answer(&mut slow, [Reply::UsableAreas { areas: area(600) }]);
                assert!(matches!(heard(&mut slow), Request::Outputs));

                let mut reply = serde_json::to_vec(&Reply::Outputs { outputs: Vec::new() }).unwrap();
                reply.push(b'\n');
                for byte in &reply[..6] {
                    if slow.get_mut().write_all(&[*byte]).is_err() {
                        break;
                    }
                    std::thread::sleep(Duration::from_millis(650));
                }
                let _ = slow.get_mut().write_all(&reply[6..]);
                drop(slow);

                resume_rx.recv_timeout(TEST_GUARD).unwrap();
                theme_cycle(&listener, 700, "fr", ThemeMode::Dark);
            });
            init();
            assert_eq!(olo_kit_base::words::current().code, "en", "theme startup accepted a reply completed after the handshake deadline");
            resume.send(()).unwrap();
            server.join().unwrap();
            wait_for_language("fr");
        });
    }

    /// A window's display (its bounds, in the desktop's points) finds its
    /// own room for windows among what app_server said: the area whose
    /// middle is on it; none for a display it said nothing of.
    #[test]
    fn a_display_finds_its_own_usable_area() {
        let area = |x, w| olo_protocol::Frame { x, y: 0, width: w, height: 800 };
        let old = serde_json::json!({"output": "eDP-1", "area": area(0, 1104)});
        *USABLE.write().unwrap() =
            vec![serde_json::from_value(old).unwrap(), UsableArea { output: "DP-1".into(), area: area(1360, 1664), free: Some(area(1360, 1840)), desktop_exclusions: vec![area(3000, 200)] }];
        let display = |x: f32, w: f32| Bounds::new(point(px(x), px(0.0)), size(px(w), px(800.0)));
        assert_eq!(usable_area_in(display(0.0, 1280.0)), Some(area(0, 1104)));
        assert_eq!(usable_area_in(display(1280.0, 1920.0)), Some(area(1360, 1664)));
        assert_eq!(free_area_in(display(0.0, 1280.0)), None);
        assert_eq!(free_area_in(display(1280.0, 1920.0)), Some(display(80.0, 1840.0)));
        assert!(desktop_area_in(display(0., 1280.)).exclusions.is_empty());
        assert_eq!(desktop_area_in(display(1280., 1920.)).exclusions, [display(1720., 200.)]);
        assert_eq!(usable_area_in(display(-1920.0, 1920.0)), None);
        USABLE.write().unwrap().clear();
    }
}
