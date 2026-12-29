//! A Rex server of a test's own: its socket, process tree, home and
//! network namespace (bwrap), under `OLO_REX_TEST_DIR` or the test scratch root.
//! Shared by the tests that need the real server: this crate's
//! `live.rs`, and the helper's (`crates/rex-link/tests/server.rs`, which
//! runs Olo's helper in front of it).
#![allow(dead_code)]

use std::{
    fs,
    os::unix::fs::DirBuilderExt,
    path::PathBuf,
    process::{Child, Command, Stdio},
    time::Duration,
};

use olo_rex_client::*;
use serde_json::json;
use tokio::{
    sync::mpsc,
    time::{sleep, timeout},
};

#[path = "../../../../tools/dev/test_dir.rs"]
mod test_dir;

pub type Result<T = ()> = std::result::Result<T, Box<dyn std::error::Error>>;
pub type Events = mpsc::UnboundedReceiver<ControlEventEnvelope>;

/// Parallel server fixtures need separate buffers for the account's login shell.
fn login_shell() -> Option<PathBuf> {
    use std::os::unix::ffi::OsStrExt as _;
    let mut buf = vec![0u8; 1024];
    loop {
        // SAFETY: A zeroed passwd is a valid empty record.
        let mut entry: libc::passwd = unsafe { std::mem::zeroed() };
        let mut found = std::ptr::null_mut();
        // SAFETY: getpwuid_r writes into this call's record, buffer and result pointer.
        let rc = unsafe { libc::getpwuid_r(libc::geteuid(), &mut entry, buf.as_mut_ptr().cast(), buf.len(), &mut found) };
        match rc {
            0 if !found.is_null() && !entry.pw_shell.is_null() => {
                // SAFETY: The NUL-terminated shell path lives in buf until we copy it.
                let shell = unsafe { std::ffi::CStr::from_ptr(entry.pw_shell) };
                return Some(PathBuf::from(std::ffi::OsStr::from_bytes(shell.to_bytes())));
            }
            libc::EINTR => continue,
            libc::ERANGE if buf.len() < 1 << 20 => buf.resize(buf.len() * 2, 0),
            _ => return None,
        }
    }
}

