//! Desktop entries chosen by the user. Call these on a worker because
//! finding the executable and asking app_server for a token can block.

use std::{io, path::PathBuf, time::Duration};

use olo_xdg::{
    desktop_entry::DesktopEntry,
    open::{self, Handler, Target},
};
use serde::{Deserialize, Serialize};

use crate::{Client, Reply, Request};

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct DesktopApp {
    pub id: String,
    pub startup_wm_class: Option<String>,
}

fn token(entry: &DesktopEntry) -> Option<open::LaunchToken> {
    let app = DesktopApp { id: entry.id.clone(), startup_wm_class: entry.startup_wm_class.clone() };
    let mut client = Client::connect().ok()?.answers_within(Duration::from_millis(500));
    let Reply::ActivationToken { token } = client.request(&Request::DesktopActivationToken { app }).ok()? else { return None };
    let started = Box::new(move |pid| {
        // The launcher still owns the unreaped Child. Only confirm a
        // pidfd that app_server opened before this callback returned.
        if matches!(client.request(&Request::DesktopChild { pid }), Ok(Reply::Ok)) {
            let _ = client.request(&Request::ConfirmDesktopChild);
        }
    });
    Some(open::LaunchToken { token, started })
}

pub enum Mode {
    Normal,
    NewWindow,
    NewInstance,
}

pub fn desktop(entry: &DesktopEntry, mode: Mode) -> io::Result<()> {
    if entry.terminal {
        return entry.launch();
    }
    let mut argv = open::launch_line(entry).ok_or_else(|| io::Error::other("no Exec line"))?;
    // Deskbar and the palette also find Olo's programs beside themselves.
    if let Some(path) = argv[0].to_str().and_then(olo_xdg::find_program) {
        argv[0] = path.into_os_string();
    }
    if matches!(mode, Mode::NewWindow) {
        argv.push("--new-window".into());
    }
    open::spawn_entry(&argv, entry, token, matches!(mode, Mode::NewInstance))
}

pub fn open(target: &Target) -> io::Result<()> {
    open::open_activated(target, token)
}

/// Like `open`, but keep track of scope requests for a command about to exit.
pub fn open_for_command(target: &Target, scopes: &mut olo_xdg::scope::Pending) -> io::Result<()> {
    open::open_activated_in(target, token, Some(scopes))
}

pub fn open_with(handler: &Handler, paths: &[PathBuf]) -> io::Result<()> {
    open::open_with_activated(handler, paths, token)
}
