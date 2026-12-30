//! Upgrade Fedora: the release this computer runs, whether a newer one
//! is out (Fedora's own list of releases), and the upgrade to it: every
//! package of the new release downloaded now, then installed as the
//! computer restarts (as `dnf system-upgrade` does, through the daemon's
//! system upgrade and offline transaction). What waits for the next start
//! (an upgrade, or updates put off till then) shows here and over the
//! updates, to restart for or cancel.

use olo_kit::{
    ClickEvent, Cx, Element, IntoElement as _, ParentElement as _, Styled as _, div, metrics as m, px, style, theme,
    widgets::{Button, StringView, button_row},
};

use crate::{
    Msg as AppMsg, OsUpdates,
    review::{self, Op, Plan},
};

#[derive(Clone)]
pub enum Msg {
    /// The newest release out (None: couldn't tell), or why not.
    Checked(Result<Option<u32>, String>),
    Prepare(u32),
    CancelWaiting,
    Cancelled(Result<(), String>),
}

#[derive(Default)]
pub struct State {
    pub current: Option<u32>,
    /// The release to upgrade to, when there's a newer one.
    pub next: Option<u32>,
    pub newest: Option<u32>,
    pub checking: bool,
    pub error: Option<String>,
}

/// The Fedora release this computer runs (`/etc/os-release`'s
/// VERSION_ID; `OLO_UPDATES_OS_RELEASE` names another file for tests).
pub fn current() -> Option<u32> {
    let path = std::env::var("OLO_UPDATES_OS_RELEASE").unwrap_or_else(|_| "/etc/os-release".into());
    let text = std::fs::read_to_string(path).ok()?;
    text.lines().find_map(|l| l.strip_prefix("VERSION_ID=")).map(|v| v.trim_matches('"')).and_then(|v| v.parse().ok())
}

/// The newest Fedora out: from fedoraproject.org's releases.json (a
/// file's when `OLO_UPDATES_RELEASES` names one; a test against the fake
/// daemon without it says one newer than this).
fn newest() -> Result<Option<u32>, String> {
    let text = match std::env::var("OLO_UPDATES_RELEASES") {
        Ok(path) => std::fs::read_to_string(&path).map_err(|e| format!("{path}: {e}"))?,
        Err(_) if !olo_system::dnf::real() => return Ok(current().map(|c| c + 1)),
        Err(_) => crate::repos::fetch("https://fedoraproject.org/releases.json")?,
    };
    let list: Vec<serde_json::Value> = serde_json::from_str(&text).map_err(|e| olo_kit::tr!("Fedora’s list of releases couldn’t be read: {}", e))?;
    Ok(list.iter().filter_map(|r| r.get("version").and_then(|v| v.as_str())).filter(|v| !v.contains(' ')).filter_map(|v| v.parse::<u32>().ok()).max())
}

pub fn check(app: &mut OsUpdates, cx: &mut Cx<OsUpdates>) {
    app.rel.current = current();
    app.rel.checking = true;
    cx.work(newest, |r| AppMsg::Release(Msg::Checked(r)));
}

pub fn message(app: &mut OsUpdates, msg: Msg, cx: &mut Cx<OsUpdates>) {
    match msg {
        Msg::Checked(r) => {
            app.rel.checking = false;
            match r {
                Ok(newest) => {
                    app.rel.error = None;
                    app.rel.newest = newest;
                    // One release at a time (Fedora supports two, but one
                    // is what's tested most).
                    app.rel.next = match (app.rel.current, newest) {
                        (Some(c), Some(n)) if n > c => Some(c + 1),
                        _ => None,
                    };
                }
                Err(e) => app.rel.error = Some(e),
            }
        }
        Msg::Prepare(to) => {
            let title = olo_kit::tr!("Upgrade to Fedora {}", to);
            review::open(Plan { title: title.clone(), ops: vec![(Op::SystemUpgrade, Vec::new())], release: Some(to.to_string()), offline_only: true, comment: title, arch: None }, cx.messenger());
        }
        Msg::CancelWaiting => {
            let Some(s) = app.session.clone() else { return };
            cx.work(move || s.cancel_offline().map_err(|e| olo_system::dnf::error_text(&e)), |r| AppMsg::Release(Msg::Cancelled(r)));
        }
        Msg::Cancelled(r) => match r {
            Ok(()) => {
                app.say("What waited for the next start was canceled.", false);
                app.load(false, cx);
            }
            Err(e) => app.say(e, true),
        },
    }
}

