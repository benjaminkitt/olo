//! Start with a private home and no display, seat or bus.

use std::{os::unix::process::CommandExt, path::Path, process::Command};

#[path = "../../../tools/dev/test_dir.rs"]
mod test_dir;

fn private(cmd: &mut Command, home: &Path) {
    cmd.env_clear().current_dir(home).env("HOME", home).env("XDG_RUNTIME_DIR", home).env("TMPDIR", home);
    for key in ["DBUS_SYSTEM_BUS_ADDRESS", "DBUS_SESSION_BUS_ADDRESS"] {
        cmd.env(key, format!("unix:path={}/no-bus", home.display()));
    }
    // SAFETY: alarm is async-signal-safe and bounds only this child.
    unsafe {
        cmd.pre_exec(|| {
            libc::alarm(15);
            Ok(())
        });
    }
}

#[test]
fn settings_ignore_relative_xdg_folders_and_skip_named_pipes() {
    const CHILD: &str = "OLO_TEST_SETTINGS_PARENT";
    if std::env::var(CHILD).is_ok_and(|s| s == std::os::unix::process::parent_id().to_string()) {
        let path = std::env::current_dir().unwrap().join(".config/olo/app_server.json");
        assert_eq!(app_server::desktop::config_path(), path);
        let settings = app_server::desktop::load_settings();
        assert_eq!(settings.keyboard.layout_from_computer, Some(true));
        assert!(app_server::desktop::load_commands(&settings.keyboard, "", |_| None).is_empty());
        return;
    }
    let home = test_dir::new("startup.");
    let dir = home.path().join(".config/olo");
    std::fs::create_dir_all(&dir).unwrap();
    for name in ["app_server.json", "app_server.widgets.json", "commands.json"] {
        rustix::fs::mkfifoat(rustix::fs::CWD, dir.join(name), rustix::fs::Mode::RUSR | rustix::fs::Mode::WUSR).unwrap();
    }
    let mut cmd = Command::new(std::env::current_exe().unwrap());
    private(&mut cmd, home.path());
    cmd.args(["--exact", "settings_ignore_relative_xdg_folders_and_skip_named_pipes"]).env(CHILD, std::process::id().to_string());
    let pipe = cmd.status().unwrap();
    let relative = cmd.env("XDG_CONFIG_HOME", "relative").status().unwrap();
    assert!(pipe.success() && relative.success(), "settings on a pipe: {pipe}, with a relative XDG folder: {relative}");
}

#[cfg(feature = "udev")]
#[test]
fn the_session_hears_when_its_compositor_cannot_start() {
    let home = test_dir::new("startup.");
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_olo-app-server"));
    private(&mut cmd, home.path());
    // No EGL vendors means no software renderer. Never try a GPU.
    cmd.args(["--headless", "64x64"]).env("OLO_HEADLESS_RENDERER", "software").env("__EGL_VENDOR_LIBRARY_FILENAMES", home.path().join("no-egl.json"));
    let status = cmd.status().unwrap();
    assert_eq!(status.code(), Some(1), "app_server startup: {status}");
}
