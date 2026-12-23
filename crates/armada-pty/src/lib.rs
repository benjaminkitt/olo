//! Native Linux persistent PTY multiplexer for `olo-armadad`.
//!
//! Every PTY runs an in-process `olo_rex_vt::GhosttyTerminal` fed directly from
//! the PTY master fd — giving lossless `GHOSTSNP` snapshots on client attach,
//! strictly ordered keystroke delivery (never shuffled on slow links),
//! zero-polling text extraction for agent state classification, `/proc`
//! process-tree CPU/RAM telemetry, an init for each run that keeps every process of it
//! below itself and ends them with it ([`init`], [`tree`]), and `SIGURG` hot-upgrade FD
//! handoff so daemon upgrades never kill running agents. (No sandbox: an agent can do
//! whatever the host account can.)

pub mod init;
pub mod job;
pub mod proc_stats;
pub mod pty;
pub mod session;
pub mod tree;

pub use init::{SuperviseAnswer, SuperviseAsk};
pub use proc_stats::{ProcSnapshot, ProcTable};
pub use job::{JobHandoff, JobTerm};
pub use pty::{HandedEnd, HandoffEntry, Inherit, PtyError, PtySpawnConfig, SpawnedPty, ended_unwaited, open_folder, set_cloexec};
pub use session::{CopySlot, InputScreen, InputScreenStamp, PromptWrite, PtyEvent, PtyManager, PtySession, SNAPSHOT_WAIT, ScreenLook, Snapshot};

#[cfg(test)]
#[path = "../../armada-proto/tests/starts/read.rs"]
mod starts_read;

#[cfg(test)]
mod tests {
    /// Every program the daemon starts is made by `fds::command`, which closes in the child
    /// what the daemon has open (its doc says why), read in this crate's own sources: a
    /// program started otherwise fails here, not as a terminal held open or the people's
    /// socket kept by a job after an update.
    /// (Those here: an agent's run, forked by `SpawnedPty::spawn` with the same close in its
    /// child; and its init's, a process of the run's started with nothing of the daemon's.)
    #[test]
    fn every_program_the_daemon_starts_is_made_by_fds_command() {
        let found = crate::starts_read::starts_otherwise(std::path::Path::new(env!("CARGO_MANIFEST_DIR")));
        assert_eq!(found, [
            "src/init.rs: let supervisor = unsafe { libc::fork() };",
            "src/init.rs: let workload = unsafe { libc::fork() };",
            "src/init.rs: unsafe { libc::execvp(ptrs[0], ptrs.as_ptr()) };",
            "src/init.rs: let mut cmd = Command::new(program);",
            "src/init.rs: let mut cmd = Command::new(program);",
            "src/pty.rs: let pid = unsafe { libc::fork() };",
            "src/pty.rs: libc::execvpe(c_program.as_ptr(), c_argv_ptrs.as_ptr(), c_env_ptrs.as_ptr());",
        ], "a program started other than by `olo_armada_proto::fds::command`");
    }
}