pub struct Scratch {
    pub child: Child,
    pub dir: PathBuf,
    pub sock: PathBuf,
    launcher: Command,
    _scratch: tempfile::TempDir,
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl Scratch {
    pub async fn start() -> Result<Option<Self>> {
        Self::start_with(std::env::var_os("OLO_REX_TEST_BIN").map(PathBuf::from)).await
    }

    pub async fn start_with(explicit: Option<PathBuf>) -> Result<Option<Self>> {
        if let Some(path) = &explicit
            && (!path.is_absolute() || !path.is_file())
        {
            return Err("OLO_REX_TEST_BIN needs the absolute path of a Rex test executable".into());
        }
        let rex = explicit.clone().unwrap_or_else(find_rex_binary);
        if !rex.is_file() && !std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default()).any(|d| d.join(&rex).is_file()) {
            eprintln!("skipping live Rex contract test: rex is not installed");
            return Ok(None);
        }
        if !std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default()).any(|dir| dir.join("bwrap").is_file()) {
            if explicit.is_some() {
                return Err("testing OLO_REX_TEST_BIN needs bwrap".into());
            }
            eprintln!("skipping live Rex contract test: bwrap is not installed");
            return Ok(None);
        }
        let scratch = match std::env::var_os("OLO_REX_TEST_DIR") {
            Some(root) => test_dir::create(std::path::Path::new(&root), "rex-", 6),
            None => test_dir::with_limit("rex-", 107 - "/new-listener".len()),
        };
        let dir = scratch.path().to_owned();
        assert!(dir.join("new-listener").as_os_str().len() <= 107, "OLO_REX_TEST_DIR leaves no room for the Glance socket");
        let home = dir.join("home");
        let runtime = dir.join("run");
        let sock = dir.join("rex.sock");
        for sub in [&home, &runtime, &dir.join("tmp")] {
            fs::DirBuilder::new().mode(0o700).create(sub)?;
        }
        // Rex also takes a per-endpoint startup lock below /run/user/UID.
        // Map that and /tmp to scratch disk. No host /home, /run or network.
        let addr = format!("unix://{}", sock.display());
        let uid = unsafe { libc::geteuid() };
        // The account's own shell, where it is outside what's bound: the
        // server starts it for a terminal made with no command (not
        // $SHELL), and one in the home folder (brush in ~/.local/bin, on the
        // dev server) wasn't there, so every such terminal failed. Bound
        // alone, read-only.
        let shell = login_shell().filter(|s| s.is_file() && !["/usr/", "/bin/", "/lib"].iter().any(|top| s.starts_with(top)));
        // Newer releases ship network helpers beside the server. Bind
        // only the matching files from the selected fixture directory.
        let fixture = dir.join("rex-under-test");
        let mut bind = Vec::new();
        if let Some(path) = &explicit {
            bind.push((path.clone(), fixture.clone()));
            for name in ["rex-net-pair", "rex-net-tailscale"] {
                let helper = path.with_file_name(name);
                if helper.symlink_metadata().is_ok_and(|m| m.is_file()) {
                    bind.push((helper, dir.join(name)));
                }
            }
        }
        let mut launcher = Command::new("bwrap");
        launcher
            .args([
                "--die-with-parent",
                "--unshare-net",
                "--unshare-pid",
                "--new-session",
                "--ro-bind",
                "/usr",
                "/usr",
                "--ro-bind",
                "/etc",
                "/etc",
                "--ro-bind",
                "/bin",
                "/bin",
                "--ro-bind",
                "/lib",
                "/lib",
                "--ro-bind-try",
                "/lib64",
                "/lib64",
                "--dev",
                "/dev",
                "--proc",
                "/proc",
                "--bind",
            ])
            .arg(&dir)
            .arg(&dir)
            .args(["--dir", "/run/user", "--bind"])
            .arg(&runtime)
            .arg(format!("/run/user/{uid}"))
            .arg("--bind")
            .arg(dir.join("tmp"))
            .arg("/tmp")
            .args(shell.iter().flat_map(|s| [std::ffi::OsStr::new("--ro-bind"), s.as_os_str(), s.as_os_str()]))
            .args(bind.iter().flat_map(|(source, dest)| [std::ffi::OsStr::new("--ro-bind"), source.as_os_str(), dest.as_os_str()]))
            .arg("--chdir")
            .arg(&home)
            .args(["--clearenv", "--setenv", "PATH", "/usr/local/bin:/usr/bin:/bin", "--setenv", "SHELL", "/bin/sh", "--setenv", "HOME"])
            .arg(&home)
            .args(["--setenv", "XDG_RUNTIME_DIR"])
            .arg(&runtime)
            .args(["--setenv", "XDG_STATE_HOME"])
            .arg(dir.join("state"))
            .args(["--setenv", "REX_SERVER_SOCKET"])
            .arg(&sock)
            .arg("--")
            .arg(if explicit.is_some() { fixture } else { rex })
            .args(["-S", &addr, "server", "run", "--listen", &addr, "--state-dir"])
            .arg(dir.join("rex-state"))
            .arg("--restore=false")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(fs::File::create(dir.join("server.log"))?);
        let child = launcher.spawn()?;
        let mut server = Self { child, dir, sock, launcher, _scratch: scratch };
        server.ready().await?;
        Ok(Some(server))
    }

    /// Replace only the test server. Keep its home, socket path, build and
    /// state directory so the client must notice the new process identity.
    pub async fn replace(&mut self) -> Result {
        use std::os::unix::fs::FileTypeExt;
        self.child.kill()?;
        self.child.wait()?;
        if let Ok(meta) = self.sock.symlink_metadata() {
            assert!(meta.file_type().is_socket());
            fs::remove_file(&self.sock)?;
        }
        self.child = self.launcher.spawn()?;
        self.ready().await
    }

    async fn ready(&mut self) -> Result {
        timeout(Duration::from_secs(5), async {
            loop {
                if tokio::net::UnixStream::connect(&self.sock).await.is_ok() {
                    return Ok::<(), std::io::Error>(());
                }
                if let Some(status) = self.child.try_wait()? {
                    return Err(std::io::Error::other(format!("scratch Rex exited {status}: {}", fs::read_to_string(self.dir.join("server.log"))?)));
                }
                sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .map_err(|_| "scratch Rex did not start in five seconds")??;
        Ok(())
    }

    pub async fn connect(&self) -> Result<(ControlClient, Events)> {
        let range = match std::env::var("OLO_REX_TEST_REVISION") {
            Ok(rev) => ApiRange::pinned(rev.parse()?),
            Err(std::env::VarError::NotPresent) => ApiRange::default(),
            Err(e) => return Err(e.into()),
        };
        self.connect_with_range(range).await
    }

    pub async fn connect_with_range(&self, range: ApiRange) -> Result<(ControlClient, Events)> {
        let stream = tokio::net::UnixStream::connect(&self.sock).await?;
        Ok(ControlClient::connect_unix_with_range(stream, ClientIdentity::olo_rex(None), range).await?)
    }

    pub async fn session(&self, ctrl: &ControlClient, label: &str) -> Result<(String, String, String)> {
        // (Bash by its name: /bin/sh is bash on Fedora, with a line editor,
        // and dash on Ubuntu, which reads a line in the terminal's own
        // canonical mode: a terminal's mode, and a typed line's longest,
        // were the distribution's.)
        let r = ctrl.session_create(Some(label), Some(json!({"command":["/bin/bash"],"cwd": self.dir.join("home")}))).await?.payload;
        Ok((r["session_id"].as_str().unwrap().into(), r["initial_windows"][0]["window_id"].as_str().unwrap().into(), r["initial_windows"][0]["block_ids"][0].as_str().unwrap().into()))
    }
}
