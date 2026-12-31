//! The layout lint of every panel (`cargo ui-lint`; HACKING, "The layout
//! lint"): each drawn headlessly at its window's size, light and dark at
//! 1×, 1.5× and 2×, with the longest things real machines show (made-up
//! long display and device names), and nothing may run past its area,
//! sit over another control, or be found by the layout review. No
//! app_server and no devices: the panels' links answer with their test
//! data (`cfg(test)`).

use olo_kit::{
    WindowOptions,
    lint::{Lint, assert_clean},
    words::label_name,
};
use olo_protocol::{Mode, OutputInfo, PowerStatus, Settings};

use crate::{
    PanelView, Prefs,
    panel::{Page, Panel},
    server::Server,
};

/// Two displays with names as long as real ones come.
fn outputs() -> Vec<OutputInfo> {
    let mode = |width, height, refresh| Mode { width, height, refresh };
    let display = |name: &str, make: &str, model: &str, size, modes: Vec<Mode>, scale, position, main, number| OutputInfo {
        name: name.into(),
        attachment: None,
        key: format!("{make} {model}"),
        make: make.into(),
        model: model.into(),
        physical_size_mm: size,
        current_mode: modes.first().cloned(),
        modes,
        scale,
        position,
        rotation: 0,
        effective_rotation: None,
        logical_bounds: None,
        main,
        mirror_of: None,
        off: false,
        dark: false,
        brightness: Some(0.62),
        number,
        // (The built-in one's facts: the Display panel's tallest.)
        panel: (number == Some(0)).then(|| olo_protocol::panels::Panel {
            ppi: Some(254.0),
            internal: true,
            technology: olo_protocol::panels::Technology::MiniLed,
            refresh_hz: 120.0,
            text_why: "Shown at 2× or more: text is drawn exactly as designed, as on Retina displays.".into(),
            ..Default::default()
        }),
        // (The built-in one varies its refresh rate, off.)
        vrr: (number == Some(0)).then_some(false),
        // (The built-in one wide and HDR, on: the Colour tab's tallest.)
        color: (number == Some(0)).then(|| olo_protocol::color::DisplayColor {
            primaries: Some(olo_color::Primaries::DISPLAY_P3),
            peak_nits: Some(1600.0),
            full_nits: Some(1000.0),
            pq: true,
            ..Default::default()
        }),
        color_mode: (number == Some(0)).then_some(olo_protocol::color::ColorMode::Accurate),
        hdr: (number == Some(0)).then_some(true),
        sdr_nits: 203.0,
        hdr_needs_boot: false,
        // (The built-in one a touch screen, taking touches.)
        touch: (number == Some(0)).then_some(true),
        // (And it turns with the computer, its light followed.)
        auto_rotate: (number == Some(0)).then_some(true),
        auto_brightness: (number == Some(0)).then_some(true),
    };
    vec![
        display(
            "eDP-1",
            "Apple Computer Inc",
            "MacBook Pro Liquid Retina XDR Display (16-inch, 2023)",
            (345, 223),
            vec![mode(3456, 2234, 120_000), mode(3024, 1964, 120_000), mode(1728, 1117, 60_000)],
            2.0,
            (0, 0),
            true,
            Some(0),
        ),
        display(
            "DP-2",
            "Dell Inc.",
            "DELL UltraSharp U4025QW 40\" Curved Thunderbolt Hub Monitor",
            (946, 399),
            vec![mode(5120, 2160, 120_000), mode(3840, 2160, 60_000)],
            1.5,
            (3456, 0),
            false,
            Some(1),
        ),
        // The smallest screen Olo is laid out for: 1280 × 800 points
        // (a 13" laptop at 2×). Every panel's window fits it (`fits`:
        // 736 tall), else it scrolls, which the lint finds.
        display("HDMI-A-1", "Ancor Communications Inc", "ASUS VS228", (476, 268), vec![mode(1280, 800, 60_000)], 1.0, (-1280, 0), false, Some(-1)),
    ]
}

/// What every window shares, as the lint has it: the defaults, the
/// made-up displays. (One lint works at a time: `Lint::new` waits.)
fn fresh() {
    crate::set_for_tests(fresh_prefs());
}

/// [`fresh`]'s.
pub(super) fn fresh_prefs() -> Prefs {
    crate::form::EVERY_RESET.store(false, std::sync::atomic::Ordering::Relaxed);
    static STYLES: std::sync::OnceLock<std::sync::Arc<olo_kit::FontFamilyStyles>> = std::sync::OnceLock::new();
    let family = olo_kit::style::MONO_FONT;
    let styles = STYLES.get_or_init(|| std::sync::Arc::new(olo_kit::text_system().monospaced_font_styles(family).unwrap()));
    Prefs {
        settings: Some(Settings::default()),
        fonts: Some(Ok(vec![family.into()].into())),
        fonts_loading: false,
        font_styles: [(family.to_owned(), Ok(styles.clone()))].into(),
        font_styles_loading: Default::default(),
        outputs: outputs(),
        outputs_in: true,
        holds: Vec::new(),
        power: Some(PowerStatus { brightness: Some(0.62), keyboard_backlight: Some(0.4), ..Default::default() }),
        server: Server::detached(),
        windows: Vec::new(),
        history: Default::default(),
    }
}

/// Clicks what `window` shows as `role`, by the start of its `name`, and says
/// what it shows then.
pub(super) fn click(window: &olo_kit::WindowHandle<PanelView>, role: &'static str, name: &'static str) -> Vec<olo_kit::commands::UiNode> {
    const HANG_GUARD: std::time::Duration = std::time::Duration::from_secs(75);
    let (tx, rx) = std::sync::mpsc::channel();
    window.with(move |cx| {
        cx.refresh();
        cx.flush_then(move |cx| {
            let nodes = cx.agent_nodes();
            let bounds =
                nodes.iter().find(|n| n.role == role && n.name.as_ref().is_some_and(|text| text.starts_with(olo_kit::words::tr(name)))).unwrap_or_else(|| panic!("missing {role} {name}")).bounds;
            tx.send([true, false].map(|down| cx.headless_button(bounds.center(), olo_kit::MouseButton::Left, down))).unwrap();
        });
    });
    for queued in rx.recv_timeout(HANG_GUARD).unwrap() {
        queued.recv_timeout(HANG_GUARD).unwrap();
    }
    // The display acknowledges an input event when it queues it. The
    // looper can still be showing the previous frame, even after the
    // handler invalidates the view. Read the tree after the next draw.
    olo_kit::lint::drawn(window, |cx| olo_kit::agent::tree(cx).nodes)
}

#[test]
fn an_agent_screen_has_no_bluetooth_controls_in_either_panel() {
    if olo_kit::lint::own_program_with("lint::an_agent_screen_has_no_bluetooth_controls_in_either_panel", |child| {
        child.env("OLO_SCREEN", "private-agent").env("OLO_REAL_SESSION", "1").env("DBUS_SYSTEM_BUS_ADDRESS", "unix:path=/nonexistent").env_remove("OLO_BLUETOOTH_DEMO").env_remove("OLO_PHONE_DEMO");
    })
    .is_some()
    {
        return;
    }
    let mut lint = Lint::new();
    fresh();
    for panel in [Panel::Bluetooth, Panel::Phone] {
        let (w, h) = PanelView::design(panel);
        let options = WindowOptions::new(panel.window_title(), w, h).fits_content();
        let nodes = lint.tree_after(&options, move |cx| PanelView::new(panel, Settings::default(), cx), |_, _| {});
        let shows = |text| nodes.iter().any(|n| n.name.as_deref() == Some(text) || n.value.as_deref() == Some(text));
        assert!(shows(olo_kit::words::tr("Bluetooth isn’t available on this screen.")), "{}", panel.window_title());
        assert!(!nodes.iter().any(|n| n.role == "CheckBox" && n.name.as_deref() == Some(olo_kit::words::tr("Bluetooth"))));
        for action in ["Turn On Bluetooth", "Pair", "Connect", "Disconnect", "Search", "Searching…"] {
            assert!(!shows(olo_kit::words::tr(action)), "{action}");
        }
    }
}

#[test]
fn open_panels_follow_language_changes_without_losing_the_selected_tab() {
    use olo_kit::lint::{drawn, nodes, settle};
    if olo_kit::lint::own_program_with(std::thread::current().name().unwrap(), |child| {
        child.env("OLO_LANGUAGE", "en");
    })
    .is_some()
    {
        return;
    }

    let _lint = Lint::new();
    fresh();
    let panel = Panel::HotCorners;
    let (width, height) = PanelView::design(panel);
    let options = WindowOptions { fixed: true, ..WindowOptions::new(panel.window_title(), width, height).fits_content() };
    let corners = olo_kit::open_window(options, move |cx| PanelView::new(panel, Settings::default(), cx));
    let panel = Panel::Performance;
    let options = WindowOptions::new(panel.window_title(), 700.0, 700.0).fits_content();
    let performance = olo_kit::open_window(options, move |cx| PanelView::new(panel, Settings::default(), cx));
    let panel = Panel::Backgrounds;
    let (width, height) = PanelView::design(panel);
    let options = WindowOptions { fixed: true, ..WindowOptions::new(panel.window_title(), width, height).fits_content() };
    let backgrounds = olo_kit::open_window(options, move |cx| PanelView::new(panel, Settings::default(), cx));
    settle(&corners);
    settle(&performance);
    settle(&backgrounds);
    click(&performance, "Tab", "Watchdog");

    for language in ["fr", "ja", "nl", "ru", "en"] {
        olo_kit::words::set(language);
        for window in [&corners, &performance, &backgrounds] {
            window.update(|_, cx| cx.invalidate());
            settle(window);
        }
        let (width, title) = drawn(&corners, |cx| (f32::from(cx.viewport_size().width), cx.window_title()));
        let menus = nodes(&corners).into_iter().filter(|n| n.role == "ComboBox").collect::<Vec<_>>();
        assert_eq!(menus.len(), 4);
        assert!(menus.iter().all(|m| !m.offscreen && m.x >= 0.0 && m.x + m.width <= width), "{language}, {width}: {menus:?}");
        assert_eq!(width, PanelView::design(Panel::HotCorners).0);
        assert_eq!(title.as_ref(), Panel::HotCorners.window_title());
        assert_eq!(drawn(&performance, |cx| f32::from(cx.viewport_size().width)), 700.0);
        assert_eq!(drawn(&performance, |cx| cx.window_title()).as_ref(), Panel::Performance.window_title());
        assert!(nodes(&performance).iter().any(|n| n.role == "Tab" && n.name.as_deref() == Some(olo_kit::words::tr("Watchdog")) && n.selected == Some(true)));
        let hint = olo_kit::words::tr("A picture of your own");
        assert!(drawn(&backgrounds, olo_kit::review::drawn_text).iter().any(|t| t.label == hint), "{language} should show {hint}");
    }
    backgrounds.close();
    corners.close();
    performance.close();
}

fn check_translated_panel(language: &str, panel: Panel) {
    crate::test_language::in_language(language, || {
        let mut lint = Lint::new();
        fresh();
        let (width, height) = PanelView::design(panel);
        let options = WindowOptions { fixed: true, ..WindowOptions::new(panel.window_title(), width, height).fits_content() };
        let found = lint.window(&options, move |cx| PanelView::new(panel, Settings::default(), cx));
        assert_clean(panel.title(), &found);
    });
}

#[test]
fn translated_layout_keeps_all_three_rgb_digits_in_russian() {
    check_translated_panel("ru", Panel::Backgrounds);
}

#[test]
fn the_account_search_hint_follows_the_window_language() {
    use olo_kit::lint::{drawn, nodes, settle};
    crate::test_language::in_language("en", || {
        let _lint = Lint::new();
        fresh();
        let panel = Panel::Integrations;
        let at = panel.section_called("IMAP").unwrap();
        let (w, h) = panel.design();
        let window = olo_kit::open_window(WindowOptions::new(panel.window_title(), w, h).fits_content(), move |cx| PanelView::at(panel, at, Settings::default(), cx));
        for lang in ["en", "nl", "ru", "en"] {
            olo_kit::words::set(lang);
            window.update(|_, cx| cx.invalidate());
            settle(&window);
            let hint = olo_kit::words::tr("Find an account…");
            assert!(nodes(&window).iter().any(|n| n.role == "TextInput" && n.name.as_deref() == Some(hint)), "{lang} {hint}");
            assert!(drawn(&window, olo_kit::review::drawn_text).iter().any(|t| t.label == hint), "{lang} {hint}");
        }
        window.close();
    });
}

#[test]
fn translated_layout_shows_the_whole_french_password_manager_tab() {
    check_translated_panel("fr", Panel::Security);
}

/// Doctor cut the Russian Performance row while the tree still gave
/// agents its whole name. Check the room the window gives that row.
#[test]
fn translated_sections_fit_beside_the_doctor_page() {
    use olo_kit::widgets::sidebar::{Row, width};

    // The language belongs to the process.
    if olo_kit::lint::own_program_with("lint::translated_sections_fit_beside_the_doctor_page", |child| {
        child.env("OLO_LANGUAGE", "ru");
    })
    .is_some()
    {
        return;
    }

    let mut lint = Lint::new();
    fresh();
    assert_eq!(olo_kit::words::current().code, "ru");
    let panel = Panel::Doctor;
    let (w, h) = PanelView::design(panel);
    let options = WindowOptions::new(panel.window_title(), w, h).fits_content();
    let nodes = lint.tree_after(&options, move |cx| PanelView::new(panel, Settings::default(), cx), |_, _| {});
    let row = Row::new("performance", "Performance");
    let shown = nodes.iter().find(|n| n.role == "Tab" && n.name.as_deref() == Some(row.label.as_ref())).unwrap();
    let needed = width(&[row]);
    // The drawn row stops one pixel before the sidebar's edge at 1×.
    assert!(shown.width + 1.0 >= needed, "{shown:?} needs {needed} pt with its edge");
    assert!(panel.design().0 >= Panel::Power.size().0 as f32 + needed);
    let least = panel.narrowest().unwrap();
    assert!(least <= w && w <= olo_kit::screen_room_across());
    assert!(least >= needed + Panel::Performance.least_width().unwrap());
}

