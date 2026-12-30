//! Which program a process is, by the name a person knows it by: what
//! the Background list of Preferences ▸ Performance holds, and what
//! Activity Monitor's **Background** adds to it. The supervisor and
//! Activity Monitor both ask here, so what one adds the other finds.
//!
//! The kernel's own name for a process isn't enough. It is cut at 15
//! bytes (`tracker-miner-fs-3` is `tracker-miner-f`), a script started
//! through `env` has its interpreter's (`python3`), a Node.js program is
//! `MainThread`, and npm gives itself the command it was asked for (`npm
//! run dev`). So a process has a [`Program`]: the script an interpreter
//! runs, else the file it was started from, else the kernel's name.

use std::{io, path::Path};

use serde::{Deserialize, Serialize};

/// A process's program ([`Program::read`]).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Program {
    /// What it is called: `cargo`, `train.py`, `npm`.
    pub name: String,
    /// The kernel's name for it (`/proc/PID/comm`).
    pub comm: String,
    /// The interpreter that runs it, as it was started (`python3`), or
    /// that it is.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub interpreter: Option<String>,
    /// An interpreter or a shell with no script: one a person types in,
    /// or one given its code on its command line. Everything started from
    /// a terminal comes from one.
    #[serde(default)]
    pub bare: bool,
    /// It is there to start an ordinary app (`flatpak run`).
    #[serde(default)]
    pub starts_an_app: bool,
}

/// A program that runs scripts: its name (a version may follow), and what
/// its options say. An option not listed stands alone.
struct Interpreter {
    name: &'static str,
    /// Letters whose argument is code, so that there is no script.
    code: &'static str,
    /// Letters with an argument of another kind.
    value: &'static str,
    /// The letter whose argument is a module's name.
    module: Option<char>,
    long_code: &'static [&'static str],
    long_value: &'static [&'static str],
}

const fn shell(name: &'static str) -> Interpreter {
    Interpreter { name, code: "cs", value: "oO", module: None, long_code: &["--command", "--commands"], long_value: &["--rcfile", "--init-file", "--init-command"] }
}

const INTERPRETERS: &[Interpreter] = &[
    Interpreter { name: "python", code: "c", value: "WX", module: Some('m'), long_code: &[], long_value: &["--check-hash-based-pycs"] },
    Interpreter { name: "pypy", code: "c", value: "WX", module: Some('m'), long_code: &[], long_value: &[] },
    Interpreter {
        name: "node",
        code: "ep",
        value: "rC",
        module: None,
        long_code: &["--eval", "--print"],
        long_value: &["--require", "--import", "--loader", "--experimental-loader", "--conditions", "--title", "--env-file", "--max-old-space-size", "--stack-size"],
    },
    Interpreter { name: "nodejs", code: "ep", value: "rC", module: None, long_code: &["--eval", "--print"], long_value: &["--require", "--import"] },
    Interpreter { name: "perl", code: "eE", value: "I", module: None, long_code: &[], long_value: &[] },
    Interpreter { name: "ruby", code: "e", value: "IrC", module: None, long_code: &[], long_value: &[] },
    Interpreter { name: "php", code: "r", value: "dcz", module: None, long_code: &["--run"], long_value: &["--define", "--php-ini"] },
    Interpreter { name: "lua", code: "e", value: "l", module: None, long_code: &[], long_value: &[] },
    shell("bash"),
    shell("sh"),
    shell("dash"),
    shell("ash"),
    shell("zsh"),
    shell("ksh"),
    shell("mksh"),
    shell("fish"),
    shell("brush"),
    shell("nu"),
    shell("tcsh"),
    shell("csh"),
];

/// The interpreter a program named `name` is, a version after its name or
/// not (`python3.14`, `node-24`).
fn interpreter(name: &str) -> Option<&'static Interpreter> {
    INTERPRETERS.iter().find(|i| {
        name.strip_prefix(i.name).is_some_and(|rest| {
            let version = rest.strip_prefix('-').unwrap_or(rest);
            rest.is_empty() || version.starts_with(|c: char| c.is_ascii_digit())
        })
    })
}

