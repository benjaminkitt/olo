//! Static musl builds of `olo-diskbackup-host` (`x86_64` and `aarch64`)
//! carried in Olo Rex Client and deployed directly to Rex hosts so each host
//! backs up straight to cloud storage without routing through the desktop.

use std::path::{Path, PathBuf};
use std::process::Command;

#[path = "../../tools/carried.rs"]
mod carried;

const HOSTS: [(&str, &str); 2] = [("x86_64-unknown-linux-musl", "x86_64"), ("aarch64-unknown-linux-musl", "aarch64")];

fn main() {
    let out = PathBuf::from(std::env::var("OUT_DIR").unwrap());
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).ancestors().nth(2).unwrap().to_owned();
    for changed in [
        "crates/diskbackup/src",
        "crates/diskbackup/Cargo.toml",
        "crates/files/src",
        "crates/files/Cargo.toml",
        "crates/google/src",
        "crates/google/Cargo.toml",
        "crates/pqc/src",
        "crates/pqc/Cargo.toml",
        "crates/net/src",
        "crates/sync/src",
        "crates/protocol/src",
        "crates/xdg/src",
        "Cargo.lock",
        "rust-toolchain.toml",
    ] {
        println!("cargo:rerun-if-changed={}", root.join(changed).display());
    }
    println!("cargo:rerun-if-env-changed=OLO_DISKBACKUP_HOST_SKIP");
    let target = carried::target_dir(&out, "diskbackup-host");
    let skip = std::env::var_os("OLO_DISKBACKUP_HOST_SKIP").is_some();
    let zig = !skip && Command::new("zig").arg("version").output().is_ok_and(|o| o.status.success());
    if !zig && !skip {
        println!("cargo:warning=zig isn't installed (`dnf install zig`): Olo Rex Client is built without DiskBackup's program for Rex hosts");
    }
    let zig_home = if zig { carried::zig_home(&root, &out) } else { None };
    let mut id = 0xcbf29ce484222325u64;
    for (triple, name) in HOSTS {
        let carried = out.join(format!("olo-diskbackup-host-{name}"));
        let bytes = if zig { build(&root, &target, &out, triple, zig_home.as_deref()) } else { Vec::new() };
        for byte in &bytes {
            id = (id ^ u64::from(*byte)).wrapping_mul(0x100000001b3);
        }
        carried::publish(&carried, "OLO_DISKBACKUP_HOST", name, &bytes);
    }
    println!("cargo:rustc-env=OLO_DISKBACKUP_HOST_ID={id:016x}");
}

/// `zig_home`: where Zig keeps its caches (`carried::zig_home`).
fn build(root: &Path, target: &Path, out: &Path, triple: &str, zig_home: Option<&Path>) -> Vec<u8> {
    let mut cargo = Command::new(std::env::var("CARGO").unwrap_or_else(|_| "cargo".into()));
    cargo
        .current_dir(root)
        .args(["build", "--release", "--locked", "-p", "olo-diskbackup", "--no-default-features", "--features", "host-bin", "--bin", "olo-diskbackup-host", "--target", triple, "--target-dir"])
        .arg(target);
    carried::configure(&mut cargo, root, "olo-diskbackup", triple, zig_home, Some(out));
    cargo.env("CARGO_RESOLVER_FEATURE_UNIFICATION", "selected").env("CARGO_PROFILE_RELEASE_DEBUG", "0").env("CARGO_PROFILE_RELEASE_STRIP", "symbols");
    carried::build(&mut cargo, "olo-diskbackup", triple, &target.join(triple).join("release/olo-diskbackup-host"))
}