#[test]
fn an_empty_app_rules_table_can_highlight_both_settings_by_their_headings() {
    let _lint = Lint::new();
    let mut settings = Settings::default();
    settings.tiling.floating_apps.clear();
    settings.tiling.app_workspaces.clear();
    settings.tiling.app_opacity = Some(Vec::new());
    crate::set_for_tests(Prefs { settings: Some(settings.clone()), ..fresh_prefs() });
    let panel = Panel::Windows;
    let (w, h) = panel.design();
    let window = olo_kit::open_window(WindowOptions::new(panel.window_title(), w, h).fits_content(), move |cx| PanelView::new(panel, settings, cx));
    click(&window, "Tab", "App Rules");
    olo_kit::lint::settle(&window);
    for name in ["Always float", "Open on"] {
        let shown = olo_kit::words::tr(name);
        assert!(
            olo_kit::lint::drawn(&window, move |cx| {
                olo_kit::agent::tree(cx).nodes.iter().any(|n| n.role == "ColumnHeader" && !n.offscreen && n.name.as_deref() == Some(shown)) && olo_kit::spotlight::show(cx, None, shown)
            }),
            "the {name} column is not reachable"
        );
    }
    window.close();
}

#[test]
fn file_type_results_open_the_right_kind_inside_an_app_pane() {
    let mut lint = Lint::new();
    fresh();
    for panel in [Panel::Tracker, Panel::Chrome, Panel::StyledEdit, Panel::Viewer] {
        let (w, h) = panel.design();
        let options = WindowOptions::new(panel.window_title(), w, h).fits_content();
        let nodes = lint.tree_after(
            &options,
            move |cx| PanelView::new(panel, Settings::default(), cx),
            |v, cx| {
                for (tab, name) in [("Open With", None), ("Default Apps", Some("Email links"))] {
                    olo_kit::View::message(v, crate::PanelMsg::Show { tab: Some(tab.into()), group: None, name: name.map(String::from) }, cx);
                }
            },
        );
        let label = olo_kit::words::tr("Email links");
        assert!(nodes.iter().any(|n| n.role == "ComboBox" && n.name.as_deref() == Some(label)), "{panel:?} did not show {label}");
    }
}

#[test]
fn the_pointer_menu_keeps_its_theme_while_appearance_reopens() {
    use std::{fs, sync::mpsc};

    let mut lint = Lint::new();
    let scratch = test_dir::new("olo-pointer-themes-");
    let icons = scratch.path().join("icons");
    fs::create_dir_all(icons.join("studio/cursors")).unwrap();
    fs::write(icons.join("studio/index.theme"), "[Icon Theme]\nName=Studio Pointer\n").unwrap();
    let folder = icons.clone();
    let scan = move || olo_xdg::cursors::themes_in(std::slice::from_ref(&folder));
    crate::appearance::read_pointer_themes(scan.clone()).join().unwrap();

    let mut settings = Settings::default();
    settings.appearance.pointer = Some("studio".into());
    crate::set_for_tests(Prefs { settings: Some(settings.clone()), ..fresh_prefs() });
    let panel = Panel::Appearance;
    let (width, height) = PanelView::design(panel);
    let options = WindowOptions::new(panel.window_title(), width, height);
    let mut pointer_shown = || {
        let settings = settings.clone();
        lint.tree_after(&options, move |cx| PanelView::new(panel, settings.clone(), cx), |_, _| {})
            .into_iter()
            .find(|node| node.role == "ComboBox" && node.name.as_deref() == Some(label_name(olo_kit::words::tr("Pointer:"))))
            .and_then(|node| node.value)
    };
    assert_eq!(pointer_shown().as_deref(), Some("Studio Pointer"));

    let (resume, wait) = mpsc::channel();
    let worker = crate::appearance::read_pointer_themes(move || {
        wait.recv().expect("the second Appearance window closed before the scan could continue");
        scan()
    });
    let during_refresh = pointer_shown();
    resume.send(()).unwrap();
    worker.join().unwrap();
    assert_eq!(during_refresh.as_deref(), Some("Studio Pointer"));
}

#[ignore = "live: rendering, headless windows"]
#[test]
fn ui_lint_password_manager_follows_the_server() {
    let mut lint = Lint::new();
    let language = olo_kit::words::current().code;
    if language != "en" {
        return;
    }
    for (one, old) in [(false, false), (true, false), (false, true)] {
        let mut settings = Settings::default();
        let p = &mut settings.security.passwords;
        if one {
            p.manager = olo_protocol::PasswordManager::OnePassword;
        }
        p.manager_omitted.0 = old;
        p.unlock_with_screen_omitted.0 = old;
        crate::set_for_tests(Prefs { settings: Some(settings.clone()), ..fresh_prefs() });
        if old {
            // An unrelated Undo must not enable controls on an older server.
            let mut prefs = crate::prefs();
            prefs.edit(|s| s.security.passwords.lock_minutes = 30);
            prefs.undo_redo(false);
        }
        let panel = Panel::Security;
        let (w, h) = panel.design();
        let options = WindowOptions::new(panel.window_title(), w, h).fits_content();
        let tree = lint.trees(&options, move |cx| PanelView::new(panel, settings.clone(), cx));
        let (_, nodes) = tree.iter().find(|(name, _)| name.as_deref() == Some("Password Manager")).unwrap();
        let enabled = |name: &str, role: &str| nodes.iter().find(|n| n.name.as_deref() == Some(name) && n.role == role).map(|n| n.enabled);
        assert_eq!(enabled("1Password", "RadioButton"), Some(!old));
        assert_eq!(enabled("Use this manager for SSH and Git", "CheckBox"), Some(!old));
        assert_eq!(enabled("Unlock with the screen", "CheckBox"), (!one).then_some(!old));
        assert_eq!(enabled("Open 1Password", "Button"), one.then_some(true));
        assert_eq!(enabled("Olo Passwords Settings…", "Button"), Some(true));
    }
}

#[ignore = "live: rendering, headless windows"]
#[test]
fn ui_lint_security_controls_are_on_their_own_tabs() {
    let mut lint = Lint::new();
    fresh();
    if olo_kit::words::current().code != "en" {
        return;
    }
    let mut locations = std::collections::BTreeMap::<String, Vec<_>>::new();
    for panel in [Panel::Security, Panel::ScreenSaver, Panel::Power, Panel::Passwords] {
        let (w, h) = panel.design();
        let options = WindowOptions::new(panel.window_title(), w, h).fits_content();
        for (tab, nodes) in lint.trees(&options, move |cx| PanelView::new(panel, Settings::default(), cx)) {
            for node in nodes {
                if let Some(name) = node.name {
                    locations.entry(label_name(&name).to_owned()).or_default().push((panel, tab.clone().unwrap_or_default()));
                }
            }
        }
    }
    for (name, tab) in [
        ("Lock on sleep and follow the settings below", "Screen Lock"),
        ("Never lock by itself", "Screen Lock"),
        ("Lock when the displays turn off", "Screen Lock"),
        ("Lock when you walk away", "Screen Lock"),
        ("Lock after idle for", "Password Manager"),
        ("Olo Passwords Settings…", "Password Manager"),
        ("Copy a code no tab is waiting for", "Codes & Secrets"),
    ] {
        assert_eq!(locations.get(name), Some(&vec![(Panel::Security, tab.to_owned())]), "{name}");
    }
    // The saver's password lock is beside its start too.
    for name in ["Password lock", "Lock after the screen saver starts"] {
        assert_eq!(locations.get(name), Some(&vec![(Panel::Security, "Screen Lock".to_owned()), (Panel::ScreenSaver, "Fade".to_owned())]), "{name}");
    }
    let links = &locations["Screen Lock…"];
    assert!(links.iter().any(|(panel, _)| *panel == Panel::ScreenSaver));
    assert!(links.iter().any(|(panel, _)| *panel == Panel::Power));
    assert_eq!(links.len(), 2);
}

#[ignore = "live: rendering, headless windows"]
#[test]
fn ui_lint_never_pauses_the_saved_controls_only_on_a_supported_host() {
    let mut lint = Lint::new();
    let panel = Panel::Security;
    let (w, h) = panel.design();
    let options = WindowOptions::new(panel.window_title(), w, h).fits_content();
    for policy in [None, Some(true), Some(false)] {
        let mut settings = Settings::default();
        settings.security.never_lock_by_itself = policy;
        settings.screen_saver.enabled = true;
        settings.screen_saver.run_minutes = 5;
        settings.screen_saver.lock = true;
        settings.screen_saver.set_lock_delay(30);
        settings.power.lock_when_away_seconds = 60;
        crate::set_for_tests(Prefs { settings: Some(settings.clone()), ..fresh_prefs() });
        {
            let mut p = crate::prefs();
            p.edit(|s| s.power.lock_on_display_off = !s.power.lock_on_display_off);
            p.undo_redo(false);
            assert!(p.settings.as_ref() == Some(&settings));
        }
        let tree = lint.trees(&options, move |cx| PanelView::new(panel, settings.clone(), cx));
        if olo_kit::words::current().code != "en" {
            continue;
        }
        let (_, nodes) = tree.iter().find(|(name, _)| name.as_deref() == Some("Screen Lock")).unwrap();
        let enabled = |name: &str| nodes.iter().find(|n| n.name.as_deref().is_some_and(|s| label_name(s) == name)).map(|n| n.enabled);
        assert_eq!(enabled("Never lock by itself"), Some(policy.is_some()));
        for name in ["Password lock", "Lock after the screen saver starts", "Lock when the displays turn off", "Lock when you walk away"] {
            assert_eq!(enabled(name), Some(policy != Some(true)), "{name}");
        }
        for name in ["Power…", "Screen Saver…"] {
            assert_eq!(enabled(name), Some(true), "{name}");
        }
    }
}

/// Both pages with the saver's password lock show its delay and when it
/// comes, and Screen Lock shows no battery timeout on a computer without a
/// battery.
#[ignore = "live: rendering, headless windows"]
#[test]
fn ui_lint_screen_lock_shows_when_the_screen_locks_and_the_displays_turn_off() {
    let mut lint = Lint::new();
    if olo_kit::words::current().code != "en" {
        return;
    }
    // On battery the displays turn off first, and lock the screen as they do.
    for (battery, on_battery, total) in [(false, false, "10 minutes and 5 seconds"), (true, false, "10 minutes and 5 seconds"), (true, true, "5 minutes")] {
        let mut settings = Settings::default();
        settings.security.never_lock_by_itself = Some(false);
        settings.screen_saver.enabled = true;
        settings.screen_saver.run_minutes = 10;
        settings.screen_saver.lock = true;
        settings.screen_saver.set_lock_delay(5);
        settings.power.display_off_minutes = 20;
        settings.power.battery_display_off_minutes = Some(5);
        let policy = olo_protocol::power_mode::State { percent: battery.then_some(79), on_battery, ..Default::default() };
        crate::set_for_tests(Prefs { settings: Some(settings.clone()), power: Some(PowerStatus { policy, ..Default::default() }), ..fresh_prefs() });
        let [saver, security] = [(Panel::ScreenSaver, "Fade"), (Panel::Security, "Screen Lock")].map(|(panel, tab)| {
            let (w, h) = panel.design();
            let options = WindowOptions::new(panel.window_title(), w, h).fits_content();
            let settings = settings.clone();
            let tree = lint.trees(&options, move |cx| PanelView::new(panel, settings.clone(), cx));
            tree.into_iter().find(|(name, _)| name.as_deref() == Some(tab)).unwrap().1
        });
        for nodes in [&saver, &security] {
            let delay = nodes.iter().find(|n| n.role == "Slider" && n.name.as_deref() == Some("Lock after the screen saver starts")).expect("the delay's slider");
            assert_eq!(delay.value.as_deref(), Some("5 seconds"));
            let lines: Vec<_> = nodes.iter().filter_map(|n| n.name.as_deref()).filter(|name| name.starts_with("Locks after")).collect();
            assert_eq!(lines, [format!("Locks after {total} without use.")], "battery: {battery}, in use: {on_battery}");
        }
        let nodes = &security;
        let timeout = if battery { "Display timeout on battery: 5 minutes. Plugged in: 20 minutes." } else { "Display timeout: 20 minutes." };
        let notes: Vec<_> = nodes.iter().filter_map(|n| n.name.as_deref()).filter(|name| name.starts_with("Display timeout")).collect();
        assert_eq!(notes, [timeout], "battery: {battery}");
    }
}

/// Wait for the looper to take both halves of the click.
fn click_button(window: &olo_kit::WindowHandle<PanelView>, label: &'static str) {
    const HANG_GUARD: std::time::Duration = std::time::Duration::from_secs(75);
    let (tx, rx) = std::sync::mpsc::channel();
    window.with(move |cx| {
        cx.flush_then(move |cx| {
            let button = cx.agent_nodes().into_iter().find(|n| n.role == "Button" && n.name.as_ref().is_some_and(|name| name.as_ref() == olo_kit::words::tr(label))).expect(label).bounds;
            let point = olo_kit::point(button.origin.x + button.size.width / 2.0, button.origin.y + button.size.height / 2.0);
            tx.send([true, false].map(|down| cx.headless_button(point, olo_kit::MouseButton::Left, down))).unwrap();
        });
    });
    for queued in rx.recv_timeout(HANG_GUARD).unwrap() {
        queued.recv_timeout(HANG_GUARD).unwrap();
    }
    let _ = olo_kit::lint::nodes(window);
}