/// What an interpreter given `args` (after its own name) runs: a script's
/// or a module's name; None where it is given code, or nothing.
fn script(i: &Interpreter, args: &[String]) -> Option<String> {
    let file = |path: &str| Path::new(path).file_name().map(|n| n.to_string_lossy().into_owned());
    let mut args = args.iter();
    while let Some(arg) = args.next() {
        if arg == "--" {
            return file(args.next()?);
        }
        if let Some(long) = arg.strip_prefix("--") {
            let (key, joined) = long.split_once('=').map_or((arg.as_str(), false), |(k, _)| (&arg[..k.len() + 2], true));
            if i.long_code.contains(&key) {
                return None;
            }
            if i.long_value.contains(&key) && !joined {
                args.next();
            }
            continue;
        }
        let Some(letters) = arg.strip_prefix('-').or_else(|| arg.strip_prefix('+')) else { return file(arg) };
        if letters.is_empty() {
            // (Its script from its input.)
            return None;
        }
        for (at, letter) in letters.char_indices() {
            if i.code.contains(letter) {
                return None;
            }
            let rest = &letters[at + letter.len_utf8()..];
            if i.module == Some(letter) {
                return if rest.is_empty() { args.next().cloned() } else { Some(rest.to_owned()) };
            }
            if i.value.contains(letter) {
                if rest.is_empty() {
                    args.next();
                }
                break;
            }
        }
    }
    None
}

impl Program {
    /// From the kernel's name for a process, the file it runs and its
    /// arguments.
    pub fn new(comm: &str, exe: Option<&Path>, args: &[String]) -> Program {
        let file = |path: &str| Path::new(path).file_name().map_or_else(|| path.to_owned(), |n| n.to_string_lossy().into_owned());
        let exe = exe.map(|e| file(&e.to_string_lossy()).trim_end_matches(" (deleted)").to_owned()).filter(|n| !n.is_empty());
        // (A login shell's first argument is its name after a hyphen.)
        let started_as = args.first().map(|a| file(a.trim_start_matches('-'))).unwrap_or_default();
        let comm = comm.trim_end_matches('\n').to_owned();
        let mut program = Program { comm, ..Default::default() };
        // What runs the file: told by the file itself, else (another
        // person's, which can't be read) by what it was started as.
        let runs = match &exe {
            Some(exe) => interpreter(exe),
            None => interpreter(&started_as).or_else(|| interpreter(&program.comm)),
        };
        if let Some(i) = runs {
            // One that has named itself has written over its arguments:
            // "npm run dev", "gunicorn: master". The first word is it.
            let named = args.first().filter(|_| interpreter(&started_as).is_none());
            let itself = if interpreter(&started_as).is_some() { started_as } else { exe.unwrap_or_else(|| program.comm.clone()) };
            let name = match named {
                Some(title) => title.split_whitespace().next().map(|word| file(word.trim_end_matches(':'))),
                None => script(i, args.get(1..).unwrap_or_default()),
            };
            program.bare = name.is_none();
            program.name = name.unwrap_or_else(|| itself.clone());
            program.interpreter = Some(itself);
            return program;
        }
        // The name it was started by is the kernel's, whole: a link's
        // (`ld.mold` to mold, a tool of many names).
        let whole = !program.comm.is_empty() && (started_as == program.comm || program.comm.len() >= 15 && started_as.starts_with(&program.comm));
        program.name = if whole { started_as } else { exe.unwrap_or_else(|| program.comm.clone()) };
        program.starts_an_app = program.name == "flatpak" && args.iter().skip(1).find(|a| !a.starts_with('-')).is_some_and(|a| a == "run");
        program
    }

