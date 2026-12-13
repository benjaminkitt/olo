//! olo-fork-frozen PID NAME: asks whether to wait for NAME, which stopped
//! answering, or force it to quit. app_server starts it when a window
//! clicked or typed into hasn't answered a ping in its patience, and
//! ends it when the program answers after all
//! (crates/app_server/src/fork/frozen.rs).
//!
//! Force Quit asks PID to end (SIGTERM), and ends it (SIGKILL) if it
//! hasn't in three seconds, as Performance's Stop Process does. Wait,
//! Escape and Return leave it be.
//!
//! Fork only (FORK.md).

use std::{process::ExitCode, time::Duration};

use olo_kit::widgets;

const APP_ID: &str = "olo.fork-frozen";
const BUTTONS: &[&str] = &["Force Quit", "Wait"];
const FORCE_QUIT: usize = 0;
const WAIT: usize = 1;

fn main() -> ExitCode {
    olo_crash::install();
    let args: Vec<String> = std::env::args().skip(1).collect();
    let (Some(pid), Some(name)) = (args.first().and_then(|p| p.parse::<i32>().ok()).filter(|p| *p > 1), args.get(1)) else {
        eprintln!("usage: olo-fork-frozen PID NAME");
        return ExitCode::from(1);
    };
    let name = name.clone();
    olo_kit::run(APP_ID, move |_| {
        let text = format!("“{name}” is not responding.\n\nYou can wait for it to respond, or force it to quit. Anything not saved in it will be lost.");
        widgets::open_app_alert_escaping("Not Responding", "warning", &text, BUTTONS, WAIT, move |choice| {
            if choice == Some(FORCE_QUIT) {
                force_quit(pid);
            }
        });
    });
    ExitCode::SUCCESS
}

/// SIGTERM, then SIGKILL if `pid` is still there after three seconds.
fn force_quit(pid: i32) {
    // SAFETY: plain kill on a pid the person chose to stop.
    unsafe { libc::kill(pid, libc::SIGTERM) };
    for _ in 0..30 {
        std::thread::sleep(Duration::from_millis(100));
        if !std::path::Path::new(&format!("/proc/{pid}")).exists() {
            return;
        }
    }
    // SAFETY: as above.
    unsafe { libc::kill(pid, libc::SIGKILL) };
}
