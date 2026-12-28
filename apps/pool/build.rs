//! Token Manager's program for Rex hosts (`olo-pool-host`,
//! `crates/pool/src/bin`) is carried in the app and put on the hosts by
//! it (HACKING, Token Manager, "A pool of its own on a Rex host"): built
//! here for each kind of host, statically (musl: it runs on any Linux
//! of its machine), whatever computer the app itself is built for.
//!
//! Cargo builds the program for each host without the crate's `desktop`
//! feature. Zig compiles the C in aws-lc and zstd for each target
//! through a `zig cc` wrapper. The Rust toolchain supplies the linker.
//! Without Zig, the app leaves out the host programs.
//! A failed build for either target stops the app's build.

use std::path::{Path, PathBuf};
use std::process::Command;

#[path = "../../tools/carried.rs"]
mod carried;

/// The hosts it is built for: the target and the
/// name its build is carried under (`src/host_builds.rs`).
const HOSTS: [(&str, &str); 2] = [("x86_64-unknown-linux-musl", "x86_64"), ("aarch64-unknown-linux-musl", "aarch64")];

fn main() {
    let out = PathBuf::from(std::env::var("OUT_DIR").unwrap());
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).ancestors().nth(2).unwrap().to_owned();
    // (The program is the pool's crate and what it stands on.)
    for changed in [
        "crates/pool/src",
        "crates/pool/Cargo.toml",
        "crates/pty/src",
        "crates/pty/Cargo.toml",
        "crates/pqc/src",
        "crates/pqc/Cargo.toml",
        "crates/xdg/src",
        "crates/net/src",
        "crates/sync/src",
        "crates/protocol/src",
        "crates/app/src",
        "Cargo.lock",
        "rust-toolchain.toml",
    ] {
        println!("cargo:rerun-if-changed={}", root.join(changed).display());
    }
    println!("cargo:rerun-if-env-changed=OLO_POOL_HOST_SKIP");
    println!("cargo:rerun-if-env-changed=OLO_RELEASE_VERSION");
    let target = carried::target_dir(&out, "pool-host");
    let zig = std::env::var_os("OLO_POOL_HOST_SKIP").is_none() && Command::new("zig").arg("version").output().is_ok_and(|o| o.status.success());
    if !zig && std::env::var_os("OLO_POOL_HOST_SKIP").is_none() {
        println!("cargo:warning=zig isn't installed (`dnf install zig`): Token Manager is built without its program for Rex hosts");
    }
    let zig_home = if zig { carried::zig_home(&root, &out) } else { None };
    let mut id = 0xcbf29ce484222325u64;
    for (triple, name) in HOSTS {
        let carried = out.join(format!("olo-pool-host-{name}"));
        let bytes = if zig { build(&root, &target, &out, triple, zig_home.as_deref()) } else { Vec::new() };
        for byte in &bytes {
            id = (id ^ u64::from(*byte)).wrapping_mul(0x100000001b3);
        }
        carried::publish(&carried, "OLO_POOL_HOST", name, &bytes);
    }
    println!("cargo:rustc-env=OLO_POOL_HOST_ID={id:016x}");
}

/// `zig_home`: where Zig keeps its caches (`carried::zig_home`).
fn build(root: &Path, target: &Path, out: &Path, triple: &str, zig_home: Option<&Path>) -> Vec<u8> {
    let mut cargo = Command::new(std::env::var("CARGO").unwrap_or_else(|_| "cargo".into()));
    cargo.current_dir(root).args(["build", "--release", "--locked", "-p", "olo-token-pool", "--no-default-features", "--bin", "olo-pool-host", "--target", triple, "--target-dir"]).arg(target);
    carried::configure(&mut cargo, root, "olo-token-pool", triple, zig_home, Some(out));
    cargo.env("CARGO_RESOLVER_FEATURE_UNIFICATION", "selected").env("CARGO_PROFILE_RELEASE_DEBUG", "0").env("CARGO_PROFILE_RELEASE_STRIP", "symbols");
    carried::build(&mut cargo, "olo-token-pool", triple, &target.join(triple).join("release/olo-pool-host"))
}
