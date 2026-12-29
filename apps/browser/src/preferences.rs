//! One settings subscription serves all profiles and windows.
//! Changed privacy rules apply to requests that are already on screen.

use crate::{AppEvent, Browser, app, next_id, prompt::Question};
use olo_browser_engine::{Action, PageTheme};
use olo_kit::{Cx, palette::ThemeMode, settings, theme};
use olo_protocol::browser::{Blocks, BrowserSettings, Search};
use std::sync::{Arc, LazyLock, RwLock};

struct Options {
    browser: BrowserSettings,
    dark: bool,
    ready: bool,
}

static OPTIONS: LazyLock<RwLock<Options>> = LazyLock::new(|| {
    RwLock::new(Options {
        dark: theme::palette().is_dark(),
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

pub fn listen() {
    // Until app_server answers, keep device requests and login offers closed.
    settings::watch_status(|settings| {
        let mut current = OPTIONS.write().unwrap();
        let first = !current.ready;
        current.ready = true;
        let mut recolor = first;
        let mut changed = false;
        if let Some(settings) = settings {
            let dark = settings.appearance.effective_theme == ThemeMode::Dark;
            recolor |= current.dark != dark || current.browser.auto_dark != settings.browser.auto_dark;
            current.dark = dark;
            current.browser.auto_dark = settings.browser.auto_dark;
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
    });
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
            _ => false,
        }) {
            self.dismiss_prompt(cx);
        }
        if !settings.accounts {
            self.end_passwords(cx);
        }
        for tab in &mut self.tabs {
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
