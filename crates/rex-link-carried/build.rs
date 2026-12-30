//! Olo's helper on a host (`crates/rex-link`) is carried in the apps
//! that put it there (Olo Rex Client; Olo Agent Armada, for a host's
//! Agent Screens) and put on the hosts by them (HACKING, Rex, "A helper on the host"):
//! built here for each kind of host, statically (musl: it runs on any
//! Linux of its machine, whatever is installed there), whatever computer
//! the app itself is built for.
//!
//! Cargo builds the helper with the toolchain's linker for the targets
//! in `rust-toolchain.toml`. A failed build stops the app's build.
//!
//! The helper's own link over UDP (its `quic` feature) brings TLS,
//! whose ciphers are C, and keeping files in step (`sync`) brings zstd,
//! C too: compiled for the host's machine by zig (`zig cc`, through a
//! wrapper written here for each target). Where zig isn't installed the
//! helper is built without either (no C in it, as before), and says so
//! here.

use std::path::{Path, PathBuf};
use std::process::Command;

#[path = "../../tools/carried.rs"]
mod carried;

/// The hosts the helper is built for: the target, and the name its
/// build is carried under (`src/link.rs`).
const HOSTS: [(&str, &str); 2] = [("x86_64-unknown-linux-musl", "x86_64"), ("aarch64-unknown-linux-musl", "aarch64")];

fn main() {
    let out = PathBuf::from(std::env::var("OUT_DIR").unwrap());
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).ancestors().nth(2).unwrap().to_owned();
    // (The helper's own code, the engine's, and russh's (vendored, the
    // helper's own SSH connection when it moves an account).)
    for changed in [
        "crates/rex-link/src",
        "crates/rex-link/Cargo.toml",
        "crates/secret-vault/src",
        "crates/secret-vault/Cargo.toml",
        "crates/pqc/src",
        "crates/pqc/Cargo.toml",
        "crates/net/src",
        "crates/net/Cargo.toml",
        "crates/agent-screen/src",
        "crates/agent-screen/Cargo.toml",
        "crates/agent-context/src",
        "crates/agent-context/Cargo.toml",
        "crates/release/src",
        "crates/release/Cargo.toml",
        // (What the helper reads recordings with, for a host's screens:
        // a fix there alone left the helper inside Rex as it was. A
        // code review, 2026-11-27.)
        "crates/screen-codec/src",
        "crates/screen-codec/Cargo.toml",
        "crates/screen-runtime/src",
        "crates/screen-runtime/Cargo.toml",
        "crates/files/src",
        "crates/files/Cargo.toml",
        "crates/rex-sync/src",
        "crates/rex-sync/Cargo.toml",
        "vendor/russh/src",
        "vendor/russh/Cargo.toml",
        "Cargo.lock",
        "rust-toolchain.toml",
    ] {
        println!("cargo:rerun-if-changed={}", root.join(changed).display());
    }
    println!("cargo:rerun-if-env-changed=OLO_REX_LINK_SKIP");
    println!("cargo:rerun-if-env-changed=OLO_RELEASE_VERSION");
    let target = carried::target_dir(&out, "rex-link");
    let skip = std::env::var_os("OLO_REX_LINK_SKIP").is_some();
    let zig = !skip && Command::new("zig").arg("version").output().is_ok_and(|o| o.status.success());
    if !zig && !skip {
        println!("cargo:warning=zig isn't installed (`dnf install zig`): Olo's helper for hosts is built without its link over UDP");
    }
    let zig_home = if zig { carried::zig_home(&root, &out) } else { None };
    let mut id = 0xcbf29ce484222325u64;
    for (triple, name) in HOSTS {
        let carried = out.join(format!("olo-rex-link-{name}"));
        // (`OLO_REX_LINK_SKIP`: built without the helpers, for a build
        // that only checks the app.)
        let bytes = if skip { Vec::new() } else { build(&root, &target, triple, zig, zig_home.as_deref()) };
        for byte in &bytes {
            id = (id ^ u64::from(*byte)).wrapping_mul(0x100000001b3);
        }
        carried::publish(&carried, "OLO_REX_LINK", name, &bytes);
    }
    // The build's name: what the app looks for on a host is exactly
    // what it carries.
    println!("cargo:rustc-env=OLO_REX_LINK_ID={id:016x}");
    println!("cargo:rustc-env=OLO_REX_LINK_SYNC={}", u8::from(zig));
}

/// `zig_home`: where Zig keeps its caches (`carried::zig_home`).
fn build(root: &Path, target: &Path, triple: &str, quic: bool, zig_home: Option<&Path>) -> Vec<u8> {
    let mut cargo = Command::new(std::env::var("CARGO").unwrap_or_else(|_| "cargo".into()));
    cargo.current_dir(root).args(["build", "--release", "--locked", "-p", "olo-rex-link", "--bin", "olo-rex-link", "--target", triple, "--target-dir"]).arg(target);
    // (And keeping files in step, `sync`: its engine's zstd is C too; and
    // moving an account, `move`: the engine, and russh's ciphers, C as
    // the link's are.)
    // (The agents service, `agents`, is in every build: all Rust, it
    // needs no C compiler for the host's machine. `move` has it.)
    cargo.args(["--features", if quic { "quic,sync,move,screens" } else { "agents" }]);
    carried::configure(&mut cargo, root, "olo-rex-link", triple, zig_home, quic.then_some(target));
    cargo.env("CARGO_RESOLVER_FEATURE_UNIFICATION", "selected").env("CARGO_PROFILE_RELEASE_DEBUG", "0").env("CARGO_PROFILE_RELEASE_STRIP", "symbols").env("CARGO_PROFILE_RELEASE_PANIC", "abort");
    if !carried::in_development() {
        cargo.env("CARGO_PROFILE_RELEASE_LTO", "fat").env("CARGO_PROFILE_RELEASE_CODEGEN_UNITS", "1");
    }
    carried::build(&mut cargo, "olo-rex-link", triple, &target.join(triple).join("release/olo-rex-link"))
}