#[test]
fn experimental_checkbox_can_be_reverted_reset_and_undone() {
    let _lint = Lint::new();
    fresh();
    let panel = Panel::Experimental;
    let (w, h) = panel.design();
    let window = olo_kit::open_window(WindowOptions::new(panel.title(), w, h).fits_content(), move |cx| PanelView::new(panel, Settings::default(), cx));
    let enabled = || crate::prefs().settings.as_ref().unwrap().otalk_enabled();
    assert!(!enabled());
    for button in ["Revert", "Defaults"] {
        click(&window, "CheckBox", "Enable OTalk");
        assert!(enabled());
        click(&window, "Button", button);
        assert!(!enabled());
    }
    crate::prefs().undo_redo(false);
    assert!(enabled());
    crate::prefs().undo_redo(true);
    assert!(!enabled());
    window.close();
}

#[test]
fn the_preferences_search_uses_the_current_profiles_key_names() {
    crate::test_language::in_language("de", || {
        use olo_protocol::shortcuts::{KeyboardProfile, Platform};
        for (platform, key) in [(Platform::Beos, "Option"), (Platform::Windows, "Windows"), (Platform::Mac, "⌘")] {
            olo_kit_base::keys::set(&KeyboardProfile::builtin(platform));
            let tap = crate::destinations("Befehlspalette", false);
            let tap = tap.iter().find(|r| r.panel == "keyboard" && r.name.contains("Befehlspalette")).unwrap();
            assert!(tap.name.contains(key), "{platform:?} shows {}", tap.name);
            let shift = crate::destinations("Hyper Umschalt", false);
            let shift = shift.iter().find(|r| r.panel == "keyboard").unwrap();
            assert_eq!(shift.name.contains('⇧'), platform == Platform::Mac);
        }
    });
}

#[test]
fn experimental_is_searchable_before_otalk_is_enabled() {
    let panel = "experimental";
    for enabled in [false, true] {
        let results = crate::destinations("Experimental", enabled);
        assert!(results.iter().any(|item| item.panel == panel && item.setting.is_none()));
        let otalk = crate::destinations("otalk", enabled);
        assert_eq!(otalk.len(), usize::from(enabled));
        if enabled {
            assert_eq!(otalk[0].panel, panel);
            let setting = otalk[0].setting.unwrap();
            assert_eq!((setting.name, setting.tab, setting.group, setting.role), ("Enable OTalk", "", "", "CheckBox"));
        }
    }
}

#[test]
fn preferences_home_lists_every_panel_and_finds_settings_in_both_tabs() {
    let mut lint = Lint::new();
    fresh();
    let options = WindowOptions::new("Preferences", 746., 200.).fits_content();
    let tabs = lint.trees(&options, crate::Launcher::new);
    assert_eq!(tabs.len(), 2);
    for ((_, nodes), panels) in tabs.iter().zip([Panel::ALL, Panel::APPS]) {
        let buttons: Vec<_> = nodes.iter().filter(|n| n.role == "Button" && !n.offscreen).filter_map(|n| n.name.as_deref()).collect();
        for &panel in panels {
            let name = olo_kit::words::tr(panel.title());
            assert_eq!(buttons.iter().filter(|s| **s == name).count(), 1, "{panel:?}: {buttons:?}");
        }
    }
    for (query, panel) in [
        ("hot corners", Panel::HotCorners),
        ("trackpad", Panel::Touchpad),
        ("mail model", Panel::Mail),
        ("desktop colour", Panel::Backgrounds),
        ("everything else's brightness", Panel::Display),
        ("everything else’s brightness", Panel::Display),
        ("favour the front app", Panel::Power),
    ] {
        let nodes = lint.tree_after(&options, crate::Launcher::new, move |v, cx| v.search.update(cx, |s, cx| s.choose(query, cx)));
        assert!(nodes.iter().any(|n| n.role == "Row" && n.name.as_deref().is_some_and(|name| name.contains(olo_kit::words::tr(panel.title())))), "{query}: {nodes:?}");
    }
}

#[test]
fn changing_language_keeps_the_selected_setting_in_preferences_search() {
    use olo_kit::lint::{drawn, nodes, settle};
    crate::test_language::in_language("en", || {
        let _lint = Lint::new();
        fresh();
        let window = olo_kit::open_window(WindowOptions::new("Preferences", 746., 200.).fits_content(), crate::Launcher::new);
        window.update(|v, cx| v.search.update(cx, |s, cx| s.choose("keyboard", cx)));
        settle(&window);
        window.update(|v, cx| {
            let row = v.results.iter().position(|r| r.panel == "keyboard" && r.setting.is_some_and(|s| s.tab == "Shortcuts" && s.name == "Profile")).unwrap();
            v.selection.select_row(row);
            v.selection.reveal(cx, row);
            cx.invalidate();
        });
        for language in ["en", "fr", "en"] {
            olo_kit::words::set(language);
            window.update(|_, cx| cx.invalidate());
            settle(&window);
            let rows = nodes(&window);
            let selected = rows.iter().find(|n| n.role == "Row" && n.selected == Some(true)).expect("selected search result");
            let label = selected.name.as_deref().unwrap();
            assert!(!selected.offscreen && ["Profile", "Keyboard", "Shortcuts"].iter().all(|key| label.contains(olo_kit::words::tr(key))), "{language} {label}");
            assert!(rows.iter().any(|n| n.value.as_deref() == Some("keyboard") && n.name.as_deref() == Some(olo_kit::words::tr("Find a setting…"))));
            assert_eq!(drawn(&window, |cx| cx.window_title()).as_ref(), olo_kit::words::tr("Preferences"));
        }
        window.close();
    });
}

#[ignore = "live: rendering, headless windows"]
#[test]
fn ui_lint_preferences_home() {
    let mut lint = Lint::new();
    fresh();
    let options = WindowOptions::new("Preferences", 746., 200.).fits_content();
    assert_clean("Preferences", &lint.window(&options, crate::Launcher::new));
}

/// Filtering makes the second widget the first visible row. Removing
/// that row must leave the first widget and the workspace pager alone.
#[test]
fn removing_a_filtered_widget_and_undoing_it_keeps_the_other_widgets() {
    use olo_protocol::deskbar::{Measure, Widget};
    let _lint = Lint::new();
    let mut settings = Settings::default();
    settings.deskbar.widgets = vec![Widget::new(11, Measure::Memory { swap: false }), Widget::new(29, Measure::Cpu { cores: false }), Widget::new(38, Measure::WorkspacePager)];
    crate::set_for_tests(Prefs { settings: Some(settings.clone()), ..fresh_prefs() });
    let panel = Panel::Deskbar;
    let (w, h) = panel.design();
    let opened = settings.clone();
    let window = olo_kit::open_window(WindowOptions::new(panel.title(), w, h).fits_content(), move |cx| {
        let mut v = PanelView::new(panel, opened, cx);
        let crate::panel::State::Deskbar(st) = &mut v.state else { unreachable!() };
        st.show_tab("Widgets");
        st.search.update(cx, |s, cx| s.choose(olo_kit::words::tr("CPU"), cx));
        v
    });

    click_button(&window, "Remove");
    window.close();
    let mut prefs = crate::prefs();
    let widgets = &prefs.settings.as_ref().unwrap().deskbar.widgets;
    assert_eq!(widgets.iter().map(|w| w.id).collect::<Vec<_>>(), [11, 38]);
    prefs.undo_redo(false);
    assert_eq!(prefs.settings.as_ref().unwrap().deskbar.widgets, settings.deskbar.widgets);
}

/// Keyboard Profile's Reset puts back what its box shows, to what the
/// profile's own platform comes with. It emptied the list of saved profiles,
/// and it made an untouched Windows profile a Mac's.
#[test]
fn a_keyboard_profiles_reset_keeps_the_saved_profiles_and_the_platform() {
    use olo_protocol::shortcuts::{CommandKey, Hyper, HyperKey, HyperTap, KeyboardProfile, Platform};

    let _lint = Lint::new();
    // Preferences with the profile `named`, as `change` leaves it, in use.
    let open = |named: &str, change: fn(&mut KeyboardProfile)| {
        let mut settings = Settings::default();
        let k = &mut settings.keyboard;
        for own in ["Mine", "Travel"] {
            k.profile.shortcuts.insert("lock".into(), vec!["Ctrl+Cmd+L".into()]);
            k.save_profile_as(own);
            k.profile = KeyboardProfile::builtin(Platform::Mac);
        }
        assert!(k.pick_profile(named));
        change(&mut k.profile);
        k.profile_changed();
        let k = k.clone();
        crate::set_for_tests(Prefs { settings: Some(settings.clone()), ..fresh_prefs() });
        let panel = Panel::Keyboard;
        let (w, h) = panel.design();
        let window = olo_kit::open_window(WindowOptions::new(panel.window_title(), w, h).fits_content(), move |cx| PanelView::new(panel, settings, cx));
        click(&window, "Tab", "Shortcuts");
        olo_kit::lint::settle(&window);
        let nodes = olo_kit::lint::nodes(&window);
        (window, nodes, k)
    };
    let keys = |p: &mut KeyboardProfile| {
        (p.command_key, p.caps_lock_control, p.palette_on_tap) = (CommandKey::Alt, !p.caps_lock_control, !p.palette_on_tap);
        p.hyper = Hyper { key: HyperKey::CapsLock, shift: true, tap: HyperTap::Escape, ..Default::default() };
    };
    for (named, change, then) in [
        // As the Mac's comes again. What was saved of the change stays.
        ("Mac", keys as fn(&mut KeyboardProfile), "Mac"),
        // Its own shortcuts stay, and so does its name.
        (
            "Mac",
            |p: &mut KeyboardProfile| {
                p.palette_on_tap = true;
                p.shortcuts.insert("lock".into(), vec!["Ctrl+Cmd+K".into()]);
            },
            "Mac (Customized)",
        ),
        ("Mine", keys, "Mine"),
        ("Windows", keys, "Windows"),
        ("BeOS", keys, "BeOS"),
    ] {
        let (window, _, before) = open(named, change);
        click(&window, "Button", "Reset");
        window.close();
        let mut prefs = crate::prefs();
        let k = prefs.settings.as_ref().unwrap().keyboard.clone();
        let platform = before.profile.platform;
        assert_eq!(k.profile, KeyboardProfile { name: then.into(), shortcuts: before.profile.shortcuts.clone(), ..KeyboardProfile::builtin(platform) }, "{named}");
        // The profile in use is saved as it is now, under a name of its
        // own. No other changed, and none is gone.
        let saved: Vec<_> = before.profiles.iter().map(|p| if p.name == then { k.profile.clone() } else { p.clone() }).collect();
        assert_eq!(k.profiles, saved, "{named}");
        prefs.undo_redo(false);
        assert_eq!(prefs.settings.as_ref().unwrap().keyboard, before, "{named}: undone");
    }
    // Nothing to put back: no Reset. A changed shortcut is All Default Keys'.
    for (named, change) in [("Windows", (|_| ()) as fn(&mut KeyboardProfile)), ("BeOS", |_| ()), ("Mine", |_| ())] {
        let (window, nodes, _) = open(named, change);
        window.close();
        assert!(nodes.iter().any(|n| n.role == "ComboBox" && n.name.as_deref() == Some("Command key")), "{named}: {nodes:?}");
        let tap = match named {
            "BeOS" => "Tap Option (the Super key) on its own for the command palette",
            "Windows" => "Tap the Windows key on its own for the command palette",
            _ => "Tap ⌘ (the Super key) on its own for the command palette",
        };
        assert!(nodes.iter().any(|n| n.name.as_deref() == Some(tap)), "{named}: missing {tap}");
        assert!(!nodes.iter().any(|n| n.name.as_deref() == Some("Reset")), "{named}");
    }
}

/// Opening Modules must show the selection, even for a saved module
/// near the end of the list. The clock belongs to all modules.
#[test]
fn the_screen_saver_opens_with_its_selected_row_and_clock_in_view() {
    let mut lint = Lint::new();
    let panel = Panel::ScreenSaver;
    let (w, h) = panel.design();
    let options = WindowOptions::new(panel.window_title(), w, h).fits_content();
    for (saved, selected, time) in [(None, "Night Shift", false), (Some("SuperString"), "SuperString", true), (Some("Olo"), "Orrery", false)] {
        let mut settings = Settings::default();
        if let Some(name) = saved {
            settings.screen_saver.module = name.into();
            settings.screen_saver.show_time = time;
        }
        crate::set_for_tests(Prefs { settings: Some(settings.clone()), ..fresh_prefs() });
        let tabs = lint.trees(&options, move |cx| PanelView::new(panel, settings.clone(), cx));
        let (_, nodes) = tabs.iter().find(|(tab, _)| tab.as_deref() == Some(olo_kit::words::tr("Modules"))).unwrap();
        let row = nodes.iter().find(|n| n.role == "ListItem" && n.selected == Some(true)).unwrap();
        assert_eq!(row.name.as_deref(), Some(olo_kit::words::tr(selected)));
        assert!(!row.offscreen && row.height >= olo_kit::metrics::LIST_ROW, "{row:?}");
        let clock = nodes.iter().find(|n| n.role == "CheckBox" && n.name.as_deref() == Some(olo_kit::words::tr("Show the time"))).unwrap();
        assert!(!clock.offscreen && clock.checked == Some(time), "{clock:?}");
    }
}

