//! The Host window's state: everything of Olo's on a far host, looked
//! after in one place (Ben, 2026-11-23: "we also need like a manage
//! host button or something where we can manage all the services and
//! things installed on a host in one place instead of only through
//! random menus and stuff").
//!
//! What a host has is the hub's to know (`HubState::host_stands`: its
//! typing helper, Olo's bridge, the skill for agents, its Rex server);
//! here is which host the window is of, what is being done to it, and
//! what the host said of the last thing that couldn't be done. Each
//! thing is put there or taken off over SSH, off the connection's own
//! path (`RexHub::change_host_command`), and the window shows what the host
//! says once it has. One host at a time (there is one Host window).

use std::sync::Arc;

use olo_sync::Mutex;

use crate::hub::{HostOp, HostThing, RexHub};
use olo_rex_panels::host_panel::{HostDo, HostRequest};

// (What the page is of and at: the record the page is drawn from, which
// Preferences draws too.)
pub use olo_rex_panels::records::{ScreenDo, Shown, TWEAKS, tab_named};

static LIVE: Mutex<Option<Shown>> = Mutex::new(None);

#[cfg(test)]
pub(crate) static TEST_LIVE_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

fn live() -> olo_sync::MutexGuard<'static, Option<Shown>> {
    LIVE.lock().unwrap_or_else(|e| e.into_inner())
}

/// The host the window is of, if it is open.
pub fn current() -> Option<Shown> {
    live().clone()
}

/// The window is of the host `key`, which goes by `name`, from now
/// (what was being done to another goes on, and is no longer shown).
#[cfg(test)]
pub fn open(key: &str, name: &str, host_instance_id: u64) {
    open_with_tab(key, name, host_instance_id, None);
}

/// Like [`open`], optionally selecting an initial `tab` before the Host window
/// is created or raised so it never builds and fits its height on tab 0 first.
pub fn open_with_tab(key: &str, name: &str, host_instance_id: u64, tab: Option<usize>) {
    let mut live = live();
    match live.as_mut().filter(|shown| shown.key == key && shown.host_instance_id == host_instance_id) {
        Some(shown) => {
            shown.name = name.to_owned();
            if let Some(t) = tab {
                shown.tab = t;
            }
        }
        None => {
            let mut shown = Shown { key: key.to_owned(), host_instance_id, name: name.to_owned(), tab: tab.unwrap_or(0), ..Shown::default() };
            // (Rex's demo, for the window's pictures and its lint: what
            // couldn't be done of a host's own screens, as each is said.
            // `OLO_REX_DEMO_SCREENS=failed`, `refused`, `stopping`,
            // `stopfailed`.)
            if crate::server::demo_mode() {
                match std::env::var("OLO_REX_DEMO_SCREENS").ok().as_deref() {
                    Some("failed") => shown.failed.push((HostThing::Screens, HostOp::Install, crate::host_screens::why_not_installed("GitHub couldn't be reached: the connection timed out"))),
                    Some("refused") => shown.failed.push((
                        HostThing::Screens,
                        HostOp::Remove,
                        crate::host_screens::why_not_removed("olo screen: screens still run here (review, agent-2): `olo screen --on host stop NAME` first"),
                    )),
                    // (And of one of its screens: being stopped; one
                    // that couldn't be.)
                    Some("stopping") => shown.screen_doing.push(("review".into(), ScreenDo::Stop)),
                    Some("stopfailed") => shown.screen_failed = Some(("agent-2".into(), olo_kit::tr!("Couldn’t stop {}", "agent-2"), "the host didn’t answer in time.".into())),
                    _ => {}
                }
            }
            *live = Some(shown);
        }
    }
}

/// The window closed.
pub fn close() {
    *live() = None;
}

/// A queued click must not follow a page switch or a replacement of
/// the same saved host. The hub checks the same identity at dispatch.
pub fn host_request(hub: &Arc<RexHub>, request: HostRequest) -> Result<(), String> {
    host_request_if_current(hub, request).unwrap_or_else(|| Err(crate::asks::account_changed().0))
}

/// None means the target has gone. An older panel cannot safely retry
/// that click. A refusal on the same target keeps the page available.
pub(super) fn host_request_if_current(hub: &Arc<RexHub>, request: HostRequest) -> Option<Result<(), String>> {
    let HostRequest { host_key, host_instance_id: instance, screen_operation, action } = request;
    if instance == 0 || !live().as_ref().is_some_and(|s| s.key == host_key && s.host_instance_id == instance) {
        return None;
    }
    {
        let state = hub.state.lock().unwrap_or_else(|e| e.into_inner());
        let host = state.hosts.get(&host_key).filter(|h| !h.is_local && h.host_instance_id == instance)?;
        if matches!(action, HostDo::Change(HostThing::Screens, _)) && state.desktop_manages_screens(host) {
            return Some(Err(olo_kit::words::tr("This host uses the Agent Screens tools from Olo Desktop.").into()));
        }
    }
    let taken = match action {
        HostDo::Change(thing, op) => change_on(hub, &host_key, instance, thing, op),
        HostDo::UpdateAll(things) => change_all(hub, &host_key, instance, &things, HostOp::Update),
        HostDo::RemoveAll(things) => change_all(hub, &host_key, instance, &things, HostOp::Remove),
        HostDo::ScreensDefault(on_host) => screens_default(hub, &host_key, instance, on_host),
        HostDo::ScreensCancel => return (screen_operation != 0 && cancel_screens(hub, &host_key, instance, screen_operation)).then_some(Ok(())),
        _ => false,
    };
    Some(taken.then_some(()).ok_or_else(|| crate::asks::account_changed().0))
}

