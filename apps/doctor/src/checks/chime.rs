//! Inspect the chime without running it. The user installation and the
//! copy systemd starts can be updated at different times.
use super::{CHIME_SERVICE, CHIME_UNIT, CHIME_UNIT_PATH, CHIME_WANTED, Step, chime_program};
use std::{
    fs::{File, Metadata},
    io::{self, ErrorKind, Read},
    os::unix::fs::{FileExt, OpenOptionsExt, PermissionsExt},
    path::Path,
    time::SystemTime,
};

// This part of the command's usage line has been present since its first release.
pub(crate) const SAYS: &str = "usage: olo-chime --boot | --pcm NAME";

pub(crate) fn open(path: &Path) -> io::Result<File> {
    // A linked bin directory is fine. The installer puts a regular file at its leaf.
    File::options().read(true).custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_NOCTTY).open(path)
}

pub(crate) fn runnable(meta: &Metadata) -> bool {
    meta.is_file() && (64..=256 << 20).contains(&meta.len()) && meta.permissions().mode() & 0o122 == 0o100
}

// Match the native build check in olo_protocol::updates::check_folder.
pub(crate) fn native(header: &[u8]) -> bool {
    let machine = match std::env::consts::ARCH {
        "x86_64" => 62,
        "aarch64" => 183,
        "riscv64" => 243,
        _ => return false,
    };
    header.len() >= 64 && &header[..7] == b"\x7fELF\x02\x01\x01" && matches!(u16::from_le_bytes([header[16], header[17]]), 2 | 3) && u16::from_le_bytes([header[18], header[19]]) == machine
}

pub(super) enum Program {
    Missing,
    Broken,
    Ready(Installed),
}

pub(super) struct Installed {
    file: File,
    modified: SystemTime,
    len: u64,
}

impl Installed {
    /// Copying an unchanged program during an upgrade gives it a newer
    /// date. Compare just that case, using the descriptors already checked.
    pub(super) fn updates(&self, old: &Self) -> io::Result<bool> {
        if self.modified <= old.modified {
            return Ok(false);
        }
        if self.len != old.len {
            return Ok(true);
        }
        let (mut a, mut b) = ([0; 16384], [0; 16384]);
        let mut offset = 0;
        while offset < self.len {
            let n = (self.len - offset).min(a.len() as u64) as usize;
            self.file.read_exact_at(&mut a[..n], offset)?;
            old.file.read_exact_at(&mut b[..n], offset)?;
            if a[..n] != b[..n] {
                return Ok(true);
            }
            offset += n as u64;
        }
        Ok(false)
    }
}

/// None leaves unrelated files and links alone. An empty file only belongs
/// to Olo when its boot service is present.
pub(super) fn program(path: &Path) -> Option<Program> {
    use std::os::fd::AsRawFd;
    if path.symlink_metadata().is_ok_and(|meta| !meta.is_file()) {
        return None;
    }
    let mut file = match open(path) {
        Err(e) if e.kind() == ErrorKind::NotFound => return Some(Program::Missing),
        other => other.ok()?,
    };
    let meta = file.metadata().ok()?;
    if !meta.is_file() || meta.len() > 256 << 20 {
        return None;
    }
    if meta.len() == 0 {
        return Some(Program::Broken);
    }
    let mut header = [0; 64];
    file.read_exact(&mut header).ok()?;
    let pinned = format!("/proc/self/fd/{}", file.as_raw_fd());
    if !native(&header) || !olo_xdg::supports_reader(Path::new(&pinned), SAYS.as_bytes()) {
        return None;
    }
    Some(if runnable(&meta) { Program::Ready(Installed { file, modified: meta.modified().ok()?, len: meta.len() }) } else { Program::Broken })
}

pub(super) struct Boot {
    pub program: Program,
    pub unit: bool,
    pub enabled: bool,
}

/// A masked service or an administrator's own program is not an Olo install.
pub(super) fn boot(root: &Path) -> Option<Boot> {
    let under = |p: &str| root.join(p.trim_start_matches('/'));
    let path = under(CHIME_UNIT_PATH);
    let unit = match path.symlink_metadata() {
        Err(e) if e.kind() == ErrorKind::NotFound => false,
        Ok(meta) if meta.is_file() && meta.len() == CHIME_UNIT.len() as u64 && std::fs::read_to_string(path).ok()? == CHIME_UNIT => true,
        _ => return None,
    };
    let wants = under(CHIME_WANTED);
    let enabled = match wants.symlink_metadata() {
        Err(e) if e.kind() == ErrorKind::NotFound => false,
        Ok(meta) if meta.is_symlink() => {
            let link = wants.read_link().ok()?;
            if link != Path::new(CHIME_UNIT_PATH) && link != Path::new("../olo-chime.service") {
                return None;
            }
            unit
        }
        _ => return None,
    };
    let copy = root.join(chime_program().strip_prefix("/").ok()?);
    if copy.parent()?.is_symlink() {
        return None;
    }
    let program = program(&copy)?;
    if !unit && matches!(program, Program::Broken) {
        return None;
    }
    Some(Boot { program, unit, enabled })
}

/// Check again before the helper changes the program or service. A scan
/// may predate a replacement, including when the person chooses Undo.
pub(crate) fn ready(steps: &[Step]) -> bool {
    let touches_chime = steps.iter().any(|step| match step {
        Step::InstallProgram { to, .. } | Step::CopyFile { to, .. } => *to == chime_program(),
        Step::WriteFile { path, .. } | Step::RemoveFile { path } => path == Path::new(CHIME_UNIT_PATH) || *path == chime_program(),
        Step::Unit { name, .. } => name == CHIME_SERVICE,
        _ => false,
    });
    !touches_chime || boot(Path::new("/")).is_some()
}

pub(crate) fn can_replace(path: &Path, source: &Metadata) -> bool {
    match program(path) {
        Some(Program::Ready(old)) => source.modified().is_ok_and(|new| new > old.modified),
        Some(Program::Missing | Program::Broken) => true,
        None => false,
    }
}

#[cfg(test)]
pub(super) fn test_program(path: &Path, mode: u32) {
    let mut bytes = vec![0; 64];
    bytes[..7].copy_from_slice(b"\x7fELF\x02\x01\x01");
    bytes[16] = 3;
    bytes[18] = match std::env::consts::ARCH {
        "x86_64" => 62,
        "aarch64" => 183,
        "riscv64" => 243,
        _ => unreachable!(),
    };
    bytes.extend_from_slice(SAYS.as_bytes());
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, bytes).unwrap();
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
}
