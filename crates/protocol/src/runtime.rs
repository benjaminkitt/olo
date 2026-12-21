use std::{
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
};

pub(crate) fn absolute_dir(key: &str) -> Option<PathBuf> {
    std::env::var_os(key).map(PathBuf::from).filter(|path| path.is_absolute())
}

/// Resolve the runtime directory used by Olo protocol services.
pub fn dir() -> PathBuf {
    dir_under(Path::new("/run/user"))
}

fn dir_under(users: &Path) -> PathBuf {
    if let Some(path) = absolute_dir("XDG_RUNTIME_DIR") {
        return path;
    }
    let uid = rustix::process::getuid().as_raw();
    let standard = users.join(uid.to_string());
    if standard.metadata().is_ok_and(|m| m.is_dir() && m.uid() == uid) { standard } else { absolute_dir("TMPDIR").unwrap_or_else(|| PathBuf::from("/tmp")) }
}

pub(crate) fn state_dir() -> PathBuf {
    let path = dir().join("olo-state");
    let _ = std::fs::create_dir_all(&path);
    path
}

#[cfg(test)]
mod tests {
    use std::{env, process::Command};

    use super::*;

    #[test]
    fn runtime_fallback_requires_an_absolute_tmpdir() {
        const USERS: &str = "OLO_TEST_RUNTIME_USERS";
        const EXPECTED: &str = "OLO_TEST_RUNTIME_FALLBACK";
        if let Some(users) = env::var_os(USERS) {
            assert_eq!(dir_under(Path::new(&users)), PathBuf::from(env::var_os(EXPECTED).unwrap()));
            return;
        }

        let scratch = crate::test_dir::new("runtime-fallback-");
        let users = scratch.path().join("missing-users");
        let system_tmp = Path::new("/tmp");
        for (tmpdir, expected) in [(Path::new("relative-tmp"), system_tmp), (Path::new(""), system_tmp), (scratch.path(), scratch.path())] {
            let output = Command::new(env::current_exe().unwrap())
                .args(["--exact", "runtime::tests::runtime_fallback_requires_an_absolute_tmpdir"])
                .current_dir(scratch.path())
                .env_remove("XDG_RUNTIME_DIR")
                .env("TMPDIR", tmpdir)
                .env(USERS, &users)
                .env(EXPECTED, expected)
                .output()
                .unwrap();
            assert!(output.status.success(), "TMPDIR={tmpdir:?}\n{}{}", String::from_utf8_lossy(&output.stdout), String::from_utf8_lossy(&output.stderr));
        }
    }
}