/// The Screen Saver box's Reset is there for a lock delay that isn't the
/// default, whenever the saver starts, and leaves that start alone.
#[ignore = "live: rendering, headless windows"]
#[test]
fn ui_lint_screen_lock_reset_follows_the_lock_delay() {
    let mut lint = Lint::new();
    let panel = Panel::Security;
    let (w, h) = panel.design();
    let options = WindowOptions::new(panel.window_title(), w, h).fits_content();
    let defaults = Settings::default().screen_saver;
    for (run, delay, reset) in [(defaults.run_minutes * 2, defaults.lock_delay(), false), (defaults.run_minutes, 5, true), (defaults.run_minutes * 2, 60, true)] {
        let mut settings = Settings::default();
        settings.screen_saver.set_run_minutes(run);
        settings.screen_saver.set_lock_delay(delay);
        crate::set_for_tests(Prefs { settings: Some(settings.clone()), ..fresh_prefs() });
        let tree = lint.trees(&options, move |cx| PanelView::new(panel, settings.clone(), cx));
        let (_, nodes) = tree.iter().find(|(name, _)| name.as_deref() == Some(olo_kit::words::tr("Screen Lock"))).unwrap();
        let resets = nodes.iter().filter(|n| n.role == "Button" && n.name.as_deref() == Some(olo_kit::words::tr("Reset"))).count();
        assert_eq!(resets, usize::from(reset), "saver after {run} minutes, lock {delay} seconds later");
        if reset {
            let settings = crate::prefs().settings.clone().unwrap();
            let window = olo_kit::open_window(options.clone(), move |cx| {
                let mut view = PanelView::new(panel, settings, cx);
                let crate::panel::State::Security(st) = &mut view.state else { unreachable!() };
                crate::security::show_tab(st, "Screen Lock");
                view
            });
            click_button(&window, "Reset");
            window.close();
        }
        let saved = crate::prefs().settings.as_ref().unwrap().screen_saver.clone();
        assert_eq!((saved.run_minutes, saved.lock_delay()), (run, defaults.lock_delay()));
        // Another start isn't another delay.
        for start in [180, 1] {
            crate::prefs().edit(|s| s.screen_saver.set_run_minutes(start));
            let settings = crate::prefs().settings.clone().unwrap();
            let tree = lint.trees(&options, move |cx| PanelView::new(panel, settings.clone(), cx));
            let (_, nodes) = tree.iter().find(|(name, _)| name.as_deref() == Some(olo_kit::words::tr("Screen Lock"))).unwrap();
            let slider = nodes.iter().find(|n| n.role == "Slider" && n.name.as_deref() == Some(olo_kit::words::tr("Lock after the screen saver starts"))).unwrap();
            assert_eq!(slider.value.as_deref(), Some(olo_kit::words::tr("Immediately")));
            assert!(!nodes.iter().any(|n| n.role == "Button" && n.name.as_deref() == Some(olo_kit::words::tr("Reset"))));
        }
    }
}

/// With an app_server from before the lock's delay in seconds and the
/// number of a security key's touches, Defaults and Revert on their pages
/// are there only for what it can put back. They stayed enabled, and a
/// click changed nothing.
#[ignore = "live: rendering, headless windows"]
#[test]
fn ui_lint_an_older_server_offers_no_reset_that_changes_nothing() {
    let mut lint = Lint::new();
    let mut settings = Settings::default();
    settings.security.never_lock_by_itself = None;
    settings.screen_saver.lock_delay_seconds = None;
    settings.security.keys.touches = None;
    // Its lock can be set to come before the saver starts, and then comes
    // as the saver does.
    let mut early = settings.clone();
    early.screen_saver.lock_minutes = 1;
    let mut locks = settings.clone();
    locks.screen_saver.lock = true;
    let mut never = settings.clone();
    never.security.keys.three_touches_type = false;
    let lock = [("defaults", &settings, Some(false)), ("an early lock", &early, None), ("password lock on", &locks, Some(true))];
    let keys = [("defaults", &settings, Some(false)), ("no touch types", &never, Some(true))];
    for (panel, tab, cases) in [(Panel::ScreenSaver, "Fade", &lock[..]), (Panel::Security, "Screen Lock", &lock[..]), (Panel::Security, "Sign In", &keys[..])] {
        for &(case, settings, defaults) in cases {
            crate::set_for_tests(Prefs { settings: Some(settings.clone()), ..fresh_prefs() });
            let (w, h) = panel.design();
            let options = WindowOptions::new(panel.window_title(), w, h).fits_content();
            let settings = settings.clone();
            let tree = lint.trees(&options, move |cx| PanelView::new(panel, settings.clone(), cx));
            let (_, nodes) = tree.iter().find(|(name, _)| name.as_deref() == Some(olo_kit::words::tr(tab))).unwrap();
            let enabled = |label: &'static str| nodes.iter().find(|n| n.role == "Button" && n.name.as_deref() == Some(olo_kit::words::tr(label))).expect(label).enabled;
            if let Some(defaults) = defaults {
                assert_eq!(enabled("Defaults"), defaults, "{tab}, {case}");
            }
            assert!(!enabled("Revert"), "{tab}, {case}: nothing has changed since the window opened");
        }
    }
}

/// The Bluetooth panel sends a person to the AirPods panel for this
/// setting only while AirPods of theirs are in its list. The window grows
/// for the note, and the buttons stay where they are: the pointer may be
/// on one.
#[ignore = "live: rendering, headless windows"]
#[test]
fn ui_lint_bluetooth_points_to_the_airpods_panel_for_airpods_alone() {
    let mut lint = Lint::new();
    fresh();
    let panel = Panel::Bluetooth;
    let (w, h) = panel.design();
    let options = WindowOptions::new(panel.window_title(), w, h).fits_content();
    // Whether it points there, how high the window is, and where the buttons
    // right under its list are.
    let mut shown = || {
        let said = Some(olo_kit::words::tr("For AirPods, set this in Preferences ▸ AirPods."));
        let nodes = lint.trees(&options, move |cx| PanelView::new(panel, Settings::default(), cx)).swap_remove(0).1;
        let search = nodes.iter().find(|n| n.role == "Button" && n.name.as_deref() == Some(olo_kit::words::tr("Searching…"))).expect("the first button");
        (nodes.iter().any(|n| n.name.as_deref() == said || n.value.as_deref() == said), nodes[0].height, search.y)
    };
    let (pointed, height, buttons) = shown();
    assert!(pointed && height > h, "the test's devices have a pair: {height}");
    // (The panel's own link, made as it opened; its devices are put back
    // for the other tests, which wait for this one's lint.)
    let link = crate::bluetooth::link(olo_kit::Proxy::new(|_| {}));
    let was = link.shared.lock().unwrap().status.clone();
    let with = |paired: Option<bool>| {
        let mut status = was.clone().unwrap().unwrap();
        status.devices.retain_mut(|d| {
            let airpods = d.modalias.as_deref().is_some_and(olo_system::airpods::is_airpods);
            if airpods {
                d.paired = paired == Some(true);
            }
            !airpods || paired.is_some()
        });
        link.shared.lock().unwrap().status = Some(Ok(status));
    };
    with(Some(false));
    let unpaired = shown();
    with(None);
    let none = shown();
    link.shared.lock().unwrap().status = was.clone();
    assert_eq!(unpaired, (false, h, buttons), "AirPods near by, but another person's");
    assert_eq!(none, (false, h, buttons), "other headphones alone");

    let refusal = "Bluetooth couldn’t connect to the Studio headphones in the recording room because the headset refused the connection. Put the headset in pairing mode and choose Connect again.";
    let saved = link.shared.lock().unwrap().error.replace(refusal.into());
    let nodes = lint.trees(&options, move |cx| PanelView::new(panel, Settings::default(), cx)).swap_remove(0).1;
    link.shared.lock().unwrap().error = saved;
    let message = nodes.iter().find(|n| n.name.as_deref() == Some(refusal)).expect("the Bluetooth refusal");
    assert!(message.x + message.width <= nodes[0].width && message.height > olo_kit::metrics::CONTROL_HEIGHT, "refusal outside the pane: {message:?}");
}

/// The menu of a security key's touches offers what app_server knows: one
/// from before the number of them, three or never. That stays so after a
/// choice, its Undo and Reset, which all write the number. (Fault: “After
/// one touch” chosen there, which that app_server takes for three.)
#[ignore = "live: rendering, headless windows"]
#[test]
fn ui_lint_an_older_server_is_offered_the_touches_it_knows() {
    use olo_kit::{lint::drawn, menu};

    let _lint = Lint::new();
    if olo_kit::words::current().code != "en" {
        return;
    }
    let every = ["After one touch", "After two touches in a row", "After three touches in a row", "Never"];
    for (touches, offered) in [(None, &every[2..]), (Some(3), &every[..])] {
        let mut settings = Settings::default();
        settings.security.keys.touches = touches;
        crate::set_for_tests(Prefs { settings: Some(settings.clone()), ..fresh_prefs() });
        let panel = Panel::Security;
        let (w, h) = panel.design();
        let window = olo_kit::open_window(WindowOptions::new(panel.window_title(), w, h).fits_content(), move |cx| PanelView::new(panel, settings, cx));
        click(&window, "Tab", "Sign In");
        // The menu opened: what it offers, and the one chosen.
        let open = || {
            click(&window, "ComboBox", "Type the key’s code");
            let items = drawn(&window, menu::shown).expect("the menu opens").items;
            let actions = items.into_iter().filter_map(|item| if let menu::MenuItem::Action(a) = item { Some((a.label.to_string(), a.checked)) } else { None });
            let (offered, checked): (Vec<_>, Vec<_>) = actions.unzip();
            let chosen = offered[checked.iter().position(|checked| *checked).expect("one is chosen")].clone();
            (offered, chosen)
        };
        let choose = |i: usize| assert!(drawn(&window, move |cx| menu::choose_shown(cx, &i.to_string())), "choice {i}");
        let typed = || {
            let keys = crate::prefs().settings.as_ref().unwrap().security.keys.clone();
            (keys.three_touches_type, keys.touches.is_some())
        };
        let is = |chosen: &str| (offered.iter().map(|o| o.to_string()).collect::<Vec<_>>(), chosen.to_owned());
        assert_eq!(open(), is(every[2]), "as it opens");
        choose(offered.len() - 1);
        assert_eq!((open(), typed()), (is("Never"), (false, touches.is_some())), "Never chosen");
        choose(offered.len() - 1);
        click(&window, "Button", "Reset");
        assert_eq!((open(), typed()), (is(every[2]), (true, touches.is_some())), "after Reset");
        choose(offered.len() - 2);
        crate::prefs().undo_redo(false);
        assert_eq!((open(), typed()), (is("Never"), (false, touches.is_some())), "after Undo");
        window.close();
    }
}

/// app_server upgraded while Preferences is open: Revert, Undo and Redo
/// still put back the touches there were. (Fault: with one touch chosen
/// after it, Revert left one, and stayed enabled. Undo and Redo of a choice
/// made before it changed nothing.)
#[ignore = "live: rendering, headless windows"]
#[test]
fn ui_lint_touches_go_back_after_the_server_is_upgraded() {
    let _lint = Lint::new();
    let older = |on: bool| {
        let mut settings = Settings::default();
        (settings.security.keys.three_touches_type, settings.security.keys.touches) = (on, None);
        settings
    };
    let chosen = || {
        let keys = crate::prefs().settings.as_ref().unwrap().security.keys.clone();
        assert_eq!(keys.three_touches_type, keys.touches() > 0);
        keys.touches
    };
    let upgraded = |touches: u8| {
        let mut settings = Settings::default();
        settings.security.keys.set_touches(touches);
        let mut prefs = crate::prefs();
        let edit = prefs.server.latest_edit();
        prefs.message(crate::Msg::Settings(settings.into(), edit));
    };
    crate::set_for_tests(Prefs { settings: Some(older(true)), ..fresh_prefs() });
    let panel = Panel::Security;
    let (w, h) = panel.design();
    let window = olo_kit::open_window(WindowOptions::new(panel.window_title(), w, h).fits_content(), move |cx| PanelView::new(panel, older(true), cx));
    click(&window, "Tab", "Sign In");
    let revert = || click(&window, "Button", "Revert").into_iter().find(|n| n.role == "Button" && n.name.as_deref() == Some(olo_kit::words::tr("Revert"))).unwrap().enabled;

    // Never chosen, and then the upgrade.
    crate::prefs().edit(|s| s.security.keys.set_touches(0));
    assert_eq!(chosen(), None);
    upgraded(0);
    crate::prefs().undo_redo(false);
    assert_eq!(chosen(), Some(3), "Undo of Never");
    crate::prefs().undo_redo(true);
    assert_eq!(chosen(), Some(0), "Redo of it");
    // Another number chosen elsewhere meanwhile.
    upgraded(1);
    crate::prefs().undo_redo(false);
    assert_eq!(chosen(), Some(3), "Undo of Never over one touch");
    crate::prefs().edit(|s| s.security.keys.set_touches(1));
    assert!(revert(), "one touch isn't what it opened with");
    assert_eq!(chosen(), Some(3), "Revert");
    assert!(!revert(), "nothing is left to put back");
    crate::prefs().undo_redo(false);
    assert_eq!(chosen(), Some(1), "Undo of Revert");
    window.close();
}

