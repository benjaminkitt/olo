//! Olo Agent Armada's daemon for hosts (`apps/armadad`) is carried in the
//! app that puts it there, built here for each kind of host, statically
//! (musl: it runs on any Linux of its machine, whatever is installed
//! there), whatever computer the app itself is built for. As Olo's helper
//! for hosts is (`crates/rex-link-carried`, whose way this follows).
//!
//! Cargo builds both machines' programs in parallel. Each has its own
//! target folder and uses the toolchain's linker.
//! `oa`, the same program by its command's name, is built with it for a
//! release to publish (`tools/release.sh`); a host has it as a link.
//!
//! The daemon's C (TLS's ciphers, SQLite) is compiled for the host's
//! machine by zig (`zig cc`, through a wrapper written here for each
//! target), and its terminal library is one built for that target
//! (`vendor/ghostty-vt/lib/*-linux-musl`, `tools/build-ghostty-vt.sh`).
//! Without zig the app sets a host up with its own build or the release's.
//! A failed build for either target stops the app's build.

use std::path::{Path, PathBuf};
use std::process::Command;

#[path = "../../tools/carried.rs"]
mod carried;

#[path = "src/inputs.rs"]
mod inputs;

/// The daemon's word of what it takes across an update, read by the daemon itself in the
/// build it hands over to: the same reading, of the daemon built here.
#[allow(dead_code)]
#[path = "../armada-proto/src/handover.rs"]
mod handover;

/// The hosts the daemon is built for: the target, and the name its build
/// is carried under (`src/lib.rs`).
const HOSTS: [(&str, &str); 2] = [("x86_64-unknown-linux-musl", "x86_64"), ("aarch64-unknown-linux-musl", "aarch64")];

fn main() {
    let out = PathBuf::from(std::env::var("OUT_DIR").unwrap());
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).ancestors().nth(2).unwrap().to_owned();
    for changed in inputs::WATCHED {
        println!("cargo:rerun-if-changed={}", root.join(changed).display());
    }
    println!("cargo:rerun-if-env-changed=OLO_ARMADAD_SKIP");
    println!("cargo:rerun-if-env-changed=OLO_RELEASE_VERSION");
    println!("cargo:rerun-if-env-changed=OLO_RELEASE_REPO");
    let target = carried::target_dir(&out, "armadad");
    // (`OLO_ARMADAD_SKIP`: built without the daemons, for a build that
    // only checks the app.)
    let skip = std::env::var_os("OLO_ARMADAD_SKIP").is_some();
    let zig = !skip && Command::new("zig").arg("version").output().is_ok_and(|o| o.status.success());
    if !zig && !skip {
        println!("cargo:warning=zig isn't installed (`dnf install zig`): Olo Agent Armada is built without its daemon for hosts, and sets a host up with this computer's own");
    }
    let zig_home = if zig { carried::zig_home(&root, &out) } else { None };
    // (Both at once, each in a folder of its own: one waits on nothing
    // of the other's.)
    let builds = std::thread::scope(|scope| {
        let (root, target, zig_home) = (&root, &target, zig_home.as_deref());
        let workers = HOSTS.map(|(triple, _)| scope.spawn(move || if zig { build(root, &target.join(triple), triple, zig_home) } else { Vec::new() }));
        workers.map(|worker| worker.join().unwrap())
    });
    let mut id = 0xcbf29ce484222325u64;
    for ((triple, name), bytes) in HOSTS.iter().zip(builds) {
        let daemon = target.join(triple).join(triple).join("release/olo-armadad");
        // (Built without its word, stripped of it or its section gone at the link, a host's
        // daemon updated to this one would never be handed the people's socket, and one
        // updated from it, if the word were read elsewhere, would be handed it by mistake:
        // no app carries one.)
        if !bytes.is_empty() && !std::fs::File::open(&daemon).is_ok_and(|file| handover::takes_peoples_socket(&file)) {
            panic!("the daemon built for {name} hosts ({}) doesn't say it takes the people's socket: its section {} isn't in it whole", daemon.display(), handover::SECTION);
        }
        for byte in &bytes {
            id = (id ^ u64::from(*byte)).wrapping_mul(0x100000001b3);
        }
        let carried = out.join(format!("olo-armadad-{name}"));
        carried::publish(&carried, "OLO_ARMADAD", name, &bytes);
    }
    // The build's name: the same for the same daemons.
    println!("cargo:rustc-env=OLO_ARMADAD_ID={id:016x}");
}

/// `zig_home`: where Zig keeps its caches (`carried::zig_home`).
fn build(root: &Path, target: &Path, triple: &str, zig_home: Option<&Path>) -> Vec<u8> {
    let mut cargo = Command::new(std::env::var("CARGO").unwrap_or_else(|_| "cargo".into()));
    cargo.current_dir(root).args(["build", "--release", "--locked", "-p", "olo-armadad", "--bin", "olo-armadad", "--bin", "oa", "--target", triple, "--target-dir"]).arg(target);
    carried::configure(&mut cargo, root, "olo-armadad", triple, zig_home, Some(target));
    cargo
        .env("CARGO_RESOLVER_FEATURE_UNIFICATION", "selected")
        // (With no debug info, its symbol table kept: a crash report on a
        // host names each frame's function, as a release's programs' do
        // (tools/release.sh). The line tables would be 80 MB more a file
        // to send to a host, the symbols are 6.5 to 8.4 (2026-12-10). It
        // unwinds, as this computer's own does: what watches the agents
        // outlives a panic in one look at them.)
        .env("CARGO_PROFILE_RELEASE_DEBUG", "0")
        .env("CARGO_PROFILE_RELEASE_STRIP", "debuginfo");
    carried::build(&mut cargo, "olo-armadad", triple, &target.join(triple).join("release/olo-armadad"))
}
