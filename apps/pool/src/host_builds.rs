//! Token Manager's program for Rex hosts (`olo-pool-host`), as it is
//! carried (`build.rs`): one for each kind of host, and the name of the
//! build. Olo Rex Client puts it on a host and keeps it current there
//! (`apps/rex/src/pool.rs`); the Token Manager app itself has nothing to do
//! with hosts, and doesn't link them.

/// One build of the program: the machines it runs on, as `uname -m` says
/// them, and the program.
pub struct Build {
    pub machines: &'static [&'static str],
    pub bytes: &'static [u8],
}

/// The name of this build of the program (its bytes' hash, letters and
/// digits): what it is called on a host.
pub const ID: &str = env!("OLO_POOL_HOST_ID");

pub fn builds() -> Vec<Build> {
    vec![Build { machines: &["x86_64", "amd64"], bytes: include_bytes!(env!("OLO_POOL_HOST_X86_64")) }, Build { machines: &["aarch64", "arm64"], bytes: include_bytes!(env!("OLO_POOL_HOST_AARCH64")) }]
}

/// The program for a host whose `uname -m` says `machine`: none where
/// Olo has none for it, or was built without it (no zig: `build.rs`).
pub fn for_machine(machine: &str) -> Option<&'static [u8]> {
    builds().into_iter().find(|b| b.machines.contains(&machine.trim())).map(|b| b.bytes).filter(|b| !b.is_empty())
}
