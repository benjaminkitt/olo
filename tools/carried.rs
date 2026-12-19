//! The programs Olo builds for Rex hosts. Only an explicit skip or a
//! development build without Zig can leave an empty file in OUT_DIR.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::Command;

/// Cargo can leave an older executable in the target directory after a
/// failed build. Check the command before reading the file.
pub fn build(cargo: &mut Command, package: &str, triple: &str, executable: &Path) -> Vec<u8> {
    let result = cargo.output().unwrap_or_else(|e| panic!("couldn't start Cargo for {package} on {triple}: {e}"));
    let stderr = String::from_utf8_lossy(&result.stderr);
    if !result.status.success() {
        panic!("Cargo failed to build {package} for {triple} ({}):\n{stderr}", result.status);
    }
    let bytes = std::fs::read(executable).unwrap_or_else(|e| panic!("Cargo built {package} for {triple} but couldn't read {}: {e}\n{stderr}", executable.display()));
    if bytes.is_empty() {
        panic!("Cargo built {package} for {triple} but {} is empty\n{stderr}", executable.display());
    }
    bytes
}

/// Cargo may have the script's stdout and fingerprint after a partial
/// restore. Ask it to run the script again if the file it names is gone.
pub fn publish(path: &Path, variable: &str, arch: &str, bytes: &[u8]) {
    // Cargo dates the script's result at the start of the run. A newer
    // output would trigger another build every time. Use the same stamp
    // so rex-carried-check can still pick the newest build. If Cargo
    // moves its stamp, keep the file's own date and take the extra run.
    let stamp = path.with_file_name("../run/invoked.timestamp");
    std::fs::File::create(path)
        .and_then(|mut file| {
            file.write_all(bytes)?;
            if let Ok(start) = stamp.metadata().and_then(|m| m.modified()) {
                file.set_modified(start)?;
            }
            Ok(())
        })
        .unwrap_or_else(|e| panic!("couldn't write {} for {arch}: {e}", path.display()));
    println!("cargo:rerun-if-changed={}", path.display());
    println!("cargo:rustc-env={variable}_{}={}", arch.to_uppercase(), path.display());
}

/// Where Zig keeps what it compiles for the programs this checkout
/// carries: `olo/zig/ID` in the account's cache (`$XDG_CACHE_HOME` when
/// it is absolute, else `~/.cache`). ID is a hash of the checkout and its
/// target folder, so it stays the same after the target folder is
/// removed, and no path or account name is in it. Without a home to put
/// it in, Zig keeps its own cache as before.
///
/// Zig's own cache (`~/.cache/zig`) is shared by everything that runs
/// Zig. Jato stores a build only when nothing outside the script that
/// changed a file there also examined it, so the apps that carry these
/// programs ran their scripts again on every build. Each checkout has a
/// folder of its own, since another worktree's C changes what was there
/// when this one's build was stored, and each program and machine one
/// below it (`zig_caches`), since the scripts of one build examine each
/// other's. Kept under the target folder or `OUT_DIR`, the caches still
/// missed: Jato checks what a build makes there.
pub fn zig_home(root: &Path, out: &Path) -> Option<PathBuf> {
    use std::os::unix::ffi::OsStrExt;
    println!("cargo:rerun-if-env-changed=XDG_CACHE_HOME");
    println!("cargo:rerun-if-env-changed=HOME");
    let absolute = |variable| std::env::var_os(variable).map(PathBuf::from).filter(|dir| dir.is_absolute());
    let cache = absolute("XDG_CACHE_HOME").or_else(|| absolute("HOME").map(|home| home.join(".cache")))?;
    // (OUT_DIR is under TARGET/PROFILE/build.)
    let profile = out.ancestors().find(|dir| dir.file_name().is_some_and(|name| name == "build")).and_then(Path::parent).unwrap_or(out);
    let target = profile.parent().unwrap_or(profile);
    let mut id = 0xcbf29ce484222325u64;
    for dir in [root, target] {
        let dir = dir.canonicalize().unwrap_or_else(|_| dir.to_owned());
        for byte in dir.as_os_str().as_bytes().iter().chain([&0]) {
            id = (id ^ u64::from(*byte)).wrapping_mul(0x100000001b3);
        }
    }
    Some(cache.join("olo/zig").join(format!("{id:016x}")))
}

/// Gives the Cargo that builds `package` for `zig_target` Zig caches of
/// its own under `home` (`zig_home`), made here if they aren't there.
pub fn zig_caches(cargo: &mut Command, home: Option<&Path>, package: &str, zig_target: &str) -> std::io::Result<()> {
    let Some(home) = home else { return Ok(()) };
    for (variable, name) in [("ZIG_GLOBAL_CACHE_DIR", "global"), ("ZIG_LOCAL_CACHE_DIR", "local")] {
        let dir = home.join(package).join(zig_target).join(name);
        std::fs::create_dir_all(&dir)?;
        cargo.env(variable, dir);
    }
    Ok(())
}