#[ignore = "live: rendering, headless windows"]
#[test]
fn ui_lint_every_panel() {
    let mut lint = Lint::new();
    fresh();
    let mut found = Vec::new();
    // Every panel, and every section of every app's pane beside its
    // sidebar (a page the desktop has too is drawn there as well: it is
    // laid out again in the pane). (AirPods isn't in the launcher's grid,
    // but is a panel all the same.) Then again with every box's Reset
    // showing, as when changed.
    let shown: Vec<(Panel, usize)> = Panel::every().chain([Panel::AirPods]).flat_map(|panel| (0..panel.sections().len().max(1)).map(move |at| (panel, at))).collect();
    let resets = shown.iter().filter(|(panel, at)| panel.page(*at).resettable()).map(|shown| (*shown, true));
    for ((panel, at), every_reset) in shown.iter().map(|shown| (*shown, false)).chain(resets) {
        crate::form::EVERY_RESET.store(every_reset, std::sync::atomic::Ordering::Relaxed);
        let (w, h) = panel.design();
        // (As Preferences opens it: following what it shows.)
        let options = WindowOptions::new(panel.window_title(), w, h).fits_content();
        let name = if olo_kit::words::current().code == "de" {
            olo_kit::words::lookup(panel.title()).unwrap_or_else(|| panic!("{} has no German window title", panel.title()))
        } else {
            olo_kit::words::tr(panel.title())
        };
        let title = if Panel::APPS.contains(&panel) || matches!(panel, Panel::Deskbar | Panel::Notifications | Panel::Phone) { olo_kit::tr!("{} Preferences", name) } else { name.to_owned() };
        assert_eq!(options.title.as_ref(), title, "{} window title", panel.arg());
        // Room kept for what the lint doesn't draw (Telegram's sign-in:
        // a QR code to scan, and the code and password steps; a finger
        // being enrolled in Touch ID: what to do, a progress bar and
        // Cancel), and in a pane the room a section has under it that is
        // shorter than the pane's tallest (a tab view's page there is
        // empty to the pane's foot, by that much).
        let page = panel.page(at);
        let state = match page {
            Page::Whole(Panel::Integrations) => 240.0,
            Page::Accounts(tabs) if tabs.contains(&"Telegram") => 240.0,
            Page::Whole(Panel::Security) => 100.0,
            _ => 0.0,
        };
        lint.keeps_room(state + (h - page.size().1 as f32).max(0.0), "a state the lint doesn't draw; a pane's shorter sections");
        // (A pane is one size: no section of it makes its window taller
        // than it opens, or the window moves as one is chosen.)
        if panel.has_sidebar() {
            lint.keeps_size("a pane is one size, whichever of its sections shows");
        }
        for f in lint.window(&options, move |cx| PanelView::at(panel, at, Settings::default(), cx)) {
            let with = if every_reset { " (every Reset showing)" } else { "" };
            let section = panel.sections().get(at).map(|s| format!(" ▸ {}", s.name)).unwrap_or_default();
            found.push(olo_kit::lint::Found { text: format!("{}{section}{with}: {}", panel.title(), f.text), ..f });
        }
    }
    assert_clean("Preferences' panels", &found);
}

#[test]
fn terminal_appearance_shows_translated_size_and_theme_names() {
    use olo_kit::lint::{drawn, nodes, settle};
    crate::test_language::in_language("fr", || {
        let _lint = Lint::new();
        let panel = Panel::Terminal;
        let at = panel.section_called("Appearance").unwrap();
        for lang in ["fr", "ru"] {
            olo_kit::words::set(lang);
            fresh();
            let (w, h) = panel.design();
            let window = olo_kit::open_window(WindowOptions::new(panel.window_title(), w, h).fits_content(), move |cx| PanelView::at(panel, at, Settings::default(), cx));
            settle(&window);
            // Agents get the whole choice. The paint review keeps only its
            // first 28 characters, but a shortened choice records its full text.
            let fields = nodes(&window);
            let (ink, cuts) = drawn(&window, |cx| (olo_kit::review::drawn_text(cx), cx.cut_texts()));
            for key in ["Size:", "In light:", "In dark:"] {
                let name = label_name(olo_kit::words::tr(key));
                let field = fields.iter().find(|n| n.role == "ComboBox" && !n.offscreen && n.name.as_deref() == Some(name)).unwrap_or_else(|| panic!("missing {lang} {name} in {fields:?}"));
                let value = field.value.as_deref().unwrap();
                let seen: Vec<_> =
                    ink.iter().filter(|t| (field.y..field.y + field.height).contains(&t.baseline) && (field.x..field.x + field.width).contains(&t.left)).map(|t| t.label.as_str()).collect();
                assert!(!cuts.iter().any(|(_, whole)| whole.as_str() == value), "{lang} {name} cuts off {value:?}, drew {seen:?}");
                assert!(seen.iter().any(|s| value.starts_with(*s)), "{lang} {name} expected {value:?}, drew {seen:?}");
            }
            window.close();
        }
    });
}

#[ignore = "live: rendering, headless windows"]
#[test]
fn ui_lint_terminal_appearance() {
    let mut lint = Lint::new();
    let (w, h) = Panel::Terminal.design();
    let options = WindowOptions::new(Panel::Terminal.window_title(), w, h).fits_content();
    let at = Panel::Terminal.sections().iter().position(|section| section.name == "Appearance").unwrap();
    let long = "North Coast Type Foundry Monospaced Book Extended";
    for family in [long, "Retired Typewriter"] {
        let mut p = fresh_prefs();
        let styles = p.font_styles[olo_kit::style::MONO_FONT].clone().unwrap();
        assert!(!styles.styles.is_empty());
        p.fonts = Some(Ok(vec![olo_kit::SharedString::new(long)].into()));
        p.font_styles.insert(long.into(), Ok(styles));
        let mut settings = Settings::default();
        settings.terminal.font_family = family.into();
        settings.terminal.font_style = "Retired Medium".into();
        settings.terminal.look.text_size = 18.0;
        p.settings = Some(settings.clone());
        crate::set_for_tests(p);
        lint.keeps_size("Terminal's Appearance fits its pane");
        let found = lint.window(&options, move |cx| PanelView::at(Panel::Terminal, at, settings.clone(), cx));
        assert_clean("Terminal's Appearance", &found);
    }
}

/// StyledEdit's Saving section with its chosen folder gone: the problem
/// note under the menu, which the panel lint, at the defaults, never
/// draws. The folder is looked at as the page draws, on a worker; here it
/// is looked at first, so the page is drawn with the answer.
#[ignore = "live: rendering, headless windows"]
#[test]
fn ui_lint_styled_edit_saving_with_its_folder_missing() {
    let mut lint = Lint::new();
    fresh();
    let (w, h) = Panel::StyledEdit.design();
    let options = WindowOptions::new(Panel::StyledEdit.window_title(), w, h).fits_content();
    let at = Panel::StyledEdit.sections().iter().position(|section| section.name == "Saving").unwrap();
    let gone = std::path::Path::new("/run/media/ada/Scratch Disk for the Residents’ Association");
    crate::styled_edit::look_now(gone);
    let mut settings = Settings::default();
    olo_kit::save_folder::choose(&mut settings, "olo-styled-edit", Some(gone));
    lint.keeps_room((h - Page::StyledEdit.size().1 as f32).max(0.0), "a pane's shorter sections");
    lint.keeps_size("a pane is one size, whichever of its sections shows");
    let found = lint.window(&options, move |cx| PanelView::at(Panel::StyledEdit, at, settings.clone(), cx));
    assert_clean("StyledEdit's Saving with its folder missing", &found);
}

/// StyledEdit's Saving section while the usual folders are read on a
/// worker: the menu turned off with the folder in use in it, as wide as
/// it will be. (Read at once on most computers, so the panel lint never
/// draws it.) Its chosen folder is gone too, so the problem note is
/// under it.
#[ignore = "live: rendering, headless windows"]
#[test]
fn ui_lint_styled_edit_saving_while_its_folders_are_read() {
    let mut lint = Lint::new();
    fresh();
    let (w, h) = Panel::StyledEdit.design();
    let options = WindowOptions::new(Panel::StyledEdit.window_title(), w, h).fits_content();
    let at = Panel::StyledEdit.sections().iter().position(|section| section.name == "Saving").unwrap();
    let gone = std::path::Path::new("/run/media/ada/Minutes of the residents’ association, November 2026");
    crate::styled_edit::look_now(gone);
    let _held = crate::styled_edit::hold_folders();
    let mut settings = Settings::default();
    olo_kit::save_folder::choose(&mut settings, "olo-styled-edit", Some(gone));
    lint.keeps_room((h - Page::StyledEdit.size().1 as f32).max(0.0), "a pane's shorter sections");
    lint.keeps_size("a pane is one size, whichever of its sections shows");
    let found = lint.window(&options, move |cx| PanelView::at(Panel::StyledEdit, at, settings.clone(), cx));
    assert_clean("StyledEdit's Saving while its folders are read", &found);
}

/// Deskbar's widget editor for each kind of widget, chosen (the panel
/// lint sees the list alone, none chosen): the made-up machine's devices
/// as long as real ones' names, and a Token Manager widget of each look
/// with every quota real pools have said, as many and as long (Ben,
/// 2026-11-13: his ran out of the window as a row of check boxes, which
/// no lint had drawn).
#[ignore = "live: rendering, headless windows"]
#[test]
fn ui_lint_deskbar_widgets() {
    use olo_protocol::deskbar::{Look, Measure, Widget};
    let mut lint = Lint::new();
    let mut widgets: Vec<Widget> = Measure::kinds().into_iter().enumerate().map(|(i, k)| Widget::new(i as u32 + 1, k)).collect();
    let claude = ["5-hour", "Weekly", "Weekly Fable", "Weekly Opus", "Weekly Claude Code", "Weekly Overage Included", "Overage"];
    let codex = ["5-hour", "Weekly", "GPT-5.3-Codex-Spark 5-hour", "GPT-5.3-Codex-Spark Weekly", "Code Review Weekly"];
    // All chosen, a heatmap: the field's longest, and the note under Colour.
    let mut heat = Widget::new(100, Measure::pool("claude", &claude));
    heat.look = Look::Heatmap;
    widgets.push(heat);
    widgets.push(Widget::new(101, Measure::pool("codex", &[])));
    let mut settings = Settings::default();
    settings.deskbar.widgets = widgets.clone();
    let sources = olo_system::meters::Sources {
        cores: 24,
        gpus: vec![("0000:01:00.0".into(), "NVIDIA RTX PRO 2000 Blackwell Generation Laptop GPU".into())],
        disks: vec![("nvme0n1".into(), "Samsung SSD 990 PRO with Heatsink 4TB".into())],
        volumes: vec![("/run/media/someone/Photographs and Home Videos 2026".into(), "Photographs and Home Videos 2026".into())],
        interfaces: vec![("wlp0s20f3".into(), "Wi-Fi (Intel Wi-Fi 7 BE200 320MHz)".into())],
        sensors: vec![("nvme/Composite".into(), "Samsung SSD 990 PRO with Heatsink 4TB".into())],
        battery: true,
        pool: vec![("claude".into(), claude.map(String::from).to_vec()), ("codex".into(), codex.map(String::from).to_vec())],
    };
    let (w, h) = Panel::Deskbar.size();
    let options = WindowOptions::new(Panel::Deskbar.title(), w as f32, h as f32).fits_content();
    let mut found = Vec::new();
    settings.deskbar.running_group = true;
    for i in 0..=widgets.len() {
        let label = widgets.get(i).map_or_else(|| "Background Applications".to_owned(), |w| format!("{} ({:?})", w.measure.kind_name(), w.look));
        crate::set_for_tests(Prefs { settings: Some(settings.clone()), ..fresh_prefs() });
        let (s, sources) = (settings.clone(), sources.clone());
        let chosen = widgets.get(i).map(|w| w.id);
        for f in lint.window(&options, move |cx| {
            let mut view = PanelView::new(Panel::Deskbar, s.clone(), cx);
            if let crate::panel::State::Deskbar(st) = &mut view.state {
                crate::deskbar::for_lint(st, sources.clone(), chosen);
            }
            view
        }) {
            found.push(olo_kit::lint::Found { text: format!("{label}: {}", f.text), ..f });
        }
    }
    assert_clean("Deskbar's widgets", &found);
}

/// Themes ▸ Customize… (beside the list the panel lint sees): each of its
/// tabs, the chosen theme with something of each changed.
#[ignore = "live: rendering, headless windows"]
#[test]
fn ui_lint_themes_customize() {
    let mut lint = Lint::new();
    fresh();
    let mut settings = Settings::default();
    settings.appearance.look = "catppuccin-macchiato".into();
    let custom = settings.appearance.custom.entry("catppuccin-macchiato".into()).or_default();
    custom.light.insert("tab".into(), "#ff0080".into());
    custom.dark.insert("panel".into(), "#202840".into());
    custom.icons = Some("platinum".into());
    custom.wallpaper = Some("pack:macosx-abstract-5".into());
    let (w, h) = Panel::Themes.size();
    let options = WindowOptions::new(Panel::Themes.title(), w as f32, h as f32).fits_content();
    let mut found = Vec::new();
    for (tab, name) in ["Colors", "Icons", "Wallpaper"].into_iter().enumerate() {
        crate::set_for_tests(Prefs { settings: Some(settings.clone()), ..fresh_prefs() });
        let s = settings.clone();
        for f in lint.window(&options, move |cx| {
            let mut view = PanelView::new(Panel::Themes, s.clone(), cx);
            if let crate::panel::State::Themes(st) = &mut view.state {
                crate::themes::for_lint(st, tab);
            }
            view
        }) {
            found.push(olo_kit::lint::Found { text: format!("{name}: {}", f.text), ..f });
        }
    }
    assert_clean("Themes ▸ Customize", &found);
}

/// Display's Colour tab (beside the Panel tab the panel lint sees): a
/// wide HDR display with HDR on, its tallest.
#[ignore = "live: rendering, headless windows"]
#[test]
fn ui_lint_display_colour() {
    let mut lint = Lint::new();
    fresh();
    let (w, h) = Panel::Display.size();
    let options = WindowOptions::new(Panel::Display.title(), w as f32, h as f32).fits_content();
    let found = lint.window(&options, move |cx| {
        let mut view = PanelView::new(Panel::Display, Settings::default(), cx);
        if let crate::panel::State::Display(st) = &mut view.state {
            crate::display::colour_tab(st);
        }
        view
    });
    assert_clean("Display's Color tab", &found);
}