/// Installs, updates, or removes `thing` on the window's host.
pub fn change(hub: &Arc<RexHub>, thing: HostThing, op: HostOp) {
    if let Some(shown) = current() {
        change_on(hub, &shown.key, shown.host_instance_id, thing, op);
    }
}

fn change_on(hub: &Arc<RexHub>, key: &str, instance: u64, thing: HostThing, op: HostOp) -> bool {
    let request = if thing == HostThing::Screens { crate::hub::next_screen_operation() } else { 0 };
    {
        let mut live = live();
        let Some(shown) = live.as_mut().filter(|s| s.key == key && s.host_instance_id == instance && s.doing(thing).is_none()) else { return false };
        if thing == HostThing::Screens {
            shown.screen_operation = request;
        }
        shown.doing.push((thing, op));
        shown.failed.retain(|(t, ..)| *t != thing);
    }
    crate::ui::host_changed();
    let of = key.to_owned();
    let _ = hub.change_host_command(key, Some(instance), thing, op, request, move |result| {
        if let Some(shown) = live().as_mut().filter(|s| s.key == of && s.host_instance_id == instance && s.doing(thing) == Some(op)) {
            if thing == HostThing::Screens {
                if shown.screen_operation != request {
                    return;
                }
                shown.screen_operation = 0;
            }
            shown.doing.retain(|(t, _)| *t != thing);
            if let Err(said) = result {
                shown.failed.push((thing, op, said));
            }
        }
        crate::ui::host_changed();
    });
    true
}

/// Asks the window's host again what it has.
pub fn check(hub: &Arc<RexHub>) {
    let (key, instance) = {
        let mut live = live();
        let Some(shown) = live.as_mut().filter(|shown| !shown.checking) else { return };
        shown.checking = true;
        (shown.key.clone(), shown.host_instance_id)
    };
    crate::ui::host_changed();
    let of = key.clone();
    hub.check_host_for(&key, Some(instance), move || {
        if let Some(shown) = live().as_mut().filter(|shown| shown.key == of && shown.host_instance_id == instance) {
            shown.checking = false;
        }
        crate::ui::host_changed();
    });
}

/// Where an agent's screen opens on the window's host when the agent
/// doesn't say: the host's own (`true`), or this computer's.
fn screens_default(hub: &Arc<RexHub>, key: &str, instance: u64, on_host: bool) -> bool {
    {
        let mut live = live();
        let Some(shown) = live.as_mut().filter(|s| s.key == key && s.host_instance_id == instance && s.screens_default.is_none()) else { return false };
        shown.screens_default = Some(on_host);
        shown.screens_default_failed = None;
    }
    crate::ui::host_changed();
    let of = key.to_owned();
    hub.screens_default(key, instance, on_host, move |result| {
        if let Some(shown) = live().as_mut().filter(|shown| shown.key == of && shown.host_instance_id == instance && shown.screens_default == Some(on_host)) {
            shown.screens_default = None;
            shown.screens_default_failed = result.err().map(|said| (on_host, said));
        }
        crate::ui::host_changed();
    });
    true
}

/// A stale Cancel must leave a replacement's progress intact.
fn cancel_screens(hub: &Arc<RexHub>, key: &str, instance: u64, request: u64) -> bool {
    if !live().as_ref().is_some_and(|s| s.key == key && s.host_instance_id == instance) || !hub.cancel_screens(key, instance, request, crate::ui::host_changed) {
        return false;
    }
    if let Some(shown) = live().as_mut().filter(|s| s.key == key && s.host_instance_id == instance && s.screen_operation == request) {
        shown.screen_operation = 0;
        shown.doing.retain(|(thing, op)| *thing != HostThing::Screens || *op == HostOp::Remove);
    }
    crate::ui::host_changed();
    true
}

/// Stop one displayed screen through Rex's guarded Stop path, verifying that
/// the Host window is still showing the same `(host_key, host_instance_id)`
/// that the button was rendered for (so a socket-driven switch to another host
/// never retargets a queued click).
pub fn stop_screen(hub: &Arc<RexHub>, host_key: &str, host_instance_id: u64, name: &str, expected_started: Option<u64>, expected_pid: Option<i32>) {
    {
        let mut live = live();
        let Some(shown) = live.as_mut().filter(|shown| shown.key == host_key && shown.host_instance_id == host_instance_id && shown.screen_doing(name).is_none()) else { return };
        shown.screen_doing.push((name.to_owned(), ScreenDo::Stop));
        shown.screen_failed = None;
    }
    crate::ui::host_changed();
    let (of, inst, named) = (host_key.to_owned(), host_instance_id, name.to_owned());
    let ended = move |result: Result<(), String>| {
        if let Some(shown) = live().as_mut().filter(|shown| shown.key == of && shown.host_instance_id == inst) {
            shown.screen_doing.retain(|(n, _)| *n != named);
            if let Err(why) = result {
                let why = crate::host_screens::why_not_done(&why);
                let what = olo_kit::tr!("Couldn’t stop {}", named);
                shown.screen_failed = Some((named.clone(), what.to_string(), why));
            }
        }
        crate::ui::host_changed();
    };
    hub.stop_screen_guarded(host_key, host_instance_id, name, expected_started, expected_pid, ended);
}

