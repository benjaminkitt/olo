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

/// Even a release candidate built in the dev profile must carry the same
/// optimized programs as a release.
pub fn in_development() -> bool {
    std::env::var("PROFILE").as_deref() != Ok("release") && std::env::var_os("OLO_RELEASE_TAG").is_none() && std::env::var_os("OLO_CARRY_OPTIMIZED").is_none()
}

fn target_root(out: &Path) -> &Path {
    // Cargo puts OUT_DIR under TARGET/PROFILE/build.
    let profile = out.ancestors().find(|dir| dir.file_name().is_some_and(|name| name == "build")).and_then(Path::parent).unwrap_or(out);
    profile.parent().unwrap_or(profile)
}

pub struct Target {
    path: PathBuf,
    scratch: bool,
}

impl std::ops::Deref for Target {
    type Target = Path;
    fn deref(&self) -> &Self::Target {
        &self.path
    }
}

impl Drop for Target {
    fn drop(&mut self) {
        if self.scratch
            && let Err(error) = std::fs::remove_dir_all(&self.path)
        {
            println!("cargo:warning=could not remove the helper build directory: {error}");
        }
    }
}

// Jato retains the incremental state for nested Cargo builds.
// Leave only the published executables in the build script output.
fn scratch(out: &Path) -> Option<PathBuf> {
    (in_development() && out.ancestors().any(|p| p.ends_with("jato-dev/build"))).then(|| out.join("helper-work"))
}

/// Both nested builds use --release. Keep development builds from
/// overwriting the optimized binaries that tools/release.sh packages.
pub fn target_dir(out: &Path, name: &str) -> Target {
    println!("cargo:rerun-if-env-changed=OLO_RELEASE_TAG");
    println!("cargo:rerun-if-env-changed=OLO_CARRY_OPTIMIZED");
    if let Some(path) = scratch(out) {
        // Remove only a directory created by this invocation.
        std::fs::create_dir(&path).unwrap_or_else(|e| panic!("couldn't prepare {}: {e}", path.display()));
        return Target { path, scratch: true };
    }
    let root = target_root(out);
    let path = if in_development() { root.join(format!("{name}-dev")) } else { root.join(name) };
    Target { path, scratch: false }
}

/// Build the host program with its own flags, independent of the desktop
/// app's feature set, OUT_DIR and target. Only Rex can build without Zig.
pub fn configure(cargo: &mut Command, root: &Path, package: &str, triple: &str, zig_home: Option<&Path>, local: Option<&Path>) {
    // Jato sets both Cargo directories. Even with --target-dir, an
    // inherited build directory makes every nested Cargo wait on the
    // same release/.cargo-build-lock. Let each use its own target.
    for name in
        ["CARGO_TARGET_DIR", "CARGO_BUILD_TARGET_DIR", "CARGO_BUILD_BUILD_DIR", "CARGO_BUILD_TARGET", "RUSTFLAGS", "CC", "CFLAGS", "AR", "RUSTC_WORKSPACE_WRAPPER", "CLIPPY_ARGS", "CLIPPY_CONF_DIR"]
    {
        cargo.env_remove(name);
    }
    for (name, _) in std::env::vars_os() {
        if name.to_str().is_some_and(|s| s.starts_with("CARGO_PROFILE_") || s.starts_with("CARGO_CFG_") || s.starts_with("CARGO_FEATURE_")) {
            cargo.env_remove(name);
        }
    }
    let dev = in_development();
    let mut flags = vec!["-Clinker=rust-lld".to_owned()];
    if dev {
        // Cargo runs rustc from the workspace root. Keep the checkout
        // out of both the host program and the flags that key the cache.
        flags.push("-Zremap-cwd-prefix=/olo".to_owned());
        cargo
            .args(["--config", "profile.release.package.\"*\".opt-level=3"])
            .env("CARGO_PROFILE_RELEASE_OPT_LEVEL", "1")
            .env("CARGO_PROFILE_RELEASE_INCREMENTAL", "true")
            .env("CARGO_PROFILE_RELEASE_LTO", "off")
            .env_remove("OUT_DIR");
    } else {
        flags.push(format!("--remap-path-prefix={}=/olo", root.display()));
    }
    for (var, named) in [("HOME", "/home"), ("CARGO_HOME", "/cargo"), ("RUSTUP_HOME", "/rustup")] {
        if let Some(dir) = std::env::var_os(var).filter(|dir| !dir.is_empty()) {
            flags.push(format!("--remap-path-prefix={}={named}", Path::new(&dir).display()));
        }
    }
    cargo.env("CARGO_ENCODED_RUSTFLAGS", flags.join("\x1f"));

    let Some(local) = local else { return };
    let machine = triple.replace("-unknown", "");
    let shared = zig_home.and_then(Path::parent).filter(|_| dev).map(|zig| zig.join("wrappers").join(package));
    let (cc, ar) = wrappers(shared.as_deref().unwrap_or(local), &machine, dev).unwrap_or_else(|e| panic!("couldn't prepare Zig for {package} on {triple}: {e}"));
    zig_caches(cargo, zig_home, package, &machine).unwrap_or_else(|e| panic!("couldn't prepare Zig for {package} on {triple}: {e}"));
    let under = triple.replace('-', "_");
    cargo.env(format!("CC_{under}"), cc).env(format!("AR_{under}"), ar);
    let cflags = format!("CFLAGS_{under}");
    if dev {
        // cc-rs records CFLAGS in Cargo's fingerprint. Expand the path
        // in the wrapper so the fingerprint survives a checkout change.
        cargo.env_remove(cflags).env("OLO_CARRIED_ROOT", root);
    } else {
        cargo.env(cflags, format!("-ffile-prefix-map={}=/olo", root.display()));
    }
}

