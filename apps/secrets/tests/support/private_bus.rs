//! A private Secret Service bus. The program being tested and the
//! clients inside a test get the same address before either starts.

#[path = "../../../../tools/dev/test_child.rs"]
pub(crate) mod test_child;
#[path = "../../../../tools/dev/test_invocation.rs"]
mod test_invocation;

use std::path::PathBuf;

pub struct Running(pub std::process::Child);

impl Drop for Running {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// Start only the requested test in the private home. A missing
/// prerequisite or a misspelled test name must fail the outer test.
pub fn private_keyring(test: &str) -> Option<(PathBuf, String, smol::Task<()>)> {
    use std::{
        process::Command,
        time::{Duration, Instant},
    };
    let invocation = test_invocation::Invocation { marker: "OLO_TEST_SECRETS_BUS", test, args: &["--include-ignored", "--exact", test, "--nocapture"] };
    if !invocation.is_child() {
        // zbus cannot read escaped bytes in a filesystem address back.
        let folder = if crate::test_dir::root().to_str().is_some_and(|s| s.chars().all(|c| c.is_ascii_alphanumeric() || "-_/.".contains(c))) {
            crate::test_dir::with_limit("keyring-", 102)
        } else {
            crate::test_dir::create(std::path::Path::new("/var/tmp"), "keyring-", 6)
        };
        let dir = folder.path();
        let mut child = Running(
            invocation
                .prepare(Command::new(std::env::current_exe().unwrap()).env_clear())
                .env("HOME", dir)
                .env("TMPDIR", dir)
                .env("XDG_CONFIG_HOME", dir)
                .env("XDG_RUNTIME_DIR", dir)
                .env("WAYLAND_DISPLAY", "test-display")
                .env("DBUS_SYSTEM_BUS_ADDRESS", "unix:path=/nonexistent")
                .env("DBUS_SESSION_BUS_ADDRESS", format!("unix:path={}/bus", dir.display()))
                .spawn()
                .unwrap(),
        );
        assert!(test_child::wait(&mut child.0, Instant::now() + Duration::from_secs(75)).success());
        assert!(dir.join("served").is_file(), "the private bus test did not run");
        folder.close().unwrap();
        return None;
    }
    let dir = PathBuf::from(std::env::var_os("HOME").unwrap());
    let address = format!("unix:path={}/bus", dir.display());
    assert_eq!(std::env::var("DBUS_SESSION_BUS_ADDRESS").unwrap(), address);
    let mut bus = smol::block_on(olo_bus::bus::Bus::for_address(Some(&address))).unwrap();
    let task = smol::spawn(async move { bus.run().await.unwrap() });
    std::fs::write(dir.join("served"), []).unwrap();
    Some((dir, address, task))
}
