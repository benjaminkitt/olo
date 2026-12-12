use std::fs;
use std::io;
use std::os::fd::{AsRawFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::process::Command;

use olo_armada_elevation_wire::{ACCOUNT, wire};

use olo_armada_host_identity::{INSTALL_BIN_PATH as ARMADA, SERVICE_NAME};
const SUDO: &str = "/usr/bin/sudo";
const UNVERIFIED_RUN: &str = "This run couldn’t be verified. Restart the agent and try again.";

#[derive(Debug, PartialEq, Eq)]
struct Stat {
    parent: i32,
    start: u64,
}

pub struct Run {
    pub pid: i32,
    pub start: u64,
    pub spawn: u64,
    pub life: OwnedFd,
    pub daemon: OwnedFd,
    parent: i32,
}

impl Run {
    pub fn identify(pid: i32, start: u64, spawn: u64) -> io::Result<Self> {
        let install = Install { executable: Path::new(ARMADA), root: Path::new("/"), owner: 0 };
        Self::identify_run(pid, start, spawn, daemon_pid()?, account_uid()?, &install).map_err(|_| io::Error::other(UNVERIFIED_RUN))
    }

    fn identify_run(pid: i32, start: u64, spawn: u64, parent: i32, uid: u32, install: &Install<'_>) -> io::Result<Self> {
        let life = pidfd(pid)?;
        let daemon = pidfd(parent)?;
        let observer = stat(pid)?;
        if observer.parent != parent || observer.start != start || user_id(pid)? != uid || !is_init(pid)? || !install.matches(pid)? || !alive(&life)? || !alive(&daemon)? {
            return Err(io::Error::other(UNVERIFIED_RUN));
        }
        Ok(Self { pid, start, spawn, life, daemon, parent })
    }

    pub fn is_live(&self) -> io::Result<bool> {
        Ok(alive(&self.daemon)? && alive(&self.life)? && stat(self.pid)?.parent == self.parent)
    }

    pub fn permits(&self, stream: &OwnedFd) -> io::Result<bool> {
        let peer = wire::peer(stream)?;
        let life = peer_life(stream)?;
        if !same_exe(peer.pid, SUDO)? || !alive(&life)? {
            return Ok(false);
        }
        let mut pid = peer.pid;
        let mut life = life;
        let mut seen = Vec::new();
        for _ in 0..128 {
            if pid == self.pid {
                if stat(pid)?.start != self.start || !alive(&self.life)? {
                    return Ok(false);
                }
                // Check again once we have the whole chain. A PID that exited or a
                // process that moved out of the chain while we read it is no proof.
                for (child, record, handle) in seen {
                    if !alive(&handle)? || stat(child)? != record {
                        return Ok(false);
                    }
                }
                return alive(&self.life);
            }
            let record = stat(pid)?;
            if record.parent <= 1 || record.parent == pid || !alive(&life)? {
                return Ok(false);
            }
            let parent = record.parent;
            seen.push((pid, record, life));
            pid = parent;
            life = pidfd(pid)?;
        }
        Ok(false)
    }
}

pub fn account_uid() -> io::Result<u32> {
    // The supported dedicated account is local. Never resolve it with a
    // caller-supplied NSS name or regard a second passwd entry as equivalent.
    let passwd = fs::read_to_string("/etc/passwd")?;
    let mut records = passwd.lines().filter_map(|line| line.strip_prefix(ACCOUNT).and_then(|rest| rest.strip_prefix(':')));
    let uid = records.next().and_then(|line| line.split(':').nth(1)).and_then(|value| value.parse::<u32>().ok());
    match uid {
        Some(uid) if uid != 0 && records.next().is_none() => Ok(uid),
        _ => Err(io::Error::other("the dedicated Olo Agent Armada account is missing or invalid")),
    }
}

pub fn daemon_peer(stream: &OwnedFd, peer: libc::ucred) -> io::Result<bool> {
    let life = peer_life(stream)?;
    Ok(peer.uid == account_uid()? && same_exe(peer.pid, ARMADA)? && peer.pid == daemon_pid()? && alive(&life)?)
}

fn daemon_pid() -> io::Result<i32> {
    let output = Command::new("/usr/bin/systemctl").args(["show", "--property=MainPID", "--value", SERVICE_NAME]).env_clear().output()?;
    if !output.status.success() {
        return Err(io::Error::other("cannot confirm the Armada system service"));
    }
    let pid = String::from_utf8_lossy(&output.stdout).trim().parse::<i32>().ok();
    pid.filter(|pid| *pid > 1).ok_or_else(|| io::Error::other("the Armada system service is down"))
}

fn user_id(pid: i32) -> io::Result<u32> {
    let status = fs::read_to_string(format!("/proc/{pid}/status"))?;
    status.lines().find_map(|line| line.strip_prefix("Uid:")).and_then(|values| values.split_whitespace().next()).and_then(|uid| uid.parse().ok()).ok_or_else(invalid_proc)
}

fn is_init(pid: i32) -> io::Result<bool> {
    Ok(fs::read(format!("/proc/{pid}/cmdline"))?.split(|byte| *byte == 0).nth(1) == Some(b"agent-init"))
}

fn same_exe(pid: i32, expected: &str) -> io::Result<bool> {
    let expected = fs::metadata(expected)?;
    let actual = fs::metadata(format!("/proc/{pid}/exe"))?;
    Ok(expected.uid() == 0 && expected.mode() & 0o022 == 0 && (expected.dev(), expected.ino()) == (actual.dev(), actual.ino()))
}

struct Install<'a> {
    executable: &'a Path,
    root: &'a Path,
    owner: u32,
}