    /// Process `pid`'s, read from `/proc`. (Its arguments are in its own
    /// memory, and a process busy mapping memory can hold the read of
    /// them up: they are read only where its file's name doesn't say it
    /// all, and this isn't for a window's thread.)
    pub fn read(pid: i32) -> Option<Program> {
        let at = Path::new("/proc").join(pid.to_string());
        let comm = std::fs::read_to_string(at.join("comm")).ok()?;
        let exe = std::fs::read_link(at.join("exe")).ok();
        let by_its_file = exe.as_deref().and_then(Path::file_name).is_some_and(|f| {
            let file = f.to_string_lossy();
            file == comm.trim_end_matches('\n') && file != "flatpak" && interpreter(&file).is_none()
        });
        let args = if by_its_file { Vec::new() } else { arguments(&std::fs::read(at.join("cmdline")).unwrap_or_default()) };
        Some(Program::new(&comm, exe.as_deref(), &args))
    }

    /// Which of `list`'s names are this program's: its own, the kernel's
    /// for it, or its interpreter's.
    pub fn found_in<'a>(&'a self, list: &'a [String]) -> impl Iterator<Item = &'a String> {
        list.iter().filter(|n| !n.is_empty() && (**n == self.name || **n == self.comm || Some(*n) == self.interpreter.as_ref()))
    }

    /// Whether `list` (the Background list) makes it background work.
    /// `flatpak run` never is: it starts ordinary apps, and what a
    /// background program starts is background too.
    pub fn on(&self, list: &[String]) -> bool {
        !self.never_background() && self.found_in(list).next().is_some()
    }

    /// What the desktop itself runs on: Olo's own programs, and those of
    /// the session everything else is started by or heard through.
    pub fn of_the_system(&self) -> bool {
        const STARTS: &[&str] = &["olo-", "dbus-", "systemd", "(sd-pam", "pipewire", "wireplumber"];
        const WHOLE: &[&str] = &["app_server", "rex", "sshd"];
        [&self.name, &self.comm].into_iter().any(|n| STARTS.iter().any(|s| n.starts_with(s)) || WHOLE.contains(&n.as_str()))
    }

    /// Whether it is never background work, whatever is on the list and
    /// whatever started it: what the desktop runs on, and what is there to
    /// start the person's apps. Nor is what it starts, but by a name of
    /// its own on the list.
    pub fn never_background(&self) -> bool {
        self.starts_an_app || self.of_the_system()
    }

    /// Whether a person may add it to the Background list from its row:
    /// not one the list does nothing for ([`Program::never_background`]),
    /// and not a shell or an interpreter alone, which would make
    /// background work of everything started from a terminal.
    pub fn can_be_listed(&self) -> bool {
        !self.bare && !self.never_background() && !self.name.is_empty()
    }
}

/// When process `pid` started (clock ticks after boot), which with its
/// number says which process it is, numbers being used again. None where
/// there is no such process; an error where that can't be told now, which
/// isn't the same.
pub fn started(pid: i32) -> io::Result<Option<u64>> {
    started_in(Path::new("/"), pid)
}

/// [`started`], of the computer whose files are in `root`.
pub fn started_in(root: &Path, pid: i32) -> io::Result<Option<u64>> {
    Ok(told(root, pid)?.map(|p| p.start))
}

/// The parent of process `pid`, and when `pid` itself started
/// ([`started`]).
pub fn born(pid: i32) -> io::Result<Option<(i32, u64)>> {
    Ok(told(Path::new("/"), pid)?.map(|p| (p.parent, p.start)))
}

/// The parent of an unreaped child, if it is still the same zombie.
/// An exec by another thread can keep the PID and start tick.
pub fn zombie_parent(pid: i32, start: u64) -> io::Result<Option<i32>> {
    Ok(told(Path::new("/"), pid)?.filter(|p| p.start == start && p.zombie).map(|p| p.parent))
}

/// What process `pid` is called by the kernel, and when it started
/// ([`started`]): both of one process, since they are read at once.
pub fn called(pid: i32) -> io::Result<Option<(String, u64)>> {
    Ok(told(Path::new("/"), pid)?.map(|p| (p.name, p.start)))
}