/// The selected values in Display use the catalog even when a reason or
/// a text mode is composed from several words. Read the actual pop-ups.
#[ignore = "live: rendering, headless windows"]
#[test]
fn ui_lint_display_automatic_choices_are_localized() {
    let mut lint = Lint::new();
    fresh();
    let (w, h) = Panel::Display.size();
    let options = WindowOptions::new(Panel::Display.window_title(), w as f32, h as f32).fits_content();
    let trees = lint.trees(&options, |cx| PanelView::new(Panel::Display, Settings::default(), cx));
    let expected: &[(&str, &str)] = match olo_kit::words::current().code {
        "de" => &[
            ("Verwenden als", "Erweiterter Schreibtisch"),
            ("Technik", "Automatisch: Mini-LED-LCD (von Olo geschätzt)"),
            ("Farbstreifen", "Automatisch: Unbekannt (von Olo geschätzt)"),
            ("Text", "Automatisch: Graustufen mit Hinting"),
        ],
        "en" => &[("Use as", "Extended desktop"), ("Technology", "Automatic: Mini-LED LCD (Olo’s guess)"), ("Stripes", "Automatic: Unknown (Olo’s guess)"), ("Text", "Automatic: Grayscale, hinted")],
        "ja" => &[("使用方法：", "拡張デスクトップ"), ("回転：", "標準")],
        "ru" => &[("Использовать как", "Расширенный рабочий стол"), ("Поворот", "Стандарт")],
        _ => return,
    };
    for &(label, choice) in expected {
        assert!(trees.iter().any(|(_, nodes)| nodes.iter().any(|n| n.role == "ComboBox" && n.name.as_deref() == Some(label) && n.value.as_deref() == Some(choice))), "{label} should show {choice:?}");
    }
}

/// Scheduled adds both times and two sliders. With a gradual shift the
/// footer used to fall below the bottom of a 1280 × 800 screen.
#[ignore = "live: rendering, headless windows"]
#[test]
fn ui_lint_scheduled_night_mode() {
    let mut lint = Lint::new();
    fresh();
    let mut settings = Settings::default();
    let night = &mut settings.appearance.night_light;
    night.mode = olo_protocol::NightLightMode::Scheduled;
    night.gradual = true;
    let (w, h) = Panel::Appearance.size();
    let options = WindowOptions::new(Panel::Appearance.window_title(), w as f32, h as f32).fits_content();
    crate::appearance::read_pointer_themes(Vec::new).join().unwrap();
    for pointer in [None, Some("Missing theme".to_owned())] {
        let mut settings = settings.clone();
        settings.appearance.pointer = pointer;
        crate::prefs().settings = Some(settings.clone());
        let found = lint.window(&options, move |cx| PanelView::new(Panel::Appearance, settings.clone(), cx));
        assert_clean("Appearance with a gradual shift", &found);
    }
}

/// AirPlay & Chromecast with a Chromecast chosen, and with a receiver
/// from before AirPlay 2: the warning of each, which the panel lint, with
/// nothing chosen, never draws, and the row chosen still in sight in the
/// shorter list over it.
#[ignore = "live: rendering, headless windows"]
#[test]
fn ui_lint_airplay_with_a_chromecast_chosen() {
    use crate::{airplay, panel::State};
    let mut lint = Lint::new();
    fresh();
    let (w, h) = Panel::AirPlay.size();
    let options = WindowOptions::new(Panel::AirPlay.window_title(), w as f32, h as f32).fits_content();
    let panel = |change: fn(&mut airplay::State, &mut olo_kit::WindowCx)| {
        move |cx: &mut olo_kit::Cx<PanelView>| {
            let mut view = PanelView::new(Panel::AirPlay, Settings::default(), cx);
            if let State::AirPlay(st) = &mut view.state {
                change(st, cx);
            }
            view
        }
    };
    let found = lint.window(&options, panel(|st, _| airplay::choose(st, "Kitchen")));
    assert_clean("AirPlay & Chromecast with a Chromecast chosen", &found);
    let found = lint.window(&options, panel(|st, _| airplay::choose(st, "Projector in the Meeting Room")));
    assert_clean("AirPlay & Chromecast with an older receiver chosen", &found);
    let found = lint.window(&options, panel(|st, _| airplay::choose(st, "Study")));
    assert_clean("AirPlay & Chromecast with a paired older receiver chosen", &found);

    let nodes = lint.tree_after(&options, panel(|st, cx| airplay::list_more(st, 20, cx)), |view, cx| {
        if let State::AirPlay(st) = &mut view.state {
            airplay::choose(st, "Kitchen");
        }
        cx.notify();
    });
    let one = |role: &str| nodes.iter().find(|n| n.role == role && n.name.as_ref().is_some_and(|name| name.contains("Kitchen"))).unwrap_or_else(|| panic!("no {role}: {nodes:?}"));
    let (row, warning) = (one("Row"), one("Warning"));
    assert!(row.selected == Some(true) && row.height == olo_kit::metrics::LIST_ROW && row.y + row.height < warning.y, "{row:?} {warning:?}");
}

/// Keyboard's Keyboards tab (beside the Keyboard tab the panel lint
/// sees): the made-up keyboards plugged in, the Magic Keyboard with
/// Touch ID among them, known, in its own box with its picture; and an
/// ASUS laptop's own with a Magic Keyboard plugged into it, with the
/// display key's box.
#[ignore = "live: rendering, headless windows"]
#[test]
fn ui_lint_keyboards_tab() {
    let mut lint = Lint::new();
    fresh();
    for asus in [false, true] {
        crate::keyboard::ASUS_DEMO.store(asus, std::sync::atomic::Ordering::Relaxed);
        let (w, h) = Panel::Keyboard.size();
        let options = WindowOptions::new(Panel::Keyboard.title(), w as f32, h as f32).fits_content();
        let found = lint.window(&options, move |cx| {
            let mut view = PanelView::new(Panel::Keyboard, Settings::default(), cx);
            if let crate::panel::State::Keyboard(st) = &mut view.state {
                crate::keyboard::keyboards_tab(st);
            }
            view
        });
        crate::keyboard::ASUS_DEMO.store(false, std::sync::atomic::Ordering::Relaxed);
        assert_clean(if asus { "Keyboard's Keyboards tab on an ASUS laptop" } else { "Keyboard's Keyboards tab" }, &found);
    }
}

/// Other Layouts…, as it opens, searched in, and with a layout selected
/// that doesn't load: that is said at once, in a line it is too long for,
/// and it can't be used.
#[ignore = "live: rendering, headless windows"]
#[test]
fn ui_lint_keyboard_layouts() {
    use crate::keyboard_layouts::{dialog, made_up};

    let mut lint = Lint::new();
    fresh();
    let mut found = Vec::new();
    let mut entries = made_up();
    let german = entries.iter().find(|e| e.is("de", "")).unwrap();
    entries.push(olo_system::xkb_registry::Entry { layout: "missing".into(), name: "Missing (a layout with a name too long for the line under the list)".into(), ..german.clone() });
    for typed in ["", "australia dvorak", "nothing", "missing"] {
        let entries = entries.clone();
        for f in lint.window(&dialog::options(), move |cx| dialog::Dialog::made_up(entries.clone(), typed, cx)) {
            found.push(olo_kit::lint::Found { text: format!("Keyboard Layouts, “{typed}”: {}", f.text), ..f });
        }
    }
    let (_, missing) = lint.trees(&dialog::options(), move |cx| dialog::Dialog::made_up(entries.clone(), "missing", cx)).remove(0);
    // (In the language the lint runs in.)
    let named = |part: &str| missing.iter().find(|n| n.role != "Row" && n.name.as_ref().is_some_and(|name| name.contains(part)));
    let problem = olo_kit::words::tr("Couldn’t load {}. Olo is using {}.").replacen("{}", "Missing (", 1);
    let start = &problem[..problem.find("Missing (").unwrap() + "Missing (".len()];
    assert!(named(start).is_some() && !named(olo_kit::words::tr("Use Layout")).unwrap().enabled, "{missing:?}");
    let unread = lint.window(&dialog::options(), |cx| dialog::Dialog::made_up(Vec::new(), "", cx));
    found.extend(unread.into_iter().map(|f| olo_kit::lint::Found { text: format!("Keyboard Layouts, unread: {}", f.text), ..f }));
    assert_clean("Keyboard Layouts", &found);
}

/// Terminal ▸ General's Command Suggestions in each of its states (the
/// pane's size is the tallest's).
#[ignore = "live: rendering, headless windows"]
#[test]
fn ui_lint_command_suggestions() {
    let mut lint = Lint::new();
    fresh();
    let mut found = Vec::new();
    for (v, name) in crate::complete::lint_states().into_iter().enumerate() {
        let (w, h) = Panel::Terminal.design();
        let options = WindowOptions::new(Panel::Terminal.title(), w, h);
        for f in lint.window(&options, move |cx| {
            crate::complete::LINT.with(|l| l.set(v));
            PanelView::new(Panel::Terminal, Settings::default(), cx)
        }) {
            found.push(olo_kit::lint::Found { text: format!("Terminal, {name}: {}", f.text), ..f });
        }
    }
    assert_clean("Terminal's command suggestions", &found);
}

/// Exercise the host list, local and offline permissions, and the sections
/// supplied by a connected Rex Client in the window an agent sees.
#[ignore = "live: rendering, headless windows"]
#[test]
fn ui_lint_rex_host() {
    use olo_protocol::{RexGrants, RexHost};

    let mut lint = Lint::new();
    let mut settings = Settings::default();
    settings.rex.local.passwords = false;
    for i in 1..=4 {
        settings.rex.hosts.push(RexHost {
            id: format!("host-{i}"),
            label: format!("Host {i}"),
            endpoint: "bad address".into(),
            grants: RexGrants { passwords: true, ..Default::default() },
            ..Default::default()
        });
    }
    // (The hosts the made-up pages are of: `rex_live::made_up`.)
    let far = [("dev-box", "ssh://you@dev-box.example"), ("build", "ssh://you@build.example"), ("nas", "nas.ts.net"), ("staging", "ssh://deploy@staging.example:2222")];
    for (id, endpoint) in far {
        settings.rex.hosts.push(RexHost { id: id.into(), label: id.into(), endpoint: endpoint.into(), ..Default::default() });
    }
    crate::set_for_tests(Prefs { settings: Some(settings.clone()), ..fresh_prefs() });
    let hosts = Panel::Rex.section_called("Hosts").unwrap();
    let (w, h) = Panel::Rex.design();
    for width in [w, 880.0, Panel::Rex.narrowest().unwrap()] {
        let options = WindowOptions::new("Olo Rex Client", width, h).fits_content();
        let view_at = |selection: crate::rex::Selection, section: Option<usize>| {
            let settings = settings.clone();
            move |cx: &mut olo_kit::Cx<PanelView>| {
                let mut view = PanelView::at(Panel::Rex, hosts, settings.clone(), cx);
                if let crate::panel::State::Rex(st) = &mut view.state {
                    st.selected = selection.clone();
                    if let Some(at) = section {
                        st.open(at);
                    }
                }
                view
            }
        };
        let view = |selection: crate::rex::Selection| view_at(selection, None);
        // (Its first section, General, at the same widths.)
        let general = {
            let settings = settings.clone();
            move |cx: &mut olo_kit::Cx<PanelView>| PanelView::new(Panel::Rex, settings.clone(), cx)
        };
        assert_clean(&format!("Rex’s General at {width} points"), &lint.window(&options, general));
        use crate::rex::Selection::{Host, Local};
        assert_clean("Rex Hosts", &lint.window(&options, view(Local)));
        for (key, remote) in [("local", false), ("host-4", true)] {
            let mut nodes = |page| {
                let tab = Some(format!("host:{key}:{page}"));
                lint.tree_after(&options, view(Local), move |v, cx| {
                    olo_kit::View::message(v, crate::PanelMsg::Show { tab, group: None, name: None }, cx);
                })
            };
            let fields = nodes("settings");
            let grants = nodes("permissions");
            let named = |node: &olo_kit::commands::UiNode, text: &'static str| node.name.as_deref().is_some_and(|s| label_name(s) == olo_kit::words::tr(text));
            assert_eq!(fields.iter().find(|n| named(n, "Address") && n.role == "TextInput").map(|n| n.enabled), Some(remote), "{key}: {fields:?}");
            assert!(!fields.iter().any(|n| named(n, "Open links on this computer")));
            assert!(!grants.iter().any(|n| named(n, "Address")));
            assert_eq!(grants.iter().find(|n| named(n, "Get items from Passwords")).and_then(|n| n.checked), Some(remote));
            assert_eq!(grants.iter().any(|n| named(n, "Sign in to other hosts with your SSH keys")), remote);
        }
        for (key, _) in far {
            for (at, name) in crate::rex::SECTIONS.iter().enumerate() {
                let found = lint.window(&options, view_at(Host(key.into()), Some(at)));
                assert_clean(&format!("Rex {key}, {name} at {width} points"), &found);
            }
        }
        if width < w {
            continue;
        }
        // Backups tab: each of its five sub-tabs (Schedule, Files, Backups, Speed, Destination).
        for (sub_idx, sub_name) in olo_diskbackup_ui::words::COMPACT_TABS.iter().enumerate() {
            let settings = settings.clone();
            let found = lint.window(&options, move |cx| {
                let mut view = PanelView::at(Panel::Rex, hosts, settings.clone(), cx);
                if let crate::panel::State::Rex(st) = &mut view.state {
                    st.selected = crate::rex::Selection::Host("dev-box".into());
                    st.open(7);
                    st.live.backup_sub_tab = sub_idx;
                }
                view
            });
            assert_clean(&format!("Rex’s host dev-box, Backups ▸ {sub_name}"), &found);
        }
    }
    // Its Rex server, looked after as root: the pane's own window.
    let options = crate::rex_server::options();
    assert_clean("a host’s Rex server", &lint.window(&options, |cx| crate::rex_server::ServerWindow::of("dev-box", cx)));
}

#[test]
fn the_host_settings_window_translates_remembered_choices() {
    use crate::{rex_live, rex_windows as windows};
    use olo_rex_manage::Page;

    crate::test_language::in_language("de", || {
        let mut lint = Lint::new();
        fresh();
        rex_live::made_up_state(Page::Carry, "remembered");
        let nodes = lint.tree_after(&windows::carry_options(), |cx| windows::CarryWindow::of("dev-box", cx), |_, _| {});
        for label in ["Änderungen", "Gemerkt (3)", "Alle vergessen"] {
            assert!(nodes.iter().any(|n| n.name.as_deref() == Some(label)), "missing {label:?}");
        }
    });
}