impl Install<'_> {
    fn matches(&self, pid: i32) -> io::Result<bool> {
        let Some(path) = self.trusted_path()? else { return Ok(false) };
        let installed = fs::OpenOptions::new().read(true).custom_flags(libc::O_PATH | libc::O_NOFOLLOW).open(&path)?;
        let current = installed.metadata()?;
        if !current.is_file() || !self.trusts(&current) {
            return Ok(false);
        }
        let executable = fs::OpenOptions::new().read(true).custom_flags(libc::O_PATH).open(format!("/proc/{pid}/exe"))?;
        let running = executable.metadata()?;
        if (running.dev(), running.ino()) == (current.dev(), current.ino()) {
            return Ok(true);
        }
        if !running.is_file() || !self.trusts(&running) || running.mode() & 0o111 == 0 || running.nlink() != 0 || running.dev() != current.dev() {
            return Ok(false);
        }

        // Read the former name from the same open file as the inode. Hold both
        // descriptors while checking the mount, so its ID cannot be recycled.
        let former = fs::read_link(format!("/proc/self/fd/{}", executable.as_raw_fd()))?;
        if former.as_os_str().as_bytes().strip_suffix(b" (deleted)") != Some(path.as_os_str().as_bytes())
            || mount_id(&executable)? != mount_id(&installed)?
        {
            return Ok(false);
        }
        let ours = fs::metadata("/proc/self/ns/mnt")?;
        let theirs = fs::metadata(format!("/proc/{pid}/ns/mnt"))?;
        Ok((ours.dev(), ours.ino()) == (theirs.dev(), theirs.ino()))
    }

    fn trusted_path(&self) -> io::Result<Option<PathBuf>> {
        olo_armada_elevation_wire::install::trusted_path(self.root, self.executable, self.owner, false)
    }

    fn trusts(&self, info: &fs::Metadata) -> bool {
        info.uid() == self.owner && info.mode() & 0o022 == 0
    }
}

fn mount_id(file: &fs::File) -> io::Result<u64> {
    let info = fs::read_to_string(format!("/proc/self/fdinfo/{}", file.as_raw_fd()))?;
    info.lines().find_map(|line| line.strip_prefix("mnt_id:")).and_then(|id| id.trim().parse().ok()).ok_or_else(invalid_proc)
}

fn stat(pid: i32) -> io::Result<Stat> {
    let report = fs::read(format!("/proc/{pid}/stat"))?;
    // comm may contain spaces, parentheses or bytes that are not UTF-8.
    let end = report.iter().rposition(|byte| *byte == b')').ok_or_else(invalid_proc)?;
    let fields = std::str::from_utf8(&report[end + 1..]).map_err(|_| invalid_proc())?;
    let mut fields = fields.split_ascii_whitespace();
    let parent = fields.nth(1).and_then(|v| v.parse().ok()).ok_or_else(invalid_proc)?;
    let start = fields.nth(17).and_then(|v| v.parse().ok()).ok_or_else(invalid_proc)?;
    Ok(Stat { parent, start })
}

fn invalid_proc() -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, "cannot read the kernel process identity")
}

fn pidfd(pid: i32) -> io::Result<OwnedFd> {
    if pid <= 1 {
        return Err(invalid_proc());
    }
    wire::fd(unsafe { libc::syscall(libc::SYS_pidfd_open, pid, 0) } as i32)
}

fn peer_life(stream: &OwnedFd) -> io::Result<OwnedFd> {
    let mut raw = -1i32;
    let mut length = std::mem::size_of_val(&raw) as libc::socklen_t;
    wire::result(unsafe { libc::getsockopt(stream.as_raw_fd(), libc::SOL_SOCKET, libc::SO_PEERPIDFD, (&raw mut raw).cast(), &mut length) })?;
    wire::fd(raw)
}

