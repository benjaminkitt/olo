//! olo-fork-launch APP: start APP as Deskbar and the palette do, by its
//! desktop entry (APP is the entry's id, or a window's app id), with an
//! activation token so its window comes forward. Olo's own apps without
//! an entry start as `olo-NAME`. app_server runs it for the person's own
//! shortcuts to apps (crates/app_server/src/fork/app_shortcuts.rs): a
//! launch waits on app_server for the token, which its loop can't do for
//! itself.
//!
//! Fork only (FORK.md).

use std::process::ExitCode;

use olo_protocol::launch::{self, Mode};
use olo_xdg::desktop_entry;

fn main() -> ExitCode {
    olo_crash::install();
    let Some(app) = std::env::args().nth(1).filter(|a| !a.is_empty()) else {
        eprintln!("usage: olo-fork-launch APP (a desktop entry's id, or an app id)");
        return ExitCode::from(1);
    };
    if let Some(entry) = desktop_entry::find(&app) {
        return match launch::desktop(&entry, Mode::Normal) {
            Ok(()) => ExitCode::SUCCESS,
            Err(e) => {
                eprintln!("olo-fork-launch: {app}: {e}");
                ExitCode::from(4)
            }
        };
    }
    // Olo's own (olo.terminal, terminal): its program beside us.
    let short = app.strip_prefix("olo.").unwrap_or(&app);
    if olo_xdg::apps::our_app(&app).is_some()
        && let Some(program) = olo_xdg::find_program(&format!("olo-{short}"))
    {
        return match olo_xdg::spawn_detached_app(&program.to_string_lossy(), &format!("olo.{short}")) {
            Ok(()) => ExitCode::SUCCESS,
            Err(e) => {
                eprintln!("olo-fork-launch: {app}: {e}");
                ExitCode::from(4)
            }
        };
    }
    eprintln!("olo-fork-launch: no app {app:?}");
    ExitCode::from(2)
}