pub fn command(app: &mut OsUpdates, command: &str, cx: &mut Cx<OsUpdates>) -> bool {
    match command {
        "prepare-upgrade" => match app.rel.next {
            Some(n) => message(app, Msg::Prepare(n), cx),
            None => return false,
        },
        "cancel-waiting" => message(app, Msg::CancelWaiting, cx),
        _ => return false,
    }
    true
}

/// What waits for the next start, if anything: a box to restart for it
/// or cancel it.
pub fn waiting_banner(app: &mut OsUpdates, cx: &mut Cx<OsUpdates>) -> Option<Element> {
    if !app.offline.pending {
        return None;
    }
    let p = theme::palette();
    let st = &app.offline.status;
    let target = st.get("target_releasever").filter(|t| app.rel.current.is_none_or(|c| t.parse::<u32>().ok() != Some(c)));
    let what = match target {
        Some(t) => olo_kit::tr!("The upgrade to Fedora {} is downloaded and waits for the computer to restart.", t),
        None => olo_kit::words::tr("Updates are downloaded and wait for the computer to restart: they’re installed then.").to_owned(),
    };
    Some(
        div()
            .flex()
            .items_center()
            .gap(px(m::SPACING))
            .p(px(m::SPACING))
            .bg(style::c(p.list_background))
            .child(div().flex_1().min_w_0().child(StringView::new(what).wrap(true)))
            .child(Button::new("Cancel It").id("cancel-waiting").on_click(cx.listener(|v: &mut OsUpdates, _: &ClickEvent, cx| message(v, Msg::CancelWaiting, cx))))
            .child(Button::new("Restart Now").id("restart").default(true).on_click(cx.listener(|v: &mut OsUpdates, _: &ClickEvent, cx| v.restart(cx))))
            .into_element(),
    )
}

pub fn body(app: &mut OsUpdates, cx: &mut Cx<OsUpdates>) -> Element {
    // In a horizontal third, the status fell below the window and
    // Prepare almost touched the bottom edge. Give them one row.
    let short = app.rel.next.is_some() && !app.rel.checking && f32::from(cx.viewport_size().height) < 300.0;
    let mut col = div().size_full().flex().flex_col().gap(px(if short { m::TIGHT } else { m::SPACING }));
    if let Some(b) = waiting_banner(app, cx) {
        col = col.child(b);
    }
    let runs = match app.rel.current {
        Some(c) => olo_kit::tr!("This computer runs Fedora {}.", c),
        None => olo_kit::words::tr("Which Fedora this computer runs can’t be told (/etc/os-release says nothing).").to_owned(),
    };
    col = col.child(StringView::new(runs).bold(true).size(style::TITLE_SIZE).wrap(true));
    let p = theme::palette();
    match (app.rel.next, &app.rel.error, app.rel.checking) {
        (_, _, true) => col = col.child(StringView::new("Looking for a newer release…").dim(true)),
        (Some(n), _, _) => {
            col = col
                .child(StringView::new(olo_kit::tr!("Fedora {} is out.", n)).bold(true))
                .child(
                    StringView::new(olo_kit::tr!("Upgrading downloads every package of Fedora {} now, while you work, then installs them as the computer restarts: that takes a while, and the computer can’t be used meanwhile. Your files, settings and apps stay. Update to the newest of this release first, and have a backup.", n))
                    .wrap(true),
                )
                .children((!app.updates.updates.is_empty()).then(|| {
                    StringView::new(olo_kit::words::fill(&olo_kit::words::count(app.updates.updates.len() as u64, "1 update for Fedora {} is waiting. Install it first in Updates.", "{n} updates for Fedora {} are waiting. Install them first in Updates."), &[&app.rel.current.unwrap_or(0)]))
                        .wrap(true)
                        .color(style::failure_ink(&p, p.panel_background))
                }))
                .child(
                    button_row().justify_start().child(
                        Button::new(olo_kit::tr!("Prepare the Upgrade to Fedora {}…", n)).id("prepare-upgrade").default(true).enabled(app.loading.is_none() && !app.offline.pending).on_click(cx.listener(move |v: &mut OsUpdates, _: &ClickEvent, cx| message(v, Msg::Prepare(n), cx))),
                    ).children(short.then(|| div().flex_1().min_w_0().child(app.status(cx)))),
                );
            if app.rel.newest.is_some_and(|newest| newest > n) {
                col = col.child(StringView::new(olo_kit::tr!("Fedora {} is out too: after this upgrade, the next.", app.rel.newest.unwrap_or(n))).dim(true));
            }
        }
        (None, Some(e), _) => col = col.child(StringView::new(olo_kit::tr!("Whether a newer release is out can’t be told: {}", e)).wrap(true).color(style::failure_ink(&p, p.panel_background))),
        (None, None, _) => col = col.child(StringView::new("It’s the newest release: there’s nothing to upgrade to.").dim(true)),
    }
    if short { col.into_element() } else { col.child(div().flex_1()).child(app.status(cx)).into_element() }
}

