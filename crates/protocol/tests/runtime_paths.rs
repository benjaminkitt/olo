use std::{
    env,
    path::{Path, PathBuf},
    process::Command,
};

use olo_protocol::{
    airplay,
    airpods::AirPodsState,
    browser::MemoryLimits,
    diskbackup,
    doctor::DoctorFound,
    glance,
    notifications::{Attention, NotificationState},
    performance::{EcStorm, SupervisorState},
    phone::PhoneState,
    pool::PoolMeters,
    recording,
    sharing::SharingState,
    voice,
};

#[path = "../../../tools/dev/test_dir.rs"]
mod test_dir;

#[test]
fn service_paths_require_absolute_directories() {
    const EXPECTED: &str = "OLO_TEST_EXPECTED_RUNTIME";
    let overrides = ["OLO_AIRPODS_DIR", "OLO_DISKBACKUP_DIR", "OLO_VOICE_DIR", "OLO_PHONE_DIR", "OLO_AIRPLAY_DIR", glance::DIR_ENV];

    if let Some(runtime) = env::var_os(EXPECTED).map(PathBuf::from) {
        let absolute = env::var_os("OLO_TEST_EXPECTED_OVERRIDE").map(PathBuf::from);
        let service = absolute.as_deref().unwrap_or(&runtime);
        let config_home = PathBuf::from(env::var_os("XDG_CONFIG_HOME").unwrap());
        let config = absolute.clone().unwrap_or_else(|| config_home.join("olo"));
        let diskbackup_settings = if absolute.is_some() { "diskbackup-settings.json" } else { "diskbackup.json" };
        let voice_settings = if absolute.is_some() { "voice-settings.json" } else { "voice.json" };
        let glance = absolute.clone().unwrap_or_else(|| runtime.join("olo-glance/wayland-7"));

        for (got, want) in [
            (AirPodsState::socket(), service.join("olo-airpods.sock")),
            (AirPodsState::path(), service.join("olo-airpods.json")),
            (diskbackup::socket(), service.join("olo-diskbackup.sock")),
            (diskbackup::State::path(), service.join("olo-diskbackup.json")),
            (diskbackup::Settings::path(), config.join(diskbackup_settings)),
            (voice::State::path(), service.join("olo-voice.json")),
            (voice::Settings::path(), config.join(voice_settings)),
            (voice::Boosts::path(), config.join("voice-boost.json")),
            (PhoneState::socket(), service.join("olo-phone.sock")),
            (PhoneState::path(), service.join("olo-phone.json")),
            (glance::dir(), glance),
            (DoctorFound::path(), runtime.join("olo-doctor-found.json")),
            (PoolMeters::path(), runtime.join("olo-pool-meters-wayland-7.json")),
            (EcStorm::path(), runtime.join("olo-state/ec-storm.json")),
            (SupervisorState::path(), runtime.join("olo-supervisor.json")),
        ] {
            assert_eq!(got, want);
        }
        // State path lookups create their parent directory. Use only the private runtime.
        if runtime.starts_with(env::current_dir().unwrap()) {
            let state = runtime.join("olo-state");
            assert_eq!(airplay::dir(), absolute.unwrap_or_else(|| state.join("airplay")));
            assert_eq!(recording::path_for("wayland-7"), state.join("recording-wayland-7.json"));
            assert_eq!(MemoryLimits::path(), state.join("browser-wayland-7.limit"));
            assert_eq!(Attention::path(), state.join("attention-wayland-7.json"));
            assert_eq!(NotificationState::path(), state.join("notifications-wayland-7.json"));
            assert_eq!(SharingState::path(), state.join("sharing-wayland-7.json"));
        }
        return;
    }

    let scratch = test_dir::new("protocol-paths-");
    let runtime = scratch.path().join("run");
    let service = scratch.path().join("service");
    let fallback = olo_xdg_runtime_fallback();
    for (xdg, override_dir, expected_runtime, expected_override) in [
        (Some(runtime.as_path()), Some(service.as_path()), runtime.as_path(), Some(service.as_path())),
        (Some(runtime.as_path()), Some(Path::new("")), runtime.as_path(), None),
        (Some(runtime.as_path()), Some(Path::new("relative-override")), runtime.as_path(), None),
        (Some(Path::new("")), None, fallback.as_path(), None),
        (Some(Path::new("relative-runtime")), None, fallback.as_path(), None),
        (None, None, fallback.as_path(), None),
    ] {
        let mut child = Command::new(env::current_exe().unwrap());
        child
            .args(["--exact", "service_paths_require_absolute_directories"])
            .current_dir(scratch.path())
            .env("XDG_CONFIG_HOME", scratch.path().join("config"))
            .env("WAYLAND_DISPLAY", "wayland-7")
            .env(EXPECTED, expected_runtime)
            .env_remove("OLO_TEST_EXPECTED_OVERRIDE")
            .env_remove("XDG_RUNTIME_DIR");
        if let Some(xdg) = xdg {
            child.env("XDG_RUNTIME_DIR", xdg);
        }
        for key in overrides {
            child.env_remove(key);
            if let Some(value) = override_dir {
                child.env(key, value);
            }
        }
        if let Some(expected_override) = expected_override {
            child.env("OLO_TEST_EXPECTED_OVERRIDE", expected_override);
        }
        let output = child.output().unwrap();
        assert!(output.status.success(), "XDG_RUNTIME_DIR={xdg:?}, override={override_dir:?}\n{}{}", String::from_utf8_lossy(&output.stdout), String::from_utf8_lossy(&output.stderr));
    }
}

fn olo_xdg_runtime_fallback() -> PathBuf {
    use std::os::unix::fs::MetadataExt;

    let uid = rustix::process::getuid().as_raw();
    let standard = PathBuf::from(format!("/run/user/{uid}"));
    if standard.metadata().is_ok_and(|m| m.is_dir() && m.uid() == uid) {
        standard
    } else {
        env::var_os("TMPDIR").map(PathBuf::from).filter(|path| path.is_absolute()).unwrap_or_else(|| PathBuf::from("/tmp"))
    }
}
