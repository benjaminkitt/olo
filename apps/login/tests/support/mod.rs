//! Each daemon runs with its own people, PAM rules, sockets and sessions.

#[allow(dead_code)]
#[path = "../../../../tools/dev/test_dir.rs"]
mod test_dir;

use std::{
    path::Path,
    process::{Child, Command},
};

/// The path appears in both PAM rules and shell scripts.
pub fn folder(prefix: &str) -> tempfile::TempDir {
    let dir = test_dir::with_limit(prefix, 107 - "/remote-desktop.sock".len());
    if dir.path().as_os_str().as_encoded_bytes().iter().all(|b| b.is_ascii_alphanumeric() || b"/._-".contains(b)) { dir } else { test_dir::create(Path::new("/var/tmp"), prefix, 6) }
}

pub struct Daemon {
    pub child: Child,
    _dir: tempfile::TempDir,
}

impl Daemon {
    pub fn start(program: &Path, dir: tempfile::TempDir, env: &[(&str, &str)]) -> Daemon {
        let child = Command::new(program).args(["--daemon", "--test"]).arg(dir.path()).env("LC_ALL", "C").envs(env.iter().copied()).spawn().unwrap();
        Daemon { child, _dir: dir }
    }
}

impl Drop for Daemon {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}
