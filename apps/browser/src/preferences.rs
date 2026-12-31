//! One settings subscription serves all profiles and windows.
//! Changed privacy rules apply to requests that are already on screen.

use crate::{AppEvent, Browser, app, next_id, prompt::Question};
use olo_browser_engine::{Action, Backend, PageTheme};
use olo_kit::{Cx, palette::ThemeMode, settings, theme};
use olo_protocol::browser::{Blocks, BrowserSettings, Engine, Search};
use std::sync::{Arc, LazyLock, OnceLock, RwLock};

struct Options {
    browser: BrowserSettings,
    dark: bool,
    night: bool,
    ready: bool,
}

// Windows can open after the setting changes, and workers can restart.
// All of them use the engine chosen when Browser started.
static BACKEND: OnceLock<Backend> = OnceLock::new();

pub fn override_backend(backend: Backend) {
    let _ = BACKEND.set(backend);
}

pub fn chosen_backend() -> Option<Backend> {
    BACKEND.get().copied()
}

pub fn backend() -> Backend {
    chosen_backend().unwrap_or_default()
}

static OPTIONS: LazyLock<RwLock<Options>> = LazyLock::new(|| {
    RwLock::new(Options {
        dark: theme::palette().is_dark(),
        night: false,
        ready: olo_protocol::socket_path().is_none(),
        browser: BrowserSettings {
            accounts: false,
            save_logins: false,
            visits: false,
            blocks: Blocks { camera: true, microphone: true, display: true, clipboard: true, notifications: true, location: true },
            ..BrowserSettings::default()
        },
    })
});

pub fn listen(launches: olo_kit::Proxy) {
    // Until app_server answers, keep device requests and login offers closed.
    crate::launch::listen_for_engine(launches);
    settings::watch_status(received);
}

pub(super) fn received(settings: Option<olo_protocol::Settings>) {
    let mut current = OPTIONS.write().unwrap();
    let first = !current.ready;
    BACKEND.get_or_init(|| match settings.as_ref().and_then(|s| s.browser.engine).unwrap_or_default() {
        Engine::Ask | Engine::Ladybird => Backend::Ladybird,
        Engine::Chromium => Backend::Chromium,
    });
    current.ready = true;
    let mut recolor = first;
    let mut changed = false;
    if let Some(settings) = settings {
        let dark = settings.appearance.effective_theme == ThemeMode::Dark;
        let night = settings.appearance.night_light_active;
        recolor |= current.dark != dark || current.night != night || current.browser.auto_dark != settings.browser.auto_dark;
        current.dark = dark;
        current.night = night;
        current.browser.auto_dark = settings.browser.auto_dark;
        // An engine change takes effect the next time Browser opens.
        current.browser.engine = settings.browser.engine;
        changed = current.browser != settings.browser;
        current.browser = settings.browser;
    }
    drop(current);
    if recolor {
        app(AppEvent::Theme(None, first));
    }
    if changed {
        app(AppEvent::Preferences);
    }
}

pub fn options() -> BrowserSettings {
    OPTIONS.read().unwrap().browser
}

pub fn ready() -> bool {
    OPTIONS.read().unwrap().ready
}

pub fn dark_desktop() -> bool {
    OPTIONS.read().unwrap().dark
}

#[test]
fn a_darkened_local_page_has_a_check_mark_without_a_site_to_edit() {
    let Some(opened) = crate::window_test::open("preferences::a_darkened_local_page_has_a_check_mark_without_a_site_to_edit") else { return };
    opened.commit("file:///srv/notes.html", "Notes");
    for (dark, auto, expected) in [(true, true, true), (false, true, false), (true, false, false)] {
        {
            let mut settings = OPTIONS.write().unwrap();
            settings.dark = dark;
            settings.browser.auto_dark = Some(auto);
        }
        let mark = opened.with(|browser, _| {
            let menu = browser.more_menu();
            let item = menu.find_action("darken-site").unwrap();
            (item.checked, item.enabled)
        });
        assert_eq!(mark, (expected, false));
    }
    opened.close();
}

pub fn page_theme(exceptions: Arc<Vec<String>>) -> PageTheme {
    let options = OPTIONS.read().unwrap();
    PageTheme { dark: options.dark, force_dark: options.dark && options.browser.auto_dark.unwrap_or(true), exceptions }
}

/// Keep a ceiling on the light from every frame, including video, canvas
/// and the first paint of a new site. The engine still chooses page colors.
pub fn page_opacity(profile: &crate::profile::Profile, origin: &str) -> f32 {
    let options = OPTIONS.read().unwrap();
    if !options.dark || !options.browser.auto_dark.unwrap_or(true) {
        return 1.;
    }
    let brightness = if options.night { 0.64 } else { 0.82 };
    drop(options);
    if let Some(hosts) = profile.light_sites.hosts()
        && !hosts.is_empty()
        && let Ok(url) = url::Url::parse(origin)
        && let Some(host) = url.host_str()
        && hosts.binary_search_by(|item| item.as_str().cmp(host)).is_ok()
    {
        return 1.;
    }
    brightness
}

pub fn search_url(text: &str) -> String {
    let base = match options().search {
        Search::DuckDuckGo => "https://duckduckgo.com/",
        Search::Google => "https://www.google.com/search",
        Search::Bing => "https://www.bing.com/search",
        Search::Brave => "https://search.brave.com/search",
    };
    let mut url = url::Url::parse(base).unwrap();
    url.query_pairs_mut().append_pair("q", text);
    url.into()
}

pub fn blocked(name: &str) -> bool {
    let b = options().blocks;
    match name {
        "camera" => b.camera,
        "microphone" => b.microphone,
        "geolocation" => b.location,
        "notifications" => b.notifications,
        "clipboard-read" | "clipboard-write" => b.clipboard,
        "display-capture" => b.display,
        _ => true,
    }
}

impl Browser {
    pub fn preferences_changed(&mut self, cx: &mut Cx<Self>) {
        let settings = options();
        if self.prompt.as_ref().is_some_and(|p| match &p.question {
            Question::Permission { name, .. } => blocked(name),
            Question::Display(..) => settings.blocks.display,
            Question::Clipboard(..) => settings.blocks.clipboard,
            Question::Passkey(sheet) => !sheet.live(self),
            _ => false,
        }) {
            self.dismiss_prompt(cx);
        }
        if !settings.accounts {
            self.end_passwords(cx);
        }
        for tab in &mut self.tabs {
            if backend() == Backend::Chromium && tab.requested && !self.profile.private && !self.profile.agent {
                let rules = Action::AccountSettings { passwords: *crate::passwords::AVAILABLE, accounts: settings.accounts, save_logins: settings.save_logins };
                let _ = tab.post(&self.profile, next_id(), rules);
            }
            if settings.blocks.display {
                tab.stop_display(&self.profile);
            }
            if !settings.save_logins {
                tab.login.clear_offer(cx);
            }
            for grant in &tab.state.permissions {
                if grant.live && blocked(&grant.name) {
                    let _ = tab.post(&self.profile, next_id(), Action::RevokePermission { origin: tab.origin(), name: grant.name.clone() });
                }
            }
        }
        self.suggestion = 0;
        self.reschedule(cx);
        cx.invalidate();
    }
}
