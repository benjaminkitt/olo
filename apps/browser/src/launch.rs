//! Resolve a profile before handing a URL to a window. A legacy Browser
//! ignores unknown options, so it must never receive a named profile's URL.

use crate::{
    APP, Open,
    session::{self, Window},
};
use olo_browser::profiles::{Folder, Home, Id};
use olo_kit::{
    Proxy,
    instance::{self, Launch},
    words::tr,
};
use serde::{Deserialize, Serialize};
use std::{
    collections::HashMap,
    io,
    sync::{Arc, Mutex},
};

const NAMED: &str = "olo.browser.p";

pub struct Start {
    pub folder: Folder,
    pub private: bool,
    pub open: Open,
}

pub struct Forwarded(pub Launch, pub Start);

#[derive(PartialEq)]
enum Blocker {
    Private,
    Named,
}

/// A whole-app move restarts Browser on the destination screen. Only
/// ordinary windows from the original profile can reopen there.
pub struct Moves(Arc<Mutex<HashMap<u64, Blocker>>>);

impl Moves {
    pub fn watch() -> Self {
        let windows = Arc::new(Mutex::new(HashMap::new()));
        let blockers = windows.clone();
        olo_kit::refuse_moves_while(move || {
            let blocked = blockers.lock().unwrap();
            let private = blocked.values().any(|kind| *kind == Blocker::Private);
            let named = blocked.values().any(|kind| *kind == Blocker::Named);
            let why = match (private, named) {
                (true, true) => tr("Browser can be moved once its private windows and the windows of its other profiles are closed."),
                (true, false) => tr("Browser can be moved once its private windows are closed."),
                (false, true) => tr("Browser can be moved once the windows of its other profiles are closed."),
                (false, false) => return None,
            };
            Some(why.to_owned())
        });
        Self(windows)
    }

    pub fn opened(&self, window: u64, folder: &Folder, private: bool) {
        if private || folder.id != Id::original() {
            self.0.lock().unwrap().insert(window, if private { Blocker::Private } else { Blocker::Named });
        }
    }

    pub fn closed(&self, window: u64) {
        self.0.lock().unwrap().remove(&window);
    }
}

struct Request {
    id: Option<Id>,
    private: bool,
    addresses: Vec<String>,
}

impl Request {
    fn parse(args: &[String]) -> io::Result<Self> {
        let mut args = args.iter().map(String::as_str).peekable();
        let mut private = false;
        let mut selection = None;
        let mut addresses = vec![];
        if args.peek() == Some(&"profiles") {
            args.next();
            if args.next() != Some("open") {
                return Err(io::Error::new(io::ErrorKind::InvalidInput, "Expected profiles list or profiles open ID"));
            }
            selection = Some(args.next().ok_or(io::ErrorKind::InvalidInput)?);
        }
        while let Some(arg) = args.next() {
            let id = if arg == "--profile" {
                args.next().ok_or(io::ErrorKind::InvalidInput)?
            } else if let Some(id) = arg.strip_prefix("--profile=") {
                id
            } else {
                if arg == "--private" {
                    private = true;
                } else if !arg.starts_with('-') {
                    addresses.push(arg.to_owned());
                }
                continue;
            };
            if selection.replace(id).is_some() {
                return Err(io::Error::new(io::ErrorKind::InvalidInput, "Expected only one Browser profile"));
            }
        }
        let id = selection.map(|s| Id::try_from(s.to_owned())).transpose().map_err(|error| io::Error::new(io::ErrorKind::InvalidInput, error))?;
        Ok(Self { id, private, addresses })
    }

    fn start(self, folder: Folder, cwd: Option<&std::path::Path>) -> Start {
        let mut urls = Vec::new();
        let mut refused_file = false;
        for address in self.addresses {
            if let Some(url) = session::launch_address(&address, cwd) {
                urls.push(url);
            } else if session::launch_file(&address) {
                refused_file = true;
            }
        }
        Start { folder, private: self.private, open: Open::New { urls, check: None, refused_file } }
    }
}

pub fn initial(home: &Home) -> io::Result<Vec<Start>> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    instance::no_window_for_a_question(APP, args.first().map(String::as_str));
    // Older releases pass the original command line on restart. Its URL
    // may have belonged to a private window that closed hours ago.
    if std::env::var_os(olo_kit::restore::ENV).is_some() || std::env::var_os(olo_kit::restore::RESTARTED_ENV).is_some() {
        if let Some(state) = olo_kit::restored_state() {
            match restore(&state, home, olo_kit::moving::claim()) {
                Ok(starts) if !starts.is_empty() => return Ok(starts),
                Ok(_) => {}
                Err(e) => eprintln!("Browser could not restore its windows. {e}"),
            }
        }
        return Ok(vec![Start { folder: home.select(None)?, private: false, open: Open::pages(Vec::new()) }]);
    }
    if args == ["profiles", "list"] {
        println!("{}", serde_json::to_string(&home.list()?)?);
        return Ok(Vec::new());
    }
    let request = Request::parse(&args)?;
    let folder = home.select(request.id.as_ref())?;
    let mut forward = vec![format!("--profile={}", folder.id.as_str())];
    if request.private {
        forward.push("--private".into());
    }
    forward.extend(request.addresses.iter().cloned());
    let socket = if folder.id == Id::original() { APP } else { NAMED };
    if instance::forward(socket, &forward) {
        return Ok(Vec::new());
    }
    Ok(vec![request.start(folder, std::env::current_dir().ok().as_deref())])
}

