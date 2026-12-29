//! Linux checks shared by Agent Screens and Rex on the desktop and the host.

use std::{io, os::unix::fs::MetadataExt as _, path::Path};

/// A private procfs mount can hide a live task. Probe the thread ID too,
/// since a PID may now name a nonleader that pidfd_open cannot open.
pub fn task_has_exited(pid: i32) -> bool {
    // SAFETY: signal zero checks existence without delivering a signal.
    pid > 0 && unsafe { libc::syscall(libc::SYS_tkill, pid, 0) } < 0 && io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH)
}

/// An Agent Screen runs headless. The desktop on the computer's displays
/// names the backend explicitly after an upgrade.
pub fn desktop_session_command(cmdline: &[u8], privileged_login: bool) -> bool {
    let Some(arguments) = cmdline.strip_suffix(&[0]) else { return false };
    let named = |argument: &[u8]| arguments.split(|&byte| byte == 0).skip(1).any(|given| given == argument);
    !named(b"--headless") && (named(b"--tty-udev") || privileged_login)
}

/// Whether this account is the only member of its primary, same-named group.
pub fn is_private_user_group(uid: libc::uid_t, gid: libc::gid_t) -> bool {
    use std::ffi::CStr;

    let mut pw_buf: Vec<libc::c_char> = vec![0; 1024];
    let mut pw: libc::passwd = unsafe { std::mem::zeroed() };
    let mut pw_res: *mut libc::passwd = std::ptr::null_mut();
    loop {
        // SAFETY: `getpwuid_r` writes into our owned `pw` and `pw_buf`.
        let rc = unsafe { libc::getpwuid_r(uid, &mut pw, pw_buf.as_mut_ptr(), pw_buf.len(), &mut pw_res) };
        if rc == libc::ERANGE && pw_buf.len() < 64 * 1024 {
            pw_buf.resize(pw_buf.len() * 2, 0);
            continue;
        }
        if rc != 0 || pw_res.is_null() {
            return false;
        }
        break;
    }
    if pw.pw_gid != gid || pw.pw_name.is_null() {
        return false;
    }
    // SAFETY: `pw.pw_name` is a NUL-terminated string inside `pw_buf`.
    let pw_name = unsafe { CStr::from_ptr(pw.pw_name) }.to_bytes().to_vec();

    let mut gr_buf: Vec<libc::c_char> = vec![0; 1024];
    let mut gr: libc::group = unsafe { std::mem::zeroed() };
    let mut gr_res: *mut libc::group = std::ptr::null_mut();
    loop {
        // SAFETY: `getgrgid_r` writes into our owned `gr` and `gr_buf`.
        let rc = unsafe { libc::getgrgid_r(gid, &mut gr, gr_buf.as_mut_ptr(), gr_buf.len(), &mut gr_res) };
        if rc == libc::ERANGE && gr_buf.len() < 64 * 1024 {
            gr_buf.resize(gr_buf.len() * 2, 0);
            continue;
        }
        if rc != 0 || gr_res.is_null() {
            return false;
        }
        break;
    }
    if gr.gr_name.is_null() {
        return false;
    }
    // SAFETY: `gr.gr_name` is a NUL-terminated string inside `gr_buf`.
    let gr_name = unsafe { CStr::from_ptr(gr.gr_name) }.to_bytes();
    if gr_name != pw_name.as_slice() {
        return false;
    }
    if !gr.gr_mem.is_null() {
        let mut p = gr.gr_mem;
        loop {
            // SAFETY: `gr_mem` is a NULL-terminated array of NUL-terminated C strings inside `gr_buf`.
            let mem = unsafe { *p };
            if mem.is_null() {
                break;
            }
            let mem_bytes = unsafe { CStr::from_ptr(mem) }.to_bytes();
            if mem_bytes != pw_name.as_slice() {
                return false;
            }
            // SAFETY: advancing to next pointer in NULL-terminated `gr_mem`.
            p = unsafe { p.add(1) };
        }
    }
    true
}

/// A writable group is safe only within a private directory or for the
/// account's own private group. Always refuse world-writable directories.
pub fn uid_owned_dir_mode_safe(uid: libc::uid_t, st_uid: libc::uid_t, st_gid: libc::gid_t, st_mode: libc::mode_t, inside_private_ancestor: bool) -> bool {
    st_uid == uid && (st_mode & 0o002) == 0 && ((st_mode & 0o020) == 0 || inside_private_ancestor || is_private_user_group(uid, st_gid))
}

/// An Armada sandbox can map the account alone. Trust the overflow UID
/// there only for known system folders, since all other accounts have it too.
pub fn root_unmapped_owner(path: &Path, owner: u32) -> bool {
    const SYSTEM_FOLDERS: [&str; 7] = ["/run", "/run/user", "/var", "/var/tmp", "/tmp", "/home", "/var/home"];
    if !SYSTEM_FOLDERS.iter().any(|f| path == Path::new(f)) {
        return false;
    }
    static UNMAPPED: std::sync::OnceLock<Option<u32>> = std::sync::OnceLock::new();
    let unmapped = UNMAPPED.get_or_init(|| {
        // (`INSIDE OUTSIDE COUNT` a line: root is mapped when a range inside starts at 0.)
        let map = std::fs::read_to_string("/proc/self/uid_map").ok()?;
        if map.lines().any(|l| l.split_whitespace().next() == Some("0")) {
            return None;
        }
        Some(std::fs::read_to_string("/proc/sys/kernel/overflowuid").ok().and_then(|n| n.trim().parse().ok()).unwrap_or(65534))
    });
    *unmapped == Some(owner)
}

/// Check existing ancestors from the root down. Return whether a private
/// directory protects this path. System folders may have an unmapped owner.
pub fn verify_ancestors_safe(dir: &Path, uid: libc::uid_t) -> io::Result<bool> {
    let mut ancestors = Vec::new();
    let mut anc = dir.parent();
    while let Some(p) = anc {
        if p.as_os_str().is_empty() || p == Path::new("/") {
            break;
        }
        ancestors.push(p);
        anc = p.parent();
    }
    ancestors.reverse();
    let mut inside_private_ancestor = false;
    for p in ancestors {
        let m = match std::fs::metadata(p) {
            Ok(meta) if meta.is_dir() => meta,
            Ok(_) => return Err(io::Error::new(io::ErrorKind::PermissionDenied, format!("non-directory ancestor {}", p.display()))),
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error),
        };
        let mode = m.mode() as libc::mode_t;
        let auid = m.uid();
        let agid = m.gid();
        let safe_root = (auid == 0 || root_unmapped_owner(p, auid)) && ((mode & 0o022) == 0 || (mode & libc::S_ISVTX) != 0);
        let safe_self = uid_owned_dir_mode_safe(uid, auid, agid, mode, inside_private_ancestor);
        if !safe_root && !safe_self {
            return Err(io::Error::new(io::ErrorKind::PermissionDenied, format!("unsafe ancestor directory {}", p.display())));
        }
        if auid == uid && (mode & 0o077) == 0 {
            inside_private_ancestor = true;
        }
    }
    Ok(inside_private_ancestor)
}