pub fn alive(handle: &OwnedFd) -> io::Result<bool> {
    let mut poll = libc::pollfd { fd: handle.as_raw_fd(), events: libc::POLLIN, revents: 0 };
    Ok(wire::result(unsafe { libc::poll(&mut poll, 1, 0) })? == 0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
    use std::os::unix::process::CommandExt;
    use std::process::{Child, Stdio};

    // A concurrent fork can inherit a writable copy of the other test’s
    // executable until exec closes it. Linux then refuses to start that file.
    static INSTALL_AND_SPAWN: std::sync::Mutex<()> = std::sync::Mutex::new(());

    struct Fixture(PathBuf);

    impl Fixture {
        fn new(name: &str) -> Self {
            let root = std::env::temp_dir().join(format!("armada-{name}-{}", std::process::id()));
            fs::DirBuilder::new().mode(0o700).create(&root).unwrap();
            let root = root.canonicalize().unwrap();
            fs::write(root.join("agent-init"), []).unwrap();
            Self(root)
        }

        fn install(&self, path: &Path) {
            let next = self.0.join("next");
            fs::copy("/usr/bin/cat", &next).unwrap();
            fs::set_permissions(&next, fs::Permissions::from_mode(0o755)).unwrap();
            fs::rename(next, path).unwrap();
        }

        fn start(&self, program: &Path, claimed: &Path) -> Child {
            // cat reads the empty agent-init file, then waits for EOF on our pipe.
            Command::new(program).current_dir(&self.0).arg0(claimed).args(["agent-init", "-"]).stdin(Stdio::piped()).spawn().unwrap()
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn a_live_init_survives_two_updates_but_its_identity_must_still_match() {
        let _guard = INSTALL_AND_SPAWN.lock().unwrap_or_else(|e| e.into_inner());
        let fixture = Fixture::new("updates");
        let path = fixture.0.join("olo-armadad");
        let uid = fs::metadata(&fixture.0).unwrap().uid();
        let install = Install { executable: &path, root: &fixture.0, owner: uid };
        fixture.install(&path);
        let mut child = fixture.start(&path, &path);
        let pid = child.id() as i32;
        let parent = std::process::id() as i32;
        let start = stat(pid).unwrap().start;
        let identify = |start, parent, uid| Run::identify_run(pid, start, 1, parent, uid, &install);
        let run = identify(start, parent, uid).unwrap();
        for _ in 0..2 {
            fixture.install(&path);
            assert!(identify(start, parent, uid).unwrap().is_live().unwrap());
        }
        assert!(identify(start + 1, parent, uid).is_err());
        assert!(identify(start, pid, uid).is_err());
        assert!(identify(start, parent, uid ^ 1).is_err());
        fs::set_permissions(&fixture.0, fs::Permissions::from_mode(0o770)).unwrap();
        assert!(identify(start, parent, uid).is_err());
        fs::set_permissions(&fixture.0, fs::Permissions::from_mode(0o700)).unwrap();
        assert!(child.wait().unwrap().success());
        assert!(!run.is_live().unwrap());
        assert!(identify(start, parent, uid).is_err());
    }

    #[test]
    fn an_updated_init_uses_the_resolved_install_path_only_through_trusted_links() {
        let _guard = INSTALL_AND_SPAWN.lock().unwrap_or_else(|e| e.into_inner());
        let fixture = Fixture::new("atomic");
        let usr = fixture.0.join("usr");
        fs::create_dir(&usr).unwrap();
        fs::create_dir_all(fixture.0.join("var/usrlocal/bin")).unwrap();
        std::os::unix::fs::symlink("../var/usrlocal", usr.join("local")).unwrap();
        let path = usr.join("local/bin/olo-armadad");
        let uid = fs::metadata(&fixture.0).unwrap().uid();
        let install = Install { executable: &path, root: &fixture.0, owner: uid };
        fixture.install(&path);
        let mut child = fixture.start(&path, &path);
        let pid = child.id() as i32;
        let start = stat(pid).unwrap().start;
        let identify = || Run::identify_run(pid, start, 1, std::process::id() as i32, uid, &install);
        fixture.install(&path);
        assert!(identify().unwrap().is_live().unwrap());
        fs::set_permissions(&usr, fs::Permissions::from_mode(0o770)).unwrap();
        assert!(identify().is_err());
        assert!(child.wait().unwrap().success());
    }

    #[test]
    fn a_claimed_install_path_and_a_literal_deleted_suffix_are_refused() {
        let _guard = INSTALL_AND_SPAWN.lock().unwrap_or_else(|e| e.into_inner());
        let fixture = Fixture::new("names");
        let path = fixture.0.join("olo-armadad");
        let uid = fs::metadata(&fixture.0).unwrap().uid();
        let install = Install { executable: &path, root: &fixture.0, owner: uid };
        fixture.install(&path);
        for name in ["other", "olo-armadad (deleted)"] {
            let other = fixture.0.join(name);
            fixture.install(&other);
            let mut child = fixture.start(&other, &path);
            let pid = child.id() as i32;
            let start = stat(pid).unwrap().start;
            let identify = || Run::identify_run(pid, start, 1, std::process::id() as i32, uid, &install);
            assert!(identify().is_err());
            fs::remove_file(other).unwrap();
            assert!(identify().is_err());
            assert!(child.wait().unwrap().success());
        }
    }
}