struct Stat {
    name: String,
    parent: i32,
    start: u64,
    zombie: bool,
}

fn told(root: &Path, pid: i32) -> io::Result<Option<Stat>> {
    let stat = match std::fs::read(root.join(format!("proc/{pid}/stat"))) {
        Ok(stat) => stat,
        // (Gone before it was opened, or before it was read.)
        Err(e) if e.kind() == io::ErrorKind::NotFound || e.raw_os_error() == Some(libc::ESRCH) => return Ok(None),
        Err(e) => return Err(e),
    };
    // The name may contain a closing bracket. After its last one the
    // state, parent, thread count and start tick are fields 1, 2, 18 and 20.
    let stat = String::from_utf8_lossy(&stat);
    let told = stat.rsplit_once(')').and_then(|(name, rest)| {
        let mut fields = rest.split_ascii_whitespace();
        let state = fields.next()?;
        let parent = fields.next()?.parse().ok()?;
        let threads = fields.nth(15)?;
        let start = fields.nth(1)?.parse().ok()?;
        Some(Stat { name: name.split_once('(')?.1.to_owned(), parent, start, zombie: state == "Z" && threads == "1" })
    });
    told.map(Some).ok_or_else(|| io::ErrorKind::InvalidData.into())
}

/// Where a process's arguments are in its memory, by `/proc/PID/stat`'s
/// fields after the name. That is a new place each time it starts a
/// program in place, though the program be called the same (`python3
/// serve.py` that becomes `python3 train.py`). Zeros for another
/// person's process, and one that has ended.
pub fn arguments_at(stat: &[&str]) -> [u64; 2] {
    [45, 46].map(|at| stat.get(at).and_then(|v| v.parse().ok()).unwrap_or(0))
}