/// Olo Rex Client's other windows of a host, which are the pane's own: a
/// host's account, its agent settings against this computer's, the
/// repositories and their form, Add Host and a host being set up, and an
/// account's move, each at each state the app's demo makes up
/// (`fixtures/rex-windows.json`, which `tools/dev/rex-pages` writes from
/// what the app says).
#[ignore = "live: rendering, headless windows"]
#[test]
fn ui_lint_rex_windows() {
    use olo_rex_manage::Page;

    use crate::{rex_live, rex_windows as windows};

    let mut lint = Lint::new();
    fresh();
    let mut found = Vec::new();
    let mut seen = |name: String, of: Vec<olo_kit::lint::Found>| found.extend(of.into_iter().map(|f| olo_kit::lint::Found { text: format!("{name}: {}", f.text), ..f }));
    // The repositories with no host's account shown: the list alone.
    seen("the repositories, of no host".into(), lint.window(&windows::repos_options(), windows::ReposWindow::made_up));
    for state in rex_live::made_up_states(Page::Account) {
        rex_live::made_up_state(Page::Account, &state);
        seen(format!("a host’s account, {state}"), lint.window(&windows::account_options(), |cx| windows::AccountWindow::of("dev-box", cx)));
        // (How each repository stands there is said in their window.)
        if ["plain", "cloning", "clonefailed", "ready", "blocked", "notsetup", "asking"].contains(&state.as_str()) {
            seen(format!("the repositories, the account {state}"), lint.window(&windows::repos_options(), windows::ReposWindow::made_up));
        }
    }
    for which in [None, Some(0)] {
        seen(format!("the repository form, {which:?}"), lint.window(&windows::repo_form_options(), move |cx| windows::RepoForm::made_up(which, cx)));
    }
    for state in rex_live::made_up_states(Page::Carry) {
        rex_live::made_up_state(Page::Carry, &state);
        seen(format!("a host’s agent settings, {state}"), lint.window(&windows::carry_options(), |cx| windows::CarryWindow::of("dev-box", cx)));
    }
    // (No state: Add Host's form.)
    for state in std::iter::once(String::new()).chain(rex_live::made_up_states(Page::Setup)) {
        rex_live::made_up_state(Page::Setup, &state);
        seen(format!("Add Host, {}", if state.is_empty() { "its form" } else { &state }), lint.window(&windows::add_host_options(), windows::AddHostWindow::made_up));
    }
    for state in rex_live::made_up_states(Page::Move) {
        rex_live::made_up_state(Page::Move, &state);
        seen(format!("an account’s move, {state}"), lint.window(&windows::move_options(), windows::MoveWindow::made_up));
    }
    seen("a host’s backup restore".into(), lint.window(&windows::backup_restore_options(), |cx| windows::BackupRestoreWindow::of("dev-box", cx)));
    assert_clean("Olo Rex Client’s windows of a host", &found);
}

#[test]
fn a_long_rex_setup_keeps_back_and_set_up_in_view() {
    use olo_kit::{lint, point, px};

    use crate::{rex_live, rex_windows as windows};

    let _lint = Lint::new();
    fresh();
    rex_live::made_up_state(olo_rex_manage::Page::Setup, "confirm-sudo");
    // A 1920 × 1080 display at 1.5× leaves 656 points for the sheet.
    lint::set_room_for_tests(Some(656.));
    let window = olo_kit::open_window(windows::add_host_options(), windows::AddHostWindow::made_up);
    lint::settle(&window);
    let nodes = lint::nodes(&window);
    let frame = lint::drawn(&window, |cx| lint::frame_scroll(cx.window_id()).map(|(_, limit)| limit.height));
    lint::drawn(&window, |cx| cx.headless_wheel(point(px(100.), px(140.)), point(px(0.), px(1000.)))).recv_timeout(std::time::Duration::from_secs(5)).unwrap();
    lint::settle(&window);
    let end = lint::nodes(&window);
    window.close();
    lint::set_room_for_tests(None);
    assert!(frame.is_none_or(|range| f32::from(range) <= 0.5), "the entire setup window scrolls by {frame:?}");
    let bar = nodes.iter().find(|n| n.role == "ScrollBar" && n.enabled).expect("the setup steps can scroll");
    let scrolled = end.iter().find(|n| n.role == "ScrollBar" && n.enabled).unwrap();
    assert_ne!(bar.value, scrolled.value, "the wheel should reach the last setup step");
    for name in ["Back", "Set Up"] {
        let button = nodes.iter().find(|n| n.role == "Button" && n.name.as_deref() == Some(olo_kit::words::tr(name))).unwrap();
        assert!(!button.offscreen && button.y >= bar.y + bar.height && button.y + button.height <= 656., "{button:?}");
        assert!(end.iter().any(|n| n.role == "Button" && n.name == button.name && !n.offscreen && n.y == button.y));
    }
}

/// Add an IMAP Account in each of its states. (Every field is there in
/// all of them, so it is one height in each and the window never jumps.)
#[ignore = "live: rendering, headless windows"]
#[test]
fn ui_lint_imap_dialog() {
    use crate::imap_dialog::{self, ImapDialog, MadeUp};

    let mut lint = Lint::new();
    fresh();
    let mut found = Vec::new();
    for state in MadeUp::ALL {
        let options = imap_dialog::options(state == MadeUp::Editing);
        for f in lint.window(&options, move |cx| ImapDialog::made_up(state, cx)) {
            found.push(olo_kit::lint::Found { text: format!("Add an IMAP Account, {state:?}: {}", f.text), ..f });
        }
    }
    assert_clean("Add an IMAP Account", &found);
}

/// Train for Your Palm, full screen: each step in each of its states (a
/// touch judged, the longest miss, done, Esc pressed once; the summary's
/// outcomes) on the screen it's laid out for and on a MacBook's at 2×.
#[ignore = "live: rendering, headless windows"]
#[test]
fn ui_lint_the_palm_trainer() {
    let mut lint = Lint::new();
    fresh();
    let mut found = Vec::new();
    // (Every state at the smallest screen every window must fit, and the
    // steps of their own — the introduction, the training, the summary,
    // the try — at the person's too: an exercise's twelve states are one
    // layout with other words, and 12 × 6 × 2 windows took 8 s of the
    // suite's time for the same finding — DEVLOOP-1.)
    for (w, h) in [(1280.0, 800.0), (1512.0, 982.0)] {
        for (name, step, v) in crate::palm_trainer::lint_states() {
            let an_exercise = matches!(
                step,
                crate::palm_trainer::Step::RestPalms
                    | crate::palm_trainer::Step::EdgeLeft
                    | crate::palm_trainer::Step::EdgeRight
                    | crate::palm_trainer::Step::TypeWithPalms
                    | crate::palm_trainer::Step::Point
                    | crate::palm_trainer::Step::Scroll
                    | crate::palm_trainer::Step::Taps
                    | crate::palm_trainer::Step::Clicks
                    | crate::palm_trainer::Step::PointWithPalm
                    | crate::palm_trainer::Step::LowPalm
                    | crate::palm_trainer::Step::ThumbClicks
                    | crate::palm_trainer::Step::Shirt
            );
            if an_exercise && (w, h) != (1280.0, 800.0) {
                continue;
            }
            let options = WindowOptions::new("Train for Your Palm", w, h).fullscreen();
            for f in lint.window(&options, move |cx| crate::palm_trainer::TrainerWindow::for_lint(step, v, cx)) {
                found.push(olo_kit::lint::Found { text: format!("{w}×{h}, {name}: {}", f.text), ..f });
            }
        }
    }
    assert_clean("the palm trainer", &found);
}

/// Try Voice Processing (Sound ▸ Voice Processing ▸ Try It…) in each
/// state: nothing recorded, recording, trying, tried.
#[ignore = "live: rendering, headless windows"]
#[test]
fn ui_lint_try_voice() {
    let mut lint = Lint::new();
    fresh();
    let mut found = Vec::new();
    for (name, phase) in crate::voice_try::lint_states() {
        let options = WindowOptions::new("Try Voice Processing", 760.0, 600.0);
        for f in lint.window(&options, move |cx| crate::voice_try::TryWindow::for_lint(phase, cx)) {
            found.push(olo_kit::lint::Found { text: format!("{name}: {}", f.text), ..f });
        }
    }
    assert_clean("Try Voice Processing", &found);
}

/// About Olo's Software Update in every state: up to date, release with 3 long
/// sentences, release with no summary, installing, local build with closing
/// apps, both ready, fork on and reachable, fork wrong name, fork empty, and
/// long `owner/name`.
#[ignore = "live: rendering, headless windows"]
#[test]
fn ui_lint_about_states() {
    let mut lint = Lint::new();
    fresh();
    let mut found = Vec::new();
    let (w, h) = Panel::About.design();
    let options = WindowOptions::new(Panel::About.title(), w, h).fits_content();
    for &kind in crate::about::lint_states() {
        for f in lint.window(&options, move |cx| {
            let mut view = PanelView::new(Panel::About, Settings::default(), cx);
            if let crate::panel::State::About(st) = &mut view.state {
                crate::about::for_lint(st, cx, kind);
            }
            view
        }) {
            found.push(olo_kit::lint::Found { text: format!("About Olo ({kind}): {}", f.text), ..f });
        }
    }
    assert_clean("About Olo Software Update states", &found);
}

/// A name from the test data or this computer: a display's ("D0 Built-in
/// Display"), as the Display panel's buttons for them are named.
fn this_machines(name: &str) -> bool {
    let mut c = name.chars();
    c.next() == Some('D') && c.next().is_some_and(|d| d.is_ascii_digit() || d == '−' || d == '-')
}

/// A box's title as every computer has it: a display's box is "Display",
/// a mouse's "This Mouse", Touch ID's user's "Fingerprints".
fn generic_group(group: &str, name: &str) -> String {
    if this_machines(group) {
        "Display".into()
    } else if group.starts_with("Fingerprints for ") {
        "Fingerprints".into()
    } else if group == "Logitech G309 LIGHTSPEED" {
        "This Mouse".into()
    } else if group == "Magic Keyboard with Touch ID and Numeric Keypad" && name == "Press the Globe key alone to show emoji" {
        // Globe is shared. The function keys belong to each keyboard.
        "Built-in Keyboard".into()
    } else {
        group.to_owned()
    }
}