#[test]
fn a_waiting_update_leaves_the_upgrade_button_and_status_in_a_horizontal_third() {
    use olo_kit::{WindowOptions, agent, lint};
    use olo_system::dnf;
    use std::rc::Rc;

    let mut fixture = None;
    if !lint::own_program_in_own_state("release::a_waiting_update_leaves_the_upgrade_button_and_status_in_a_horizontal_third", |child| {
        let root = fixture.insert(crate::test_dir::new("olo-upgrade-tile-")).path();
        std::fs::write(root.join("release"), "VERSION_ID=44\n").unwrap();
        std::fs::write(root.join("newest"), r#"[{"version":"45"}]"#).unwrap();
        let bus = format!("unix:path={}/bus", root.display());
        child
            .env("OLO_LANGUAGE", "en")
            .env("OLO_DNF_BUS", &bus)
            .env("DBUS_SESSION_BUS_ADDRESS", &bus)
            .env("OLO_UPDATES_HELPER", "off")
            .env("OLO_UPDATES_OS_RELEASE", root.join("release"))
            .env("OLO_UPDATES_RELEASES", root.join("newest"))
            .env_remove("OLO_PACMAN_ROOT");
    }) {
        return;
    }
    assert!(!dnf::real() && !crate::arch::active());
    let _lint = lint::Lint::new();
    let window = olo_kit::open_window(WindowOptions::new("OS Updates", 1254.0, 226.0), OsUpdates::new);
    window.with(|cx| cx.set_headless_scale(2.0));
    lint::until_drawn(&window, "the private release list", |app, cx| !app.rel.checking && app.loading.is_none() && cx.scale_factor() == 2.0);
    window.update(|app, cx| {
        app.section = crate::Section::Upgrade;
        app.note = Some(("Checked now".to_owned(), false));
        Rc::make_mut(&mut app.updates).updates.push(dnf::Update::default());
        cx.invalidate();
    });
    let tree = lint::drawn(&window, |cx| agent::tree(cx));
    window.close();
    let fits = |name: &str| {
        let node = tree.nodes.iter().find(|n| n.name.as_deref() == Some(name)).unwrap();
        assert!(!node.offscreen && node.height > 0.0 && node.y + node.height <= tree.height as f32 - m::WINDOW_INSET, "{name} at {}, {} high", node.y, node.height);
    };
    fits("Prepare the Upgrade to Fedora 45…");
    fits("Checked now");
}