/// The instance listener runs off the app looper. Keep the launch's
/// acknowledgement until the looper accepts the resolved window.
pub fn listen(home: Home) {
    let named = home.screen().is_none();
    let proxy = Proxy::new(move |message| {
        let Ok(launch) = message.downcast::<Launch>() else { return };
        let Ok(request) = Request::parse(&launch.args) else { return };
        // Older launchers forward URLs with no profile option. They
        // only know the original profile. Deskbar's New Window request
        // has no address and follows the saved default.
        let original = Id::original();
        let id = request.id.as_ref().or_else(|| (!request.addresses.is_empty()).then_some(&original));
        let Ok(folder) = home.select(id) else { return };
        let start = request.start(folder, launch.cwd.as_deref());
        olo_kit::proxy().send(Forwarded(*launch, start));
    });
    instance::listen(APP, proxy.clone());
    if named {
        instance::listen(NAMED, proxy);
    }
}

#[derive(Deserialize, Serialize)]
struct Saved {
    profile: Id,
    screen: Option<String>,
    state: Window,
}

#[derive(Deserialize, Serialize)]
struct Session<T> {
    version: u32,
    windows: Vec<T>,
}

pub fn save(folder: &Folder, state: Window) -> Option<String> {
    serde_json::to_string(&Saved { profile: folder.id.clone(), screen: folder.screen.clone(), state }).ok()
}

pub fn collect(windows: Vec<String>) -> Option<String> {
    let windows: Vec<_> = windows.into_iter().filter_map(|s| serde_json::from_str::<Saved>(&s).ok()).filter(|saved| saved.state.valid()).collect();
    // A previous Browser can reopen the plain array under its only profile.
    let original = Id::original();
    if windows.iter().all(|w| w.profile == original) {
        return serde_json::to_string(&windows.iter().map(|w| &w.state).collect::<Vec<_>>()).ok();
    }
    serde_json::to_string(&Session { version: 1, windows }).ok()
}

fn restore(text: &str, home: &Home, moving: bool) -> io::Result<Vec<Start>> {
    // Adding a profile field to Window would let older readers ignore
    // it and restore every tab under the original identity.
    let windows: Vec<Saved> = if text.trim_start().starts_with('[') {
        serde_json::from_str::<Vec<Window>>(text)?.into_iter().map(|state| Saved { profile: Id::original(), screen: home.screen().map(String::from), state }).collect()
    } else {
        let session: Session<serde_json::Value> = serde_json::from_str(text)?;
        if session.version != 1 {
            return Err(io::Error::other("Unsupported Browser session version"));
        }
        // Losing one record must not strand the other profiles' windows.
        session.windows.into_iter().filter_map(|window| serde_json::from_value(window).ok()).collect()
    };
    let mut folders = HashMap::new();
    let mut starts = vec![];
    for saved in windows.into_iter().filter(|w| w.state.valid()).take(64) {
        if saved.screen.as_deref() != home.screen() && !(moving && saved.profile == Id::original()) {
            continue;
        }
        match folders.entry(saved.profile.clone()).or_insert_with(|| home.select(Some(&saved.profile))) {
            Ok(folder) => starts.push(Start { folder: folder.clone(), private: false, open: Open::Restore(saved.state) }),
            Err(e) => eprintln!("Browser could not restore profile {}. {e}", saved.profile.as_str()),
        }
    }
    Ok(starts)
}

#[test]
fn a_launch_with_an_unsupported_file_explains_the_refusal() {
    let Some(opened) =
        crate::window_test::open_with("launch::a_launch_with_an_unsupported_file_explains_the_refusal", |folder| Request::parse(&["/srv/notes.txt".into()]).unwrap().start(folder, None).open)
    else {
        return;
    };
    let names: Vec<_> = olo_kit::lint::drawn(&opened.window, |cx| olo_kit::agent::tree(cx).nodes).into_iter().filter_map(|n| n.name).collect();
    opened.close();
    assert!(names.iter().any(|s| s == "Browser opens only HTML files from this computer."), "{names:?}");
    assert!(!names.iter().any(|s| s.starts_with("Search ")), "{names:?}");
}

#[test]
fn an_older_browser_only_reopens_sessions_from_the_original_profile() {
    let saved = |window, profile| {
        let state = Window { window, selected: 0, tabs: vec![session::Record::blank(window + 1)] };
        serde_json::to_string(&Saved { profile, screen: None, state }).unwrap()
    };
    let first = saved(1, Id::original());
    let second = saved(3, Id::original());
    let plain = collect(vec![first.clone(), second]).unwrap();
    let reopened: Vec<Window> = serde_json::from_str(&plain).unwrap();
    assert_eq!(reopened.iter().map(|w| w.window).collect::<Vec<_>>(), [1, 3]);

    let named = saved(5, Id::try_from("a".repeat(32)).unwrap());
    let mixed = collect(vec![first, named]).unwrap();
    assert!(serde_json::from_str::<Vec<Window>>(&mixed).is_err());
    assert_eq!(serde_json::from_str::<Session<Saved>>(&mixed).unwrap().windows.len(), 2);
}
