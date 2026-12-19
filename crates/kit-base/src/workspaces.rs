//! Which of the app's windows are on this workspace (the one the active
//! display shows), as app_server says, for an app that keeps a window per
//! thing on each workspace (Tracker's folder windows). Followed on a thread of its own once an app
//! asks ([`follow`]): app_server sends it our windows (by their
//! surfaces' object ids) only when where they are changes, and each
//! display's workspace as it changes. Every display has its own
//! workspaces.

use olo_sync::Mutex;
use std::{collections::HashMap, time::Duration};

use olo_protocol::{Client, DisplayWorkspace, Event, EventKind, Reply, Request, WindowInfo};

struct Known {
    /// The active display's workspace showing, for a display not listed.
    current: u32,
    /// How many workspaces each display has.
    count: u32,
    /// Each display's (by connector) workspace showing.
    showing: HashMap<String, u32>,
    /// The active display, if app_server said.
    active: Option<String>,
    /// Our windows by their surfaces (object ids).
    mine: HashMap<u32, Mine>,
}

/// Where one of our windows is.
struct Mine {
    workspace: u32,
    /// Its display (connector), if app_server said.
    output: Option<String>,
    /// On every workspace of its display (`WindowInfo::all_workspaces`).
    everywhere: bool,
}

impl Known {
    fn set_showing(&mut self, current: u32, displays: Vec<DisplayWorkspace>) {
        self.current = current;
        self.active = displays.iter().find(|d| d.active).map(|d| d.output.clone());
        self.showing = displays.into_iter().map(|d| (d.output, d.current)).collect();
    }
}

static KNOWN: Mutex<Option<Known>> = Mutex::new(None);

/// Starts following where the app's windows are (once; outside Olo it
/// does nothing, and every window counts as here).
pub fn follow() {
    static FOLLOWING: std::sync::Once = std::sync::Once::new();
    if olo_protocol::socket_path().is_none() {
        return;
    }
    FOLLOWING.call_once(start);
}

fn start() {
    std::thread::Builder::new()
        .name("workspaces".into())
        .spawn(|| {
            loop {
                if let Ok(client) = Client::connect()
                    && let Ok(events) = client.into_events_of(&[EventKind::Workspace, EventKind::OwnWindows])
                {
                    catch_up();
                    for event in events {
                        match event {
                            Ok(Event::WindowsChanged { windows }) => windows_changed(&windows),
                            Ok(Event::WorkspaceChanged { current, count, displays }) => workspace_changed(current, count, displays),
                            _ => {}
                        }
                    }
                    // app_server has gone (restarting): our windows come
                    // back with other surfaces.
                    if let Ok(mut k) = KNOWN.lock() {
                        *k = None;
                    }
                }
                std::thread::sleep(Duration::from_millis(500));
            }
        })
        .ok();
}

/// What app_server says now (on connecting to it, again after a restart).
fn catch_up() {
    let Ok(mut c) = Client::connect() else { return };
    let Ok(Reply::Workspaces { current, count, displays }) = c.request(&Request::Workspaces) else { return };
    let Ok(Reply::Windows { windows }) = c.request(&Request::ListWindows) else { return };
    if let Ok(mut k) = KNOWN.lock() {
        let mut known = Known { current, count, showing: HashMap::new(), active: None, mine: mine(&windows) };
        known.set_showing(current, displays);
        *k = Some(known);
    }
}

fn windows_changed(windows: &[WindowInfo]) {
    if let Ok(mut k) = KNOWN.lock()
        && let Some(k) = k.as_mut()
    {
        k.mine = mine(windows);
    }
}

fn workspace_changed(current: u32, count: u32, displays: Vec<DisplayWorkspace>) {
    if let Ok(mut k) = KNOWN.lock()
        && let Some(k) = k.as_mut()
    {
        k.count = count;
        k.set_showing(current, displays);
    }
}

/// Our windows placed (one not placed yet is not yet where it goes:
/// `WindowInfo::unplaced`), as the event leaves them, and as the list
/// read on connecting has them.
fn mine(windows: &[WindowInfo]) -> HashMap<u32, Mine> {
    let pid = std::process::id() as i32;
    let ours = windows.iter().filter(|w| w.pid == Some(pid) && !w.unplaced);
    ours.filter_map(|w| Some((w.surface?, Mine { workspace: w.workspace, output: w.output.clone(), everywhere: w.all_workspaces }))).collect()
}

/// Whether the window whose surface is `surface` (its object id, as its
/// window says it) is on this workspace: the one the active display
/// shows (a window showing on another display is on another workspace);
/// None if app_server hasn't said (outside Olo, not followed, or it has
/// only just opened).
pub fn here_surface(surface: u32) -> Option<bool> {
    let k = KNOWN.lock().ok()?;
    let k = k.as_ref()?;
    let mine = k.mine.get(&surface)?;
    if let (Some(active), Some(output)) = (&k.active, &mine.output)
        && active != output
    {
        return Some(false);
    }
    let showing = mine.output.as_ref().and_then(|o| k.showing.get(o)).copied().unwrap_or(k.current);
    Some(mine.everywhere || mine.workspace == showing)
}

/// Whether the window whose surface is `surface` is on workspace
/// `workspace` (counting from 0, held to the last there is) of the
/// active display: where a new window of an app with that workspace of
/// its own opens (`TilingSettings::app_workspaces`), whichever workspace
/// the display shows. A window on every workspace of the active display
/// is on that one too. None as for [`here_surface`].
pub fn on_workspace_surface(surface: u32, workspace: u32) -> Option<bool> {
    let k = KNOWN.lock().ok()?;
    let k = k.as_ref()?;
    let mine = k.mine.get(&surface)?;
    if let (Some(active), Some(output)) = (&k.active, &mine.output)
        && active != output
    {
        return Some(false);
    }
    Some(mine.everywhere || mine.workspace == workspace.min(k.count.max(1) - 1))
}
