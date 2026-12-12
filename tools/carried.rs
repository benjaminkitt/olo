//! The programs Olo builds for Rex hosts. Only an explicit skip or a
//! development build without Zig can leave an empty file in OUT_DIR.

use std::io::Write;
use std::path::Path;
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