/// What the palette finds of Preferences: every control of every panel
/// (each of its tabs too) and of every app's own sections of its pane,
/// drawn headlessly as it shows, with the box it's in, written to
/// `olo_preferences_index` (`OLO_WRITE_SETTINGS=1 cargo ui-lint` to write it
/// again). Fails when the panels have a setting it lacks or one they
/// don't, so a new one is found without listing it. A pane's section that
/// is one of the desktop's pages is indexed there, once, and not again
/// under each app that shows it.
#[ignore = "live: rendering, headless windows"]
#[test]
fn ui_lint_settings_index() {
    use std::fmt::Write as _;
    const ROLES: &[&str] = &["CheckBox", "RadioButton", "Slider", "ComboBox", "TextInput", "Button", "ColorWell"];
    let mut lint = Lint::new();
    // (In English whatever language the lint runs in: the index is
    // English words. The language is put back as this ends, before the
    // lint's one window is let go of, so no other test sees it.)
    struct InEnglish(&'static str);
    impl Drop for InEnglish {
        fn drop(&mut self) {
            olo_kit::words::set(self.0);
        }
    }
    let _english = InEnglish(olo_kit::words::current().code);
    olo_kit::words::set("");
    fresh();
    let mut rows: Vec<(String, String, String, String, String)> = Vec::new();
    for panel in Panel::every().filter(|p| *p != Panel::About) {
        // A panel: its tabs, each clicked. A pane: its own sections, each
        // as a tab of its name (`olo-preferences rex --tab Agents` shows
        // it).
        let mut trees = Vec::new();
        for at in 0..panel.sections().len().max(1) {
            let section = panel.sections().get(at);
            if section.is_some_and(|s| s.page.panel() != panel) {
                continue;
            }
            let (w, h) = panel.design();
            // (As Preferences opens it: following what it shows; Keyboard
            // also on an ASUS laptop, for the box only its keyboard has.)
            let options = WindowOptions::new(panel.title(), w, h).fits_content();
            if panel == Panel::Ai {
                for feature in crate::ai::FEATURES.into_iter().chain([crate::ai::Part::ClaudeCode]) {
                    let nodes = lint.tree_after(
                        &options,
                        move |cx| PanelView::new(panel, Settings::default(), cx),
                        move |v, cx| {
                            olo_kit::View::message(v, crate::PanelMsg::Show { tab: None, group: Some(feature.name().into()), name: None }, cx);
                        },
                    );
                    assert!(nodes.iter().any(|n| n.role == "Group" && n.name.as_deref() == Some(feature.name())), "missing {feature:?} inspector");
                    trees.push((None, nodes));
                }
                continue;
            }
            if panel == Panel::Rex && section.is_some_and(|s| s.name == "Hosts") {
                // Index the controls behind the host list without naming a saved host.
                for tab in &crate::rex::SECTIONS[..2] {
                    let nodes = lint.tree_after(
                        &options,
                        move |cx| PanelView::at(panel, at, Settings::default(), cx),
                        move |v, cx| {
                            olo_kit::View::message(v, crate::PanelMsg::Show { tab: Some((*tab).into()), group: None, name: None }, cx);
                        },
                    );
                    trees.push((Some((*tab).to_owned()), nodes));
                }
            }
            // Index conditional controls with their section visible.
            // Each selection exposes a different set of controls. Use
            // the same route as a search result in Preferences or Palette.
            let selections: Vec<_> = match panel {
                Panel::Performance => {
                    crate::performance::CONDITIONS.iter().map(|g| ("Watchdog", Some(*g), None)).chain([("Supervisor", None, Some("Background")), ("Supervisor", None, Some("Cores"))]).collect()
                }
                Panel::DefaultApps => crate::default_apps::KINDS.iter().flat_map(|(_, kinds)| kinds.iter().map(|k| ("File Types", None, Some(k.name)))).collect(),
                _ => Vec::new(),
            };
            for (tab, group, name) in selections {
                let nodes = lint.tree_after(
                    &options,
                    move |cx| PanelView::new(panel, Settings::default(), cx),
                    move |v, cx| {
                        // (A computer with one kind of core.)
                        if panel == Panel::Performance && name == Some("Cores") {
                            crate::performance::one_kind_of_core(v);
                        }
                        olo_kit::View::message(v, crate::PanelMsg::Show { tab: Some(tab.into()), group: group.map(String::from), name: name.map(String::from) }, cx);
                    },
                );
                if let Some(kind) = name {
                    let role = match (panel, kind) {
                        (Panel::Performance, "Cores") => "Slider",
                        (Panel::Performance, _) => "TextInput",
                        _ => "ComboBox",
                    };
                    assert!(nodes.iter().any(|n| n.role == role && label_name(n.name.as_deref().unwrap_or("")) == kind), "missing {kind} control");
                } else {
                    assert!(nodes.iter().any(|n| n.role == "Group" && n.name.as_deref() == group), "missing {group:?} thresholds");
                }
                trees.push((Some(tab.into()), nodes));
            }
            if panel == Panel::Touchpad {
                for group in ["This Mouse", "TrackPoint"] {
                    let nodes = lint.tree_after(
                        &options,
                        move |cx| PanelView::new(panel, Settings::default(), cx),
                        move |v, cx| {
                            olo_kit::View::message(v, crate::PanelMsg::Show { tab: None, group: Some(group.into()), name: None }, cx);
                        },
                    );
                    assert!(nodes.iter().any(|n| n.role == "Group" && n.name.as_deref() == Some(group)), "missing {group} controls");
                    trees.push((Some("Mouse".into()), nodes));
                }
            }
            if panel == Panel::Appearance {
                let mut prefs = crate::prefs();
                let night = &mut prefs.settings.as_mut().unwrap().appearance.night_light;
                night.mode = olo_protocol::NightLightMode::Scheduled;
                night.gradual = true;
            }
            for asus in [false, true].into_iter().take(if panel == Panel::Keyboard { 2 } else { 1 }) {
                crate::keyboard::ASUS_DEMO.store(asus, std::sync::atomic::Ordering::Relaxed);
                for (tab, nodes) in lint.trees(&options, move |cx| PanelView::at(panel, at, Settings::default(), cx)) {
                    trees.push((section.map(|s| s.name.to_owned()).or(tab), nodes));
                }
                crate::keyboard::ASUS_DEMO.store(false, std::sync::atomic::Ordering::Relaxed);
            }
            if panel == Panel::Appearance {
                crate::prefs().settings = Some(Settings::default());
            }
        }
        let tabs = trees.len();
        let mut found: Vec<(String, String, String, String)> = Vec::new();
        for (tab, nodes) in trees {
            let inside = |n: &olo_kit::commands::UiNode, o: &olo_kit::commands::UiNode| {
                let (cx, cy) = (n.x + n.width / 2.0, n.y + n.height / 2.0);
                o.x <= cx && cx <= o.x + o.width && o.y <= cy && cy <= o.y + o.height
            };
            // These settings share a column with every app. Its heading
            // stays visible even before the first rule exists.
            for n in nodes.iter().filter(|n| {
                ROLES.contains(&n.role.as_str())
                    || panel == Panel::Windows && tab.as_deref() == Some("App Rules") && n.role == "ColumnHeader" && matches!(n.name.as_deref(), Some("Always float" | "Open on"))
            }) {
                let name = label_name(n.name.as_deref().unwrap_or("").trim_start()).to_owned();
                // (A list's rows are what's in it, not settings: a device's
                // buttons, a made-up one's name.)
                // (A row scrolled out of sight is under nothing: the kit
                // keeps a list's drawing whole, and says which rows show.)
                if name.is_empty() || nodes.iter().any(|o| matches!(o.role.as_str(), "Row" | "ListItem") && !o.offscreen && inside(n, o)) {
                    continue;
                }
                // Not settings: a scroll bar's arrows, every panel's
                // Defaults and Revert, a field's own Use Default, a state
                // shown as a button, a problem's fix (there only while it
                // is), the made-up displays' buttons.
                // (And the screen saver's Test, which the index never had:
                // on the GPUI kit it lay under a module's row scrolled out of
                // sight.)
                if (n.role == "Button" && (name.starts_with("Scroll ") || matches!(name.as_str(), "Defaults" | "Revert" | "Use Default" | "Searching…" | "Fix in Olo Doctor…" | "Test")))
                    || (panel == Panel::Ai && name == "Collapse")
                    || (panel == Panel::Performance && n.role == "Button" && name == "Done")
                    || (panel == Panel::Rex && name == "All Hosts")
                    || (matches!(name.as_str(), "Close" | "Reset") && n.role == "Button")
                    || (panel == Panel::Deskbar && name == "Find a widget…")
                    // (Remote Desktop's Disconnect, there only while a
                    // device is connected, and a Wi-Fi network by its own
                    // name, the made-up one's.)
                    || (panel == Panel::RemoteDesktop && (name == "Disconnect" || name.starts_with("Wi-Fi “")))
                    || this_machines(&name)
                {
                    continue;
                }
                // The innermost box round it, by a name that is the same
                // on every computer (not the made-up device's or the user's).
                let group =
                    nodes.iter().filter(|o| o.role == "Group" && inside(n, o)).min_by(|a, b| (a.width * a.height).total_cmp(&(b.width * b.height))).and_then(|o| o.name.clone()).unwrap_or_default();
                // (Default Apps' own kinds are the person's, as a list's
                // rows are: a made-up one's.)
                if group == "Your Kinds" {
                    continue;
                }
                let group = generic_group(&group, &name);
                // (Each keyboard's check box, by the made-up keyboards'
                // names: one, as every computer has it.)
                let name = if group == "Swap Alt and the Windows Key" { "This Keyboard".to_owned() } else { name };
                // (One-time codes' sources, the made-up phone's and mail
                // accounts': one of each kind, as every computer has
                // them; an account's own Remove, a row's, none.)
                if group == "Mail" && name == "Remove" {
                    continue;
                }
                // (The Kernel tab's Drawing box is there only where its
                // module is, until the module is offered: the palette
                // would lead to a tab without it.)
                if group == "Drawing" && panel.arg() == "performance" && !olo_system::kernel_tuning::GRAPHICS_PAGES_OFFERED {
                    continue;
                }
                // (Remote Desktop's password is drawn shown, so the lint
                // measures it beside Hide; the panel opens with Show.)
                let name = if panel == Panel::RemoteDesktop && n.role == "Button" && name == "Hide" { "Show".to_owned() } else { name };
                let name = if group == "One-Time Codes" && name.starts_with("Text messages to ") {
                    "Text Messages".to_owned()
                } else if group == "One-Time Codes" && name.starts_with("Mail to ") {
                    "Mail".to_owned()
                } else {
                    name
                };
                let row = (tab.clone().unwrap_or_default(), group, name, n.role.clone());
                if !found.contains(&row) {
                    found.push(row);
                }
            }
        }
        // A control in every tab is in none (beside tabs, as Display's
        // settings beside its Panel and Colour).
        let everywhere = |r: &(String, String, String, String)| tabs > 1 && found.iter().filter(|o| (&o.1, &o.2, &o.3) == (&r.1, &r.2, &r.3)).count() == tabs;
        for r in &found {
            let tab = if everywhere(r) { String::new() } else { r.0.clone() };
            let row = (panel.arg().to_owned(), tab, r.1.clone(), r.2.clone(), r.3.clone());
            if !rows.contains(&row) {
                rows.push(row);
            }
        }
    }
    let q = |s: &str| format!("{s:?}");
    let mut out = String::from(
        "//! Every setting in Preferences' panels, for the command palette:\n//! made by Preferences' `ui_lint_settings_index` test from the panels as\n//! they're drawn (`OLO_WRITE_SETTINGS=1 cargo ui-lint` writes it again).\n//! Not edited by hand.\n\n/// A control in a panel: the panel's argument (`apps::PREFERENCE_PANELS`),\n/// the tab it's on and the box it's in (empty: none), its name as shown,\n/// and what kind of control it is (AccessKit's role).\npub struct Setting {\n    pub panel: &'static str,\n    pub tab: &'static str,\n    pub group: &'static str,\n    pub name: &'static str,\n    pub role: &'static str,\n}\n\npub const PREFERENCE_SETTINGS: &[Setting] = &[\n",
    );
    for (panel, tab, group, name, role) in &rows {
        let _ = writeln!(out, "    Setting {{ panel: {}, tab: {}, group: {}, name: {}, role: {} }},", q(panel), q(tab), q(group), q(name), q(role));
    }
    out.push_str("];\n");
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../crates/preferences-index/src/lib.rs");
    let now = std::fs::read_to_string(&path).unwrap_or_default();
    if std::env::var_os("OLO_WRITE_SETTINGS").is_some() {
        std::fs::write(&path, &out).unwrap();
    } else {
        assert!(now == out, "crates/preferences-index/src/lib.rs isn't the panels' settings as drawn now: OLO_WRITE_SETTINGS=1 cargo ui-lint writes it again");
    }
}

/// A drawing asks whether the Language box needs Reset. Only a change
/// the person makes may replace LANGUAGE for programs started later.
#[cfg(target_os = "linux")]
#[test]
fn opening_language_leaves_other_programs_alone() {
    use std::{fs, io::Read, os::fd::FromRawFd, path::PathBuf, process::Command};

    const CHILD: &str = "OLO_TEST_LANGUAGE_HOME";
    const TEST: &str = "lint::opening_language_leaves_other_programs_alone";
    let invocation = crate::test_invocation::Invocation { marker: "OLO_TEST_LANGUAGE_PARENT", test: TEST, args: &["--exact", TEST, "--show-output"] };
    const BEFORE: &str = "LANG=it_IT.UTF-8\nLANGUAGE=fr_FR:fr\n";
    const HANG_GUARD: u32 = 75;
    let Some(home) = std::env::var_os(CHILD).filter(|_| invocation.is_child()) else {
        let home = test_dir::new("language-");
        let config = home.path().join("config");
        fs::create_dir(&config).unwrap();
        fs::write(config.join("locale.conf"), BEFORE).unwrap();
        let result = invocation
            .prepare(&mut Command::new(std::env::current_exe().unwrap()))
            .env(CHILD, home.path())
            .env("HOME", home.path())
            .env("XDG_CONFIG_HOME", config)
            .env("XDG_CACHE_HOME", home.path().join("cache"))
            .env("XDG_STATE_HOME", home.path().join("state"))
            .env("XDG_DATA_HOME", home.path().join("data"))
            .env("XDG_RUNTIME_DIR", home.path())
            .env("OLO_LANGUAGE", "en")
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&result.stdout);
        assert!(result.status.success() && stdout.contains("test result: ok. 1 passed;"), "{stdout}\n{}", String::from_utf8_lossy(&result.stderr));
        return;
    };

    let config = PathBuf::from(home).join("config");
    assert_eq!(std::env::var_os("XDG_CONFIG_HOME").unwrap(), config);
    let path = config.join("locale.conf");
    assert_eq!(fs::read_to_string(&path).unwrap(), BEFORE);
    let dir = std::ffi::CString::new(config.as_os_str().as_encoded_bytes()).unwrap();
    // SAFETY: this child runs one test. The watch takes a terminated path
    // and the File owns the new descriptor until the test ends.
    let mut watch = unsafe {
        libc::alarm(HANG_GUARD);
        let fd = libc::inotify_init1(libc::IN_NONBLOCK | libc::IN_CLOEXEC);
        assert!(fd >= 0);
        let watch = fs::File::from_raw_fd(fd);
        assert!(libc::inotify_add_watch(fd, dir.as_ptr(), libc::IN_CREATE | libc::IN_MODIFY | libc::IN_MOVED_TO | libc::IN_DELETE) >= 0);
        watch
    };
    let mut lint = Lint::new();
    fresh();
    let panel = Panel::Language;
    let (w, h) = panel.design();
    let options = WindowOptions::new(panel.title(), w, h).fits_content();
    let trees = lint.trees(&options, move |cx| PanelView::new(panel, Settings::default(), cx));
    assert!(trees.iter().flat_map(|(_, nodes)| nodes).any(|n| n.role == "ComboBox"));
    let mut events = [0; 4096];
    assert!(matches!(watch.read(&mut events), Err(e) if e.kind() == std::io::ErrorKind::WouldBlock), "opening Language & Region wrote to the config folder");
    assert_eq!(fs::read_to_string(&path).unwrap(), BEFORE);

    crate::prefs().edit(|s| s.language = "de".into());
    assert!(watch.read(&mut events).unwrap() > 0);
    assert_eq!(fs::read_to_string(&path).unwrap(), "LANG=it_IT.UTF-8\nLANGUAGE=\"de_DE:de\"\n");

    let settings = crate::prefs().settings.clone().unwrap();
    let window = olo_kit::open_window(options, move |cx| PanelView::new(panel, settings, cx));
    click_button(&window, "Reset");
    window.close();
    assert_eq!(crate::prefs().settings.as_ref().unwrap().language, Settings::default().language);
    assert_eq!(fs::read_to_string(&path).unwrap(), "LANG=it_IT.UTF-8\nLANGUAGE=\"en_US:en\"\n");
}

#[path = "../../../tools/dev/test_dir.rs"]
mod test_dir;