/// A command line's arguments, as `/proc/PID/cmdline` has them.
pub fn arguments(cmdline: &[u8]) -> Vec<String> {
    cmdline.split(|b| *b == 0).filter(|a| !a.is_empty()).map(|a| String::from_utf8_lossy(a).into_owned()).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn program(comm: &str, exe: &str, args: &[&str]) -> Program {
        Program::new(comm, (!exe.is_empty()).then(|| Path::new(exe)), &args.iter().map(|a| (*a).to_owned()).collect::<Vec<_>>())
    }

    /// Every way a program on the default list is really started, and
    /// what the kernel calls it then.
    #[test]
    fn a_program_is_found_by_the_name_a_person_knows() {
        let list: Vec<String> = crate::performance::BACKGROUND.iter().map(|n| (*n).to_owned()).collect();
        for (comm, exe, args, name) in [
            ("cargo", "/home/a/.cargo/bin/cargo", &["cargo", "build"][..], "cargo"),
            // Cut at 15 bytes by the kernel.
            ("tracker-miner-f", "/usr/libexec/tracker-miner-fs-3", &["/usr/libexec/tracker-miner-fs-3"], "tracker-miner-fs-3"),
            // Node.js 24 names its first thread.
            ("MainThread", "/usr/bin/node-24", &["node", "/work/node_modules/.bin/tsc", "--watch"], "tsc"),
            ("MainThread", "/usr/bin/node-24", &["/usr/bin/node", "/usr/bin/yarn", "build"], "yarn"),
            // npm names itself for what it was asked.
            ("npm run dev", "/usr/bin/node-24", &["npm run dev"], "npm"),
            // A link's name is the program's.
            ("ld.mold", "/usr/bin/mold", &["/usr/bin/ld.mold", "-o", "a"], "ld.mold"),
            // Replaced while it runs (an update).
            ("rust-analyzer", "/usr/bin/rust-analyzer (deleted)", &["ra"], "rust-analyzer"),
            ("pip", "/usr/bin/python3.14", &["/usr/bin/python3", "/usr/bin/pip", "install", "x"], "pip"),
            ("python3", "/usr/bin/python3.14", &["python3", "-u", "-m", "pip", "install", "x"], "pip"),
        ] {
            let p = program(comm, exe, args);
            assert_eq!(p.name, name, "{args:?}");
            assert!(p.on(&list), "{args:?} isn't found on the list");
        }
        // What only looks like one of them.
        assert!(!program("chrome", "/opt/chrome/chrome", &["/opt/chrome/chrome --type=renderer --lang=go"]).on(&list));
        assert!(!program("python3", "/usr/bin/python3.14", &["python3", "cargo.py"]).on(&list));
    }

    /// Background on a script's row is for that script alone, and a list
    /// that names an interpreter goes on meaning all it runs.
    #[test]
    fn a_script_is_its_own_program() {
        let script = program("python3", "/usr/bin/python3.14", &["python3", "-X", "dev", "/work/train.py", "--fast"]);
        assert_eq!(script.name, "train.py");
        assert!(script.can_be_listed());
        assert!(script.on(&["train.py".into()]) && script.on(&["python3".into()]));
        let other = program("python3", "/usr/bin/python3.14", &["python3", "/work/serve.py"]);
        assert!(!other.on(&["train.py".into()]));
        // One the kernel names for its file, cut.
        let long = program("my-build-script", "/usr/bin/bash", &["/bin/bash", "./my-build-script-long-name"]);
        assert_eq!(long.name, "my-build-script-long-name");
        assert!(long.on(&["my-build-script".into()]), "a list from before keeps working");
        for (exe, args, name) in [
            ("/usr/bin/bash", &["bash", "-e", "-o", "pipefail", "build.sh"][..], "build.sh"),
            ("/usr/bin/node", &["node", "--require", "./hook.js", "--inspect", "server.mjs"], "server.mjs"),
            ("/usr/bin/perl", &["perl", "-Ilib", "-w", "bin/report"], "report"),
        ] {
            assert_eq!(program("x", exe, args).name, name);
        }
    }

    /// A terminal's shell can't be made background: everything started
    /// from it would be. Nor can what the desktop runs on.
    #[test]
    fn a_shell_and_the_system_cant_be_added() {
        for (comm, exe, args) in [
            ("bash", "/usr/bin/bash", &["-bash"][..]),
            ("bash", "/usr/bin/bash", &["bash", "-lc", "make"]),
            ("sh", "/usr/bin/bash", &["sh", "-c", "make; echo done"]),
            ("python3", "/usr/bin/python3.14", &["python3"]),
            ("python3", "/usr/bin/python3.14", &["python3", "-Ic", "print(1)"]),
            ("MainThread", "/usr/bin/node", &["node", "-e", "1"]),
            ("brush", "/usr/local/bin/brush", &["-brush"]),
            ("olo-deskbar", "/usr/bin/olo-deskbar", &["olo-deskbar"]),
            ("dbus-broker-lau", "/usr/bin/dbus-broker-launch", &["/usr/bin/dbus-broker-launch", "--scope", "user"]),
            ("pipewire-pulse", "/usr/bin/pipewire", &["/usr/bin/pipewire", "-c", "x"]),
            ("systemd", "/usr/lib/systemd/systemd", &["/usr/lib/systemd/systemd", "--user"]),
        ] {
            assert!(!program(comm, exe, args).can_be_listed(), "{args:?}");
        }
        // Named by hand, what the desktop runs on still isn't lowered.
        assert!(!program("pipewire", "/usr/bin/pipewire", &["/usr/bin/pipewire"]).on(&["pipewire".into()]));
    }

    /// `flatpak run` starts the person's apps: background only when it is
    /// installing.
    #[test]
    fn flatpak_run_is_no_background_work() {
        let list = ["flatpak".to_owned()];
        assert!(program("flatpak", "/usr/bin/flatpak", &["flatpak", "--user", "update"]).on(&list));
        let run = program("flatpak", "/usr/bin/flatpak", &["flatpak", "run", "org.gimp.GIMP"]);
        assert!(!run.on(&list) && !run.can_be_listed());
    }
}