/// Keep a separate pair of wrappers per package. Sharing a path between
/// packages makes one build script read a file the other has written.
fn wrappers(dir: &Path, zig_target: &str, dev: bool) -> std::io::Result<(PathBuf, PathBuf)> {
    use std::os::unix::fs::PermissionsExt;
    let remap = if dev { " \"-ffile-prefix-map=$OLO_CARRIED_ROOT=/olo\"" } else { "" };
    let script =
        format!("#!/bin/sh\nfor a in \"$@\"; do shift; case \"$a\" in --target=*) ;; *) set -- \"$@\" \"$a\";; esac; done\nexec zig cc -target {zig_target} -fno-sanitize=undefined{remap} \"$@\"\n");
    let archive = "#!/bin/sh\nexec zig ar \"$@\"\n";
    let mut dir = dir.to_path_buf();
    if dev {
        // A checkout with a different wrapper must never replace a
        // script another checkout is running.
        use std::hash::{DefaultHasher, Hasher};
        let mut id = DefaultHasher::new();
        id.write(script.as_bytes());
        id.write(archive.as_bytes());
        dir.push(format!("{:016x}", id.finish()));
    }
    let (cc, ar) = (dir.join(format!("zcc-{zig_target}")), dir.join(format!("zar-{zig_target}")));
    std::fs::create_dir_all(dir)?;
    for (file, text) in [(&cc, script.as_str()), (&ar, archive)] {
        if std::fs::read_to_string(file).is_ok_and(|there| there == text) {
            continue;
        }
        let new = file.with_extension(format!("{}.new", std::process::id()));
        std::fs::write(&new, text)?;
        std::fs::set_permissions(&new, std::fs::Permissions::from_mode(0o755))?;
        std::fs::rename(&new, file)?;
    }
    Ok((cc, ar))
}

/// Cargo may have the script's stdout and fingerprint after a partial
/// restore. Ask it to run the script again if the file it names is gone.
pub fn publish(path: &Path, variable: &str, arch: &str, bytes: &[u8]) {
    // Cargo compares a watched file with the start of the build script.
    // Keep these copies in publication order for rex-carried-check, but
    // date them a day earlier so writing one won't trigger a rebuild.
    // Reading Cargo's own start stamp would make Jato depend on a file
    // that disappears with the temporary build directory.
    let stamp = std::time::SystemTime::now() - std::time::Duration::from_secs(24 * 60 * 60);
    std::fs::File::create(path)
        .and_then(|mut file| {
            file.write_all(bytes)?;
            file.set_modified(stamp)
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
/// Managed development builds use a private directory for Cargo and
/// Zig so Jato can restore the two helpers without their intermediates.
pub fn zig_home(root: &Path, out: &Path) -> Option<PathBuf> {
    use std::os::unix::ffi::OsStrExt;
    if let Some(path) = scratch(out) {
        return Some(path.join("zig"));
    }
    println!("cargo:rerun-if-env-changed=XDG_CACHE_HOME");
    println!("cargo:rerun-if-env-changed=HOME");
    let absolute = |variable| std::env::var_os(variable).map(PathBuf::from).filter(|dir| dir.is_absolute());
    let cache = absolute("XDG_CACHE_HOME").or_else(|| absolute("HOME").map(|home| home.join(".cache")))?;
    let mut id = 0xcbf29ce484222325u64;
    for dir in [root, target_root(out)] {
        let dir = dir.canonicalize().unwrap_or_else(|_| dir.to_owned());
        for byte in dir.as_os_str().as_bytes().iter().chain([&0]) {
            id = (id ^ u64::from(*byte)).wrapping_mul(0x100000001b3);
        }
    }
    Some(cache.join("olo/zig").join(format!("{id:016x}")))
}

/// Gives the Cargo that builds `package` for `zig_target` Zig caches of
/// its own under `home` (`zig_home`), made here if they aren't there.
fn zig_caches(cargo: &mut Command, home: Option<&Path>, package: &str, zig_target: &str) -> std::io::Result<()> {
    let Some(home) = home else { return Ok(()) };
    for (variable, name) in [("ZIG_GLOBAL_CACHE_DIR", "global"), ("ZIG_LOCAL_CACHE_DIR", "local")] {
        let dir = home.join(package).join(zig_target).join(name);
        std::fs::create_dir_all(&dir)?;
        cargo.env(variable, dir);
    }
    Ok(())
}
