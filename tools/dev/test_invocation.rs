//! A test may change process-wide state only in the copy it started
//! for itself. A marker inherited by a later test run is insufficient.

use std::process::Command;

pub struct Invocation<'a> {
    pub marker: &'a str,
    pub test: &'a str,
    pub args: &'a [&'a str],
}

impl Invocation<'_> {
    fn value(&self, pid: u32) -> String {
        format!("{pid}/{}", self.test)
    }

    pub fn is_child(&self) -> bool {
        std::env::var(self.marker).is_ok_and(|value| value == self.value(std::os::unix::process::parent_id())) && std::env::args_os().skip(1).eq(self.args.iter().copied())
    }

    /// Call after setting up the child's environment, including any env_clear.
    pub fn prepare<'a>(&self, command: &'a mut Command) -> &'a mut Command {
        assert!(command.get_args().next().is_none(), "{} already has test arguments", self.test);
        command.args(self.args).env(self.marker, self.value(std::process::id()))
    }
}