/// Record a screen action failure (e.g. "Look at Screen" refused on an older
/// helper or vanished screen) directly on the Host window's `screen_failed`
/// row when it is still showing `(host_key, host_instance_id)` (Neon #12).
pub fn screen_failed(host_key: &str, host_instance_id: u64, name: &str, what: &str, why: &str) {
    let mut updated = false;
    {
        let mut live = live();
        if let Some(shown) = live.as_mut().filter(|shown| shown.key == host_key && (host_instance_id == 0 || shown.host_instance_id == host_instance_id)) {
            shown.screen_failed = Some((name.to_owned(), what.to_owned(), why.to_owned()));
            updated = true;
        }
    }
    if updated {
        crate::ui::host_changed();
    }
}

/// The window's tab `tab` shown.
pub fn show_tab(tab: usize) {
    if let Some(shown) = live().as_mut() {
        shown.tab = tab;
    }
    crate::ui::host_changed();
}

pub fn ask_all(asking: bool) {
    if let Some(shown) = live().as_mut() {
        shown.asking_all = asking;
    }
    crate::ui::host_changed();
}

/// Update All and Remove All list only the integration components.
/// Agent Screens has separate installation and cancellation controls.
pub fn change_all(hub: &Arc<RexHub>, key: &str, instance: u64, things: &[HostThing], op: HostOp) -> bool {
    if things.contains(&HostThing::Screens) {
        return false;
    }
    if op == HostOp::Remove {
        let mut live = live();
        let Some(shown) = live.as_mut().filter(|s| s.key == key && s.host_instance_id == instance) else { return false };
        shown.asking_all = false;
    }
    for &thing in things {
        change_on(hub, key, instance, thing, op);
    }
    crate::ui::host_changed();
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A tab by its name, as `host.manage:KEY:TAB` gives it.
    #[test]
    fn a_tab_by_its_name() {
        assert_eq!((tab_named("rex"), tab_named("Olo"), tab_named("Olo Integration"), tab_named("FILES")), (Some(0), Some(1), Some(1), Some(2)));
        assert_eq!((tab_named("screens"), tab_named("Agent Screens")), (Some(3), Some(3)));
        assert_eq!((tab_named("tweaks"), tab_named("Tweaks")), (Some(TWEAKS), Some(TWEAKS)));
        assert_eq!(tab_named("ports"), None);
    }

    #[test]
    fn a_failed_screen_default_is_not_an_update_to_retry() {
        let _guard = TEST_LIVE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let hub = RexHub::test_offline(|_| {});
        open("off", "offline", 1);
        assert!(screens_default(&hub, "off", 1, true));
        let shown = current().unwrap();
        close();
        assert_eq!(shown.failed(HostThing::Screens), None);
        let page = serde_json::to_value(&shown).unwrap();
        assert_eq!(page["screens_default_failed"][0], true);
        assert_eq!(page["screens_default_failed"][1], olo_kit::words::tr("This host isn’t reached over SSH.").to_string());
        assert_eq!(serde_json::from_value::<Shown>(page).unwrap(), shown);
    }

    /// The window is of one host at a time: opened on another, what
    /// was shown of the first (a thing that failed there) is gone;
    /// asked for the same again, it is kept.
    #[test]
    fn the_window_is_of_one_host_and_keeps_what_it_shows_of_it() {
        let _guard = TEST_LIVE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        close();
        open("a", "far", 1);
        live().as_mut().unwrap().failed.push((HostThing::Bridge, HostOp::Install, "no room".into()));
        open("a", "far", 1);
        assert_eq!(current().unwrap().failed(HostThing::Bridge), Some((HostOp::Install, "no room")));
        assert_eq!(current().unwrap().doing(HostThing::Bridge), None);
        open("b", "near", 2);
        assert_eq!(current(), Some(Shown { key: "b".into(), host_instance_id: 2, name: "near".into(), ..Shown::default() }));
        // `open_with_tab` sets the initial tab atomically before opening the window (Agy Finding 7).
        open_with_tab("c", "screens-box", 3, Some(3));
        assert_eq!(current(), Some(Shown { key: "c".into(), host_instance_id: 3, name: "screens-box".into(), tab: 3, ..Shown::default() }));
        open_with_tab("c", "screens-box", 3, Some(1));
        assert_eq!(current().unwrap().tab, 1);
        close();
        assert_eq!(current(), None);
    }
}
