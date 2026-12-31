//! A tool request cannot name a host, session or command. The listener
//! can start before the first workspace, so queue that one request until
//! the workspace has presented its first frame.

use super::{RexWindow, WindowHandle, sign_in, the_hub, workspace};
use std::{
    sync::Mutex,
    time::{Duration, Instant},
};

struct Opening {
    action: &'static str,
    activation: Option<String>,
    until: Instant,
}

static OPENING: Mutex<Option<Opening>> = Mutex::new(None);

impl crate::alternate::HostedRex {
    pub fn open_personal_tool(action: &'static str, activation: Option<String>) -> Result<(), String> {
        if !crate::alternate::personal() || !matches!(action, "hosts" | "account" | "permissions" | "add-host" | "remote-access" | "sessions" | "colors" | "setup" | "ssh-forwarding") {
            return Err("Choose a Rex tool in this app’s private profile.".into());
        }
        let mut opening = OPENING.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(handle) = workspace() {
            drop(opening);
            show(action, activation, handle);
        } else {
            if opening.as_ref().is_some_and(|request| request.until > Instant::now()) {
                return Err("Wait for the current Rex tool to open.".into());
            }
            *opening = Some(Opening { action, activation, until: Instant::now() + Duration::from_secs(15) });
        }
        Ok(())
    }
}

pub(super) fn mounted() {
    let request = OPENING.lock().unwrap_or_else(|e| e.into_inner()).take();
    if let Some(Opening { action, activation, until }) = request
        && until > Instant::now()
        && let Some(handle) = workspace()
    {
        show(action, activation, handle);
    }
}

fn show(action: &'static str, activation: Option<String>, handle: WindowHandle<RexWindow>) {
    handle.update(move |v, cx| {
        if let Some(token) = activation {
            cx.activate_window_with_token(&token);
        } else {
            cx.activate_window();
        }
        if v.host_tools_blocked() || !sign_in::available() {
            return;
        }
        match action {
            "account" | "permissions" => v.choose_tool_host(action == "account").local(v.id),
            "ssh-forwarding" => v.open_forwarding(cx),
            "hosts" => crate::alternate::open_settings("rex/hosts"),
            "add-host" => crate::alternate::open_settings("rex/add-saved-host"),
            "remote-access" => crate::alternate::open_settings("rex/remote-access"),
            "setup" => v.execute_action("client.onboarding", None, cx),
            "sessions" | "colors" => {
                // A user who requests a terminal can connect to this
                // computer. The list of saved hosts stays disconnected.
                cx.emit("sessions".to_owned());
                if v.active_session.is_none() {
                    let hub = the_hub();
                    let _ = hub.connect_host_checked("local", |state| if state.hosts.get("local").is_some_and(|h| h.is_local) { Ok(()) } else { Err("Choose a local Rex server.".into()) });
                }
                if action == "colors" {
                    cx.emit("session-colors".to_owned());
                }
            }
            _ => {}
        }
    });
}
