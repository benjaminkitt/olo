//! Preferences ▸ Performance (`performance.json` in Olo's config folder)
//! and what the supervisor (`olo-supervisor`) makes of it, published for
//! Deskbar, Activity Monitor and agents (`olo-supervisor.json` in the
//! runtime folder). The supervisor keeps the desktop responsive: builds
//! and other background work lowered, the active window's app favoured
//! (Olo itself is never lowered), and a watch for stuck processes, leaks,
//! memory that threatens the system, and zombies, each found from several
//! signals with its evidence. Off by default.

use serde::{Deserialize, Serialize};

/// Read Supervisor's settings or a saved report, including any extra
/// fields Supervisor needs at restart. A stray pipe mustn't block a reader.
pub fn read_regular(path: &std::path::Path) -> std::io::Result<String> {
    use std::os::unix::fs::OpenOptionsExt as _;
    let file = std::fs::File::options().read(true).custom_flags(libc::O_NONBLOCK | libc::O_NOCTTY).open(path)?;
    if !file.metadata()?.is_file() {
        return Err(std::io::Error::new(std::io::ErrorKind::InvalidInput, "Expected a regular file"));
    }
    std::io::read_to_string(file)
}

/// Every number the supervisor's judgements go by, tunable in
/// Preferences ▸ Performance.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Thresholds {
    /// A spin: busier than this (% of one core) …
    pub spin_cpu: f32,
    /// … for this long (minutes) …
    pub spin_minutes: f32,
    /// … with fewer voluntary context switches a second than this (it
    /// never waits for anything) …
    pub spin_switches: f32,
    /// … and less I/O than this (KB a second: no reading or writing).
    pub spin_io_kb: f32,
    /// A leak: growing over this long (minutes) …
    pub leak_minutes: f32,
    /// … at least this fast (MB a minute) …
    pub leak_rate_mb: f32,
    /// … by at least this much in all (MB) …
    pub leak_growth_mb: f32,
    /// … steadily: a straight line fits it at least this well (R², 0–1).
    pub leak_fit: f32,
    /// Memory that threatens the system: a process with this share of
    /// RAM (%) …
    pub memory_share: f32,
    /// … while less than this is available (% of RAM) …
    pub memory_available: f32,
    /// … or tasks stall on memory this much of the time (%, the last
    /// 10 s: PSI).
    pub memory_stall: f32,
    /// Zombies: left unreaped this long (minutes) …
    pub zombie_minutes: f32,
    /// … by a parent leaving at least this many (fewer are a parent that
    /// reaps lazily, as Chrome's does: one process slot each) …
    pub zombie_least: u32,
    /// … and urgent when a parent leaves this many.
    pub zombie_count: u32,
}

impl Default for Thresholds {
    fn default() -> Thresholds {
        Thresholds {
            spin_cpu: 90.0,
            spin_minutes: 3.0,
            spin_switches: 2.0,
            spin_io_kb: 4.0,
            leak_minutes: 30.0,
            leak_rate_mb: 2.0,
            leak_growth_mb: 300.0,
            leak_fit: 0.85,
            memory_share: 25.0,
            memory_available: 10.0,
            memory_stall: 10.0,
            zombie_minutes: 5.0,
            zombie_least: 3,
            zombie_count: 20,
        }
    }
}

/// Work that's background by its name ([`crate::program::Program`]):
/// builds and compilers, indexers, package managers. What they start is
/// background work too.
pub const BACKGROUND: &[&str] = &[
    "rustc",
    "cargo",
    "jato",
    "cc1",
    "cc1plus",
    "cc",
    "c++",
    "gcc",
    "g++",
    "clang",
    "clang++",
    "ld",
    "ld.lld",
    "lld",
    "rust-lld",
    "mold",
    "ld.mold",
    "ld.bfd",
    "ld.gold",
    "wasm-ld",
    "collect2",
    "cc1obj",
    "lto1",
    "lto-wrapper",
    "as",
    "make",
    "ninja",
    "cmake",
    "go",
    "javac",
    "gradle",
    "kotlinc",
    "tsc",
    "esbuild",
    "swc",
    "bazel",
    "buck2",
    "sccache",
    "kache",
    "rust-analyzer",
    "clippy-driver",
    "rustdoc",
    "zig",
    "ghc",
    "tracker-miner-fs-3",
    "baloo_file",
    "updatedb",
    "rpm-ostree",
    "dnf",
    "flatpak",
    "pip",
    "npm",
    "pnpm",
    "yarn",
    "bun",
];

/// How many cores of one kind background programs may run on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Share {
    Count(u32),
    /// Every one there is: `"all"` in the file, so that a core that
    /// comes back (Kept Core turned off) counts too.
    All,
}

impl Share {
    /// Of `there` cores.
    pub fn of(self, there: usize) -> usize {
        match self {
            Share::Count(n) => there.min(n as usize),
            Share::All => there,
        }
    }
}

impl Serialize for Share {
    fn serialize<S: serde::Serializer>(&self, to: S) -> Result<S::Ok, S::Error> {
        match self {
            Share::Count(n) => to.serialize_u32(*n),
            Share::All => to.serialize_str("all"),
        }
    }
}

impl<'de> Deserialize<'de> for Share {
    fn deserialize<D: serde::Deserializer<'de>>(from: D) -> Result<Share, D::Error> {
        #[derive(Deserialize)]
        #[serde(untagged)]
        enum Written {
            Count(u32),
            Word(String),
        }
        match Written::deserialize(from)? {
            Written::Count(n) => Ok(Share::Count(n)),
            Written::Word(word) if word == "all" => Ok(Share::All),
            Written::Word(word) => Err(serde::de::Error::custom(format!("“{word}” is neither a number of cores nor “all”"))),
        }
    }
}

/// The cores background programs may run on (`background_limit`), by
/// kind. Each kind of computer has its own, so settings restored on
/// another one lose neither's. Which cores those are is
/// `olo_system::cores::Cores::chosen`'s to say.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct BackgroundCores {
    /// Of the performance cores, on a computer with two kinds.
    pub performance: Share,
    /// Of the efficiency cores, on the same.
    pub efficiency: Share,
    /// Where every core is of one kind. None, as it comes: three
    /// quarters of them.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub same: Option<Share>,
}

impl Default for BackgroundCores {
    fn default() -> BackgroundCores {
        BackgroundCores { performance: Share::Count(0), efficiency: Share::All, same: None }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct PerformanceSettings {
    /// The supervisor at work (Deskbar's item turns it on and off).
    pub enabled: bool,
    /// Lower builds and background work (nice, batch scheduling, idle
    /// I/O) and favour the active window's app.
    pub priorities: bool,
    /// How far background work is lowered (nice, 1–19).
    pub background_nice: i32,
    /// Names that are background work (`BACKGROUND`, as the person
    /// changed it), and with them what those programs start, until one
    /// of them has had the active window.
    pub background: Vec<String>,
    /// Background programs run only on some of the cores
    /// (`background_cores`), so that the others never run them. With
    /// `priorities`. Off as it comes.
    pub background_limit: bool,
    /// Which cores, once `background_limit` is on.
    pub background_cores: BackgroundCores,
    /// Background programs get only the memory that is to be had for
    /// nothing: the supervisor puts them in the session's background
    /// group, whose allowance follows what is free and what cache nobody
    /// is using, so that what a build needs comes out of its own cache
    /// and memory first (`olo_system::background`). With `priorities`,
    /// and only in a session Olo's login divided
    /// (`olo_system::session_groups`). Off as it comes.
    pub background_memory: bool,
    /// The share of the computer's memory, in percent, that the
    /// background group leaves for everyone else (free, or cache nobody
    /// is using).
    pub background_reserve: f32,
    /// Watch for stuck processes, leaks, memory and zombies.
    pub watchdog: bool,
    /// Ask about an urgent finding (an alert, with Stop Process).
    pub alerts: bool,
    pub thresholds: Thresholds,
    /// Processes never warned about (by name, or part of their command).
    pub ignored: Vec<String>,
    /// Tracks one-time migrations applied to an unmodified saved default `background` list
    /// (`1`: added `"jato"` alongside `"cargo"`), so user customizations and explicit opt-outs
    /// are preserved across restarts.
    #[serde(default)]
    pub background_migrated: u8,
}

/// Historical unmodified default `background` lists released before `"jato"`
/// was added (`V0`: before commit `e0da52773`; `V1`: right before `"jato"`).
const BACKGROUND_V0: &[&str] = &[
    "rustc",
    "cargo",
    "cc1",
    "cc1plus",
    "cc",
    "c++",
    "gcc",
    "g++",
    "clang",
    "clang++",
    "ld",
    "ld.lld",
    "lld",
    "mold",
    "ld.bfd",
    "ld.gold",
    "as",
    "make",
    "ninja",
    "cmake",
    "go",
    "javac",
    "gradle",
    "kotlinc",
    "tsc",
    "esbuild",
    "swc",
    "bazel",
    "buck2",
    "sccache",
    "kache",
    "rust-analyzer",
    "clippy-driver",
    "rustdoc",
    "zig",
    "ghc",
    "tracker-miner-fs-3",
    "baloo_file",
    "updatedb",
    "rpm-ostree",
    "dnf",
    "flatpak",
    "pip",
    "npm",
    "pnpm",
    "yarn",
    "bun",
];

const BACKGROUND_V1: &[&str] = &[
    "rustc",
    "cargo",
    "cc1",
    "cc1plus",
    "cc",
    "c++",
    "gcc",
    "g++",
    "clang",
    "clang++",
    "ld",
    "ld.lld",
    "lld",
    "rust-lld",
    "mold",
    "ld.mold",
    "ld.bfd",
    "ld.gold",
    "wasm-ld",
    "collect2",
    "cc1obj",
    "lto1",
    "lto-wrapper",
    "as",
    "make",
    "ninja",
    "cmake",
    "go",
    "javac",
    "gradle",
    "kotlinc",
    "tsc",
    "esbuild",
    "swc",
    "bazel",
    "buck2",
    "sccache",
    "kache",
    "rust-analyzer",
    "clippy-driver",
    "rustdoc",
    "zig",
    "ghc",
    "tracker-miner-fs-3",
    "baloo_file",
    "updatedb",
    "rpm-ostree",
    "dnf",
    "flatpak",
    "pip",
    "npm",
    "pnpm",
    "yarn",
    "bun",
];

/// Current default-background migration version.
const BACKGROUND_MIGRATION: u8 = 1;

impl Default for PerformanceSettings {
    fn default() -> PerformanceSettings {
        PerformanceSettings {
            enabled: false,
            priorities: true,
            background_nice: 10,
            background: BACKGROUND.iter().map(|s| (*s).to_owned()).collect(),
            background_limit: false,
            background_cores: BackgroundCores::default(),
            background_memory: false,
            background_reserve: 12.0,
            watchdog: true,
            alerts: true,
            thresholds: Thresholds::default(),
            ignored: Vec::new(),
            background_migrated: BACKGROUND_MIGRATION,
        }
    }
}

impl PerformanceSettings {
    pub fn path() -> std::path::PathBuf {
        olo_xdg::config_dir().join("performance.json")
    }

    fn migration_stamp_for(path: &std::path::Path) -> std::path::PathBuf {
        path.with_extension("migrations")
    }

    fn read_stamp(path: &std::path::Path) -> u8 {
        read_regular(&Self::migration_stamp_for(path)).ok().and_then(|s| s.trim().parse().ok()).unwrap_or(0)
    }

    fn write_stamp(path: &std::path::Path, level: u8) {
        let _ = olo_xdg::replace_file(&Self::migration_stamp_for(path), format!("{level}\n").as_bytes());
    }

    pub fn from_json(text: &str) -> Result<PerformanceSettings, serde_json::Error> {
        Self::from_json_with_stamp(text, 0)
    }

    fn from_json_with_stamp(text: &str, stamp_level: u8) -> Result<PerformanceSettings, serde_json::Error> {
        let mut s: PerformanceSettings = serde_json::from_str(text)?;
        s.background_migrated = s.background_migrated.max(stamp_level);
        s.migrate_background_defaults();
        Ok(s)
    }

    /// Upgrade any released unmodified default `background` list from before
    /// `"jato"` was included, once, while preserving user customizations and
    /// explicit opt-outs (even across an older process rewriting `performance.json`
    /// without `background_migrated`, via the sibling `performance.migrations` stamp).
    pub fn migrate_background_defaults(&mut self) {
        if self.background_migrated < 1 {
            let matches_historical_default =
                [BACKGROUND_V0, BACKGROUND_V1].into_iter().any(|hist| hist.len() == self.background.len() && hist.iter().copied().eq(self.background.iter().map(String::as_str)));
            if matches_historical_default {
                if let Some(pos) = self.background.iter().position(|n| n == "cargo") {
                    self.background.insert(pos + 1, "jato".to_owned());
                } else {
                    self.background.push("jato".to_owned());
                }
            }
            self.background_migrated = BACKGROUND_MIGRATION;
        }
    }

    /// What the file at `path` says: as it comes where nothing is there,
    /// an error where something is that can't be read. A file with
    /// nothing in it is damaged (a write cut short, a full disk), and so
    /// is a link to a file that is gone: neither says "as it comes".
    pub fn read_from(path: &std::path::Path) -> std::io::Result<PerformanceSettings> {
        Self::read_file(&Self::file_of(path)?, path)
    }

    /// The file the settings at `path` are in: that one, or where a link
    /// there leads (a person's settings kept in a folder of their own).
    fn file_of(path: &std::path::Path) -> std::io::Result<std::path::PathBuf> {
        use std::io::ErrorKind;
        match std::fs::symlink_metadata(path) {
            Ok(there) if there.is_symlink() => std::fs::canonicalize(path).map_err(|e| if e.kind() == ErrorKind::NotFound { Self::link_to_nothing() } else { e }),
            Err(e) if e.kind() != ErrorKind::NotFound => Err(e),
            _ => Ok(path.to_owned()),
        }
    }

    fn link_to_nothing() -> std::io::Error {
        std::io::Error::new(std::io::ErrorKind::InvalidData, "a link to a file that isn't there")
    }

    /// What `file` says, the one the settings at `path` are in.
    fn read_file(file: &std::path::Path, path: &std::path::Path) -> std::io::Result<PerformanceSettings> {
        match read_regular(file) {
            Ok(text) => Self::read_text(&text, path),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                if file == path {
                    Ok(Self::default())
                } else {
                    Err(Self::link_to_nothing())
                }
            }
            Err(e) => Err(e),
        }
    }

    /// What `text` says, which the settings at `path` are.
    fn read_text(text: &str, path: &std::path::Path) -> std::io::Result<PerformanceSettings> {
        use std::io::{Error, ErrorKind};
        if text.trim().is_empty() {
            return Err(Error::new(ErrorKind::InvalidData, "the file is empty"));
        }
        Self::from_json_with_stamp(text, Self::read_stamp(path)).map_err(|e| Error::new(ErrorKind::InvalidData, e))
    }

    pub fn load_from(path: &std::path::Path) -> PerformanceSettings {
        Self::read_from(path).unwrap_or_default()
    }

    pub fn load() -> PerformanceSettings {
        Self::load_from(&Self::path())
    }

    /// One change to the settings. Preferences, Activity Monitor, Deskbar
    /// and the supervisor all change them, so each reads the file, makes
    /// its change and writes the file again under one lock: what another
    /// changed meanwhile stays. The settings as they are after it. A file
    /// that is there and can't be read is left as it is, and the change
    /// comes back as the error. So does one that something else overtook: an
    /// editor has saved the file since it was read, or it is gone. (It reads
    /// and writes the disk and waits for whoever has the lock: not for a
    /// window's thread.)
    pub fn change(edit: impl FnOnce(&mut PerformanceSettings)) -> std::io::Result<PerformanceSettings> {
        Self::change_in(&Self::path(), edit)
    }

    /// [`PerformanceSettings::change`], of the file at `path`.
    pub fn change_in(path: &std::path::Path, edit: impl FnOnce(&mut PerformanceSettings)) -> std::io::Result<PerformanceSettings> {
        use std::io::{Error, ErrorKind};
        use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
        std::fs::create_dir_all(path.parent().ok_or(ErrorKind::InvalidInput)?)?;
        // (Its folder is held, so the lock, the reading and the writing are
        // all in the same one, whatever is given its name meanwhile.)
        let held = InFolder::of(path)?;
        // (A file of its own: the settings' is a new one at each write.)
        let lock_path = held.path().with_extension("lock");
        let stamp = Self::migration_stamp_for(&held.path());
        let alias = || Error::new(ErrorKind::InvalidData, "the settings, lock and migration stamp need separate files");
        if held.path() == lock_path || held.path() == stamp {
            return Err(alias());
        }
        // Creating the lock must not give a dangling settings link a file.
        held.led_to()?;
        let flags = libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_NOCTTY;
        let lock = std::fs::OpenOptions::new().read(true).write(true).create(true).truncate(false).custom_flags(flags).open(&lock_path)?;
        let lock_id = lock.metadata()?;
        let owns_lock = || std::fs::symlink_metadata(&lock_path).is_ok_and(|m| m.is_file() && m.nlink() == 1 && InFolder::same(&m, &lock_id));
        if !owns_lock() {
            return Err(alias());
        }
        Self::wait_for(&lock)?;
        // (One file, found once: what is read is what is written. Where
        // `path` is a link, the file it leads to is replaced and the link
        // stays. That file can be reached by other paths too, and a change
        // made by one of those has another lock file. So the file itself is
        // locked as well, for as long as it is held here.)
        let (linked, read) = loop {
            let linked = held.led_to()?;
            let file = linked.as_ref().unwrap_or(&held);
            let read = match std::fs::OpenOptions::new().read(true).custom_flags(flags).open(file.path()) {
                Ok(read) => {
                    // A second flock on our own lock would wait forever.
                    let id = read.metadata()?;
                    if !id.is_file() || InFolder::same(&id, &lock_id) || std::fs::metadata(&stamp).is_ok_and(|m| InFolder::same(&m, &id)) {
                        return Err(alias());
                    }
                    Some(read)
                }
                Err(e) if e.kind() != ErrorKind::NotFound => return Err(e),
                Err(_) if linked.is_some() => return Err(Self::link_to_nothing()),
                Err(_) => None,
            };
            // (Where a file system locks no file that is open for reading
            // alone, as NFS, it goes on without. What was written meanwhile
            // is seen below.)
            let _ = read.as_ref().map(Self::wait_for);
            // (Each change makes a new file, so the one that was waited for
            // may have been replaced.)
            let was = read.as_ref().map(std::fs::File::metadata).transpose()?;
            if file.is_still(was.as_ref()) {
                break (linked, read.zip(was));
            }
        };
        let file = linked.as_ref().unwrap_or(&held);
        let before = match &read {
            Some((read, _)) => Self::read_text(&std::io::read_to_string(read)?, &held.path())?,
            None => Self::default(),
        };
        let mut settings = before.clone();
        edit(&mut settings);
        let write = settings != before || read.is_none();
        // (Asked where nothing is to be written too: the settings that are
        // used from now on may not say what was asked for.)
        let was = read.as_ref().map(|(_, was)| was);
        // A link can be redirected to another name for the same inode.
        // Rename replaces only the name we opened.
        let same_target = linked.is_none() || held.led_to()?.is_some_and(|now| now.name == file.name && file.is_folder_of(&now.path()));
        if !owns_lock() || !same_target || !held.is_folder_of(path) || !file.is_at(path, was) {
            return Err(Error::new(ErrorKind::InvalidData, "it was changed, or leads to another file, since it was read"));
        }
        if write {
            let text = serde_json::to_string_pretty(&settings)?;
            // (Whole: readers never see half a file.)
            olo_xdg::replace_file(&file.path(), text.as_bytes())?;
            Self::write_stamp(&held.path(), settings.background_migrated.max(BACKGROUND_MIGRATION));
        }
        Ok(settings)
    }

    /// Locks `file`, once whoever has the lock is done with it.
    fn wait_for(file: &std::fs::File) -> std::io::Result<()> {
        while let Err(e) = file.lock() {
            if e.kind() != std::io::ErrorKind::Interrupted {
                return Err(e);
            }
        }
        Ok(())
    }

    /// Whether `name` (or `command`) is on the ignore list.
    pub fn ignores(&self, name: &str, command: &str) -> bool {
        self.ignored.iter().any(|i| !i.is_empty() && (i == name || command.contains(i.as_str())))
    }
}

/// A name in a folder that is held open. Everything done at
/// [`InFolder::path`] is done in that folder, also once it has been moved or
/// its own name is another's.
struct InFolder {
    folder: std::fs::File,
    name: std::ffi::OsString,
}

impl InFolder {
    /// `path`'s name in the folder it is in now.
    fn of(path: &std::path::Path) -> std::io::Result<InFolder> {
        let (Some(folder), Some(name)) = (path.parent(), path.file_name()) else { return Err(std::io::ErrorKind::InvalidInput.into()) };
        Ok(InFolder { folder: Self::open(folder, libc::O_DIRECTORY)?, name: name.to_owned() })
    }

    /// Opens what is at `path` as a place alone (`O_PATH`), so that a folder
    /// that can't be listed will do too.
    fn open(path: &std::path::Path, flags: i32) -> std::io::Result<std::fs::File> {
        use std::os::unix::fs::OpenOptionsExt as _;
        std::fs::OpenOptions::new().read(true).custom_flags(libc::O_PATH | flags).open(path)
    }

    fn path(&self) -> std::path::PathBuf {
        Self::by_handle(&self.folder).join(&self.name)
    }

    fn by_handle(open: &std::fs::File) -> std::path::PathBuf {
        use std::os::fd::AsRawFd as _;
        std::path::Path::new("/proc/self/fd").join(open.as_raw_fd().to_string())
    }

    /// The file a link at this name leads to, in its own folder. None where
    /// there is no link.
    fn led_to(&self) -> std::io::Result<Option<InFolder>> {
        use std::{
            io::{Error, ErrorKind},
            os::unix::fs::MetadataExt as _,
        };
        loop {
            match std::fs::symlink_metadata(self.path()) {
                Ok(there) if there.is_symlink() => {}
                Err(e) if e.kind() != ErrorKind::NotFound => return Err(e),
                _ => return Ok(None),
            }
            let file = Self::open(&self.path(), 0).map_err(|e| if e.kind() == ErrorKind::NotFound { PerformanceSettings::link_to_nothing() } else { e })?;
            let its = Self::of(&std::fs::read_link(Self::by_handle(&file))?)?;
            let held = file.metadata()?;
            if std::fs::symlink_metadata(its.path()).is_ok_and(|there| Self::same(&there, &held)) {
                return Ok(Some(its));
            }
            // (A change made by another path has just replaced it.)
            if held.nlink() > 0 {
                return Err(Error::new(ErrorKind::InvalidData, "it led to another file while it was read"));
            }
        }
    }

    /// Whether `path` is in this folder now.
    fn is_folder_of(&self, path: &std::path::Path) -> bool {
        let now = path.parent().and_then(|folder| std::fs::metadata(folder).ok());
        now.is_some_and(|now| self.folder.metadata().is_ok_and(|held| Self::same(&now, &held)))
    }

    /// Whether the file of this name is still the one that was (`was`; None:
    /// there was none), as it was then.
    fn is_still(&self, was: Option<&std::fs::Metadata>) -> bool {
        Self::finds(std::fs::symlink_metadata(self.path()), was)
    }

    /// Whether `path` leads to that file too ([`InFolder::is_still`]).
    fn is_at(&self, path: &std::path::Path, was: Option<&std::fs::Metadata>) -> bool {
        self.is_still(was) && Self::finds(std::fs::metadata(path), was)
    }

    fn finds(now: std::io::Result<std::fs::Metadata>, was: Option<&std::fs::Metadata>) -> bool {
        use std::os::unix::fs::MetadataExt as _;
        let written = |file: &std::fs::Metadata| (file.len(), file.mtime(), file.mtime_nsec());
        match (now, was) {
            (Ok(now), Some(was)) => Self::same(&now, was) && written(&now) == written(was),
            (Err(e), None) => e.kind() == std::io::ErrorKind::NotFound,
            _ => false,
        }
    }

    fn same(one: &std::fs::Metadata, other: &std::fs::Metadata) -> bool {
        use std::os::unix::fs::MetadataExt as _;
        (one.dev(), one.ino()) == (other.dev(), other.ino())
    }
}

/// What a finding is about.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FindingKind {
    /// Busy for long without waiting on anything or doing any I/O.
    Spin,
    /// Its memory grows steadily.
    Leak,
    /// It holds so much memory the system is short of it.
    Memory,
    /// It leaves its exited children unreaped.
    Zombies,
}

impl FindingKind {
    pub fn title(self) -> &'static str {
        match self {
            FindingKind::Spin => "Seems stuck",
            FindingKind::Leak => "Memory keeps growing",
            FindingKind::Memory => "Using too much memory",
            FindingKind::Zombies => "Leaves zombies",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Finding {
    pub pid: i32,
    /// When it started (clock ticks after boot), which with `pid` says
    /// which process it is. (None from a supervisor before this field.)
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub start: Option<u64>,
    pub name: String,
    pub command: String,
    pub kind: FindingKind,
    /// How sure (0–1), from how many signals agree and how strongly.
    pub confidence: f32,
    /// Worth asking the person about now.
    pub urgent: bool,
    /// One line for people.
    pub summary: String,
    /// What it rests on, a line each (the samples, the trend, the
    /// pressure).
    pub evidence: Vec<String>,
    /// When first found (seconds since the epoch).
    pub since: u64,
}

/// Olo's priority tiers: what keeps the desktop responsive runs above
/// everything else, always (each program asks rtkit for itself as it
/// starts, `olo_system::priority::raise_self`; the supervisor re-asserts
/// them), and only then does the focused app stand above background
/// work (the supervisor lowering that). The nice a program's name gets,
/// if any: app_server (every input event and frame) highest; the session,
/// Deskbar and the Wayland proxy next.
pub fn tier(name: &str) -> Option<i32> {
    match name {
        "olo-app-server" => Some(CORE_NICE),
        "olo-voice" | "olo-airpods" => Some(AUDIO_NICE),
        // (The last is the Rex client that ships with OTalk. It names itself
        // so as it starts, and any other OTalk app stays `olo-otalk`.)
        "olo-session" | "olo-deskbar" | "olo-wlproxy" | "olo-termd" | "olo-terminal" | "olo-rex" | "olo-otalk-rex" => Some(SHELL_NICE),
        "olo-rescue" => Some(RESCUE_NICE),
        _ => None,
    }
}

/// The compositor's nice.
pub const CORE_NICE: i32 = -10;
/// The voice services' (olo-voice, olo-airpods): a microphone's sound
/// every 10 ms, where a late frame is a click in someone's call. Their
/// PipeWire threads are realtime besides (rtkit, by libpipewire; the
/// supervisor sees that they are: [`AUDIO_THREAD`]).
pub const AUDIO_NICE: i32 = -10;
/// The name PipeWire gives the thread a stream's sound runs on, in a
/// program of the audio tier: realtime.
pub const AUDIO_THREAD: &str = "data-loop";
/// Its realtime priority.
pub const AUDIO_RT_PRIORITY: u32 = 20;
/// The threads that watch the rest, just above every other of Olo's: the
/// session's watchdog (app_server not answering: it ends it, to be
/// started again) and the Performance supervisor's look. Realtime
/// threads are never put back for running long, so these always get to
/// run, whatever Olo's others are doing (Ben, 2026-11-15: "give the olo
/// supervisor thread(s) slightly higher priority than the other olo
/// stuff"). Each mostly sleeps.
pub const SUPERVISOR_RT_PRIORITY: u32 = 21;
/// The session's, Deskbar's, the proxy's and termd's (every key typed in
/// Terminal and its echo pass through termd's threads; the shells it
/// starts are put back at 0).
pub const SHELL_NICE: i32 = -5;
/// Olo Rescue's (and the shell in it): the highest rtkit gives, over
/// the compositor's even, as it's what's left when something has taken
/// the computer. It sleeps until the person does something.
pub const RESCUE_NICE: i32 = -15;
/// app_server's input thread's (`OLO_INPUT_THREAD=1`): libinput read and
/// the cursor moved while the compositor's loop is held. As high as rtkit
/// gives; it sleeps until an event comes.
pub const INPUT_NICE: i32 = -15;

/// How busy the scheduler takes a frame's thread to be, at least, while
/// it runs (its `uclamp.min`, of 1024): app_server's main thread (every
/// input event and frame). On a computer of fast and slow cores (Apple's,
/// under Asahi) the scheduler otherwise puts a thread that's mostly idle
/// on a slow core at a low clock, and a frame's work there takes three
/// or four times as long: Activity's first frame of its processes, 13–17
/// ms; 3.7–4.6 with this. Nothing while the thread sleeps: idle costs
/// nothing. (Taken by `olo_system::priority::util_min_self`, and the
/// Interface Kit's for its windows' threads.)
pub const CORE_UTIL_MIN: u32 = 1024;
/// A window's thread's (its looper's and the display thread's, in
/// every app): as fast as
/// 1024 there (a fast core near its top clock), 512 no faster than a
/// slow core's top.
pub const UI_UTIL_MIN: u32 = 768;
/// The voice service's processing thread's: a 10 ms frame's work on a
/// fast core (0.57 ms) rather than a slow one at a low clock (1.1 ms,
/// measured in pw-sandbox, where nothing is realtime).
pub const AUDIO_UTIL_MIN: u32 = 1024;

/// A program of Olo's own the supervisor found running above its tier
/// and raised ([`SupervisorState::raised`]).
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct Raised {
    pub pid: i32,
    pub name: String,
    pub nice_before: i32,
    pub nice: i32,
}

/// Where a background program was limited to some of the cores
/// (`PerformanceSettings::background_limit`), and what it had before.
/// Processors are the kernel's numbers, in its own way of writing a list
/// (`4-15`).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Limited {
    /// The processors its threads were put on: what holds, which can be
    /// less than what was asked for ([`SupervisorState::limited_to`]).
    pub to: String,
    /// Limits before that one that a thread of it may still have: it
    /// couldn't be moved since.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub earlier: Vec<String>,
    /// Processors of those limits that a thread may have lost since: ones
    /// kept for the window server, and ones that were offline as it was moved
    /// off that core.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub less: String,
    /// Its threads that had chosen processors for themselves, and which:
    /// they get those back, less a core kept for the window server since.
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub own: std::collections::BTreeMap<i32, String>,
    /// What was chosen besides, by threads that have ended and by the program
    /// that started this one. A thread that isn't in `own` may have been born
    /// with it.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub born: Vec<String>,
    /// Some thread had chosen nothing. It gets all that the person's programs
    /// run on, and so does one that can't be told from it.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub none: bool,
    /// The threads that have theirs back, once the program is being let go.
    #[serde(default, skip_serializing_if = "std::collections::BTreeSet::is_empty")]
    pub back: std::collections::BTreeSet<i32>,
    /// When every thread had: the giving back began and was over (in clock
    /// ticks after boot). The rest still says what was done until then.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub over: Option<(u64, u64)>,
    /// The limits that its threads were at before. What it started until then
    /// may still be there.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub past: Vec<PastLimit>,
}

/// A limit that no thread of a program is at any more.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct PastLimit {
    pub to: String,
    /// As [`Limited::less`].
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub less: String,
    /// When the last of them left it (in clock ticks after boot).
    pub until: u64,
}

/// A thread's scheduling class and I/O priority, as the kernel numbers
/// them (`SCHED_*`; `ioprio_get`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Scheduling {
    pub policy: i32,
    pub io: i32,
}

/// A yes or no for each of the two of a [`Scheduling`], since the kernel can
/// refuse one and not the other.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Parts {
    pub class: bool,
    pub io: bool,
}

impl Parts {
    pub const BOTH: Parts = Parts { class: true, io: true };

    /// Yes where both `self` and `other` say so.
    pub fn and(self, other: Parts) -> Parts {
        Parts { class: self.class && other.class, io: self.io && other.io }
    }
}

impl std::ops::Not for Parts {
    type Output = Parts;

    fn not(self) -> Parts {
        Parts { class: !self.class, io: !self.io }
    }
}

/// What the threads of a lowered process had before, and which of them have
/// it back.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct WasScheduled {
    /// Its first thread, and any that isn't in `but`.
    pub usual: Scheduling,
    /// The threads that had something else.
    #[serde(skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub but: std::collections::BTreeMap<i32, Scheduling>,
    /// What any thread of it was lowered in. What it started meanwhile may
    /// have been born so.
    pub lowered: Parts,
    /// What every thread has as its own, because it was never lowered or has
    /// been given back. A thread that isn't in `own` has no more than this,
    /// and nor has one started since, which was born with what its starter
    /// had.
    pub all: Parts,
    /// The threads that have more than that as their own.
    #[serde(skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub own: std::collections::BTreeMap<i32, Parts>,
    /// When every thread had both back: the giving back began and was over
    /// (in clock ticks after boot).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub back: Option<(u64, u64)>,
}

impl WasScheduled {
    /// What thread `tid` had.
    pub fn had(&self, tid: i32) -> Scheduling {
        self.but.get(&tid).copied().unwrap_or(self.usual)
    }

    /// What thread `tid` has as its own.
    pub fn owns(&self, tid: i32) -> Parts {
        self.own.get(&tid).copied().unwrap_or(self.all)
    }

    /// Whether any thread may have something still that isn't its own.
    pub fn left(&self) -> bool {
        self.all != Parts::BOTH
    }
}

/// What is still to be undone of a process that is background work no
/// more: the kernel refused, or couldn't say what is there, or a thread of
/// it is realtime for now ([`SupervisorState::owed`]). A process that has
/// everything back stays here for one more look, which may find something it
/// started before then.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Owed {
    pub pid: i32,
    pub start: u64,
    /// The limit some thread still has.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cores: Option<Limited>,
    /// The class and I/O priority some thread is still to get back.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub was: Option<WasScheduled>,
    /// When anything was done to it first ([`Lowered::since`]).
    #[serde(default, skip_serializing_if = "is_zero")]
    pub since: u64,
}

/// A process the supervisor lowered, and how.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Lowered {
    pub pid: i32,
    /// When it started (clock ticks after boot), which with `pid` says
    /// which process it is. (0 from a supervisor before this field.)
    #[serde(default)]
    pub start: u64,
    pub name: String,
    /// The background program that started it, where its own name isn't
    /// on the Background list.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub started_by: Option<String>,
    /// The name on the Background list it is here by: its own, or that of
    /// what started it. None for a terminal's busy job (and from a
    /// supervisor before this field).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub listed: Option<String>,
    /// It was on the list by its own name, whatever program it has become
    /// since (`gradle` becomes `java`).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub direct: bool,
    pub why: String,
    pub nice_before: i32,
    pub nice: i32,
    /// Its scheduling class as it is now: "batch", or "idle" for a program
    /// that was in that class already, which has less than batch. "normal"
    /// where it isn't lowered.
    pub policy: String,
    /// "idle", or "normal" where it isn't lowered.
    pub io: String,
    /// The person's own manager's unit it runs in, where that is lowered
    /// whole (`CPUWeight=idle`) with it: a build run as a service.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unit: Option<String>,
    /// The cores it is limited to, while they are limited.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cores: Option<Limited>,
    /// What a limit did to it before, while it isn't limited. Its threads run
    /// where they chose to, even where that looks like a limit.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limited_before: Option<Limited>,
    /// What its threads had before they were lowered, and which of them have
    /// that back.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub was: Option<WasScheduled>,
    /// When anything was first done to it, or to the program it was born of,
    /// in clock ticks after boot. What it started before then has what it has
    /// by its own choice. (0: not known.)
    #[serde(default, skip_serializing_if = "is_zero")]
    pub since: u64,
}

impl Lowered {
    /// Whether it is lowered now, and not only held to its cores or
    /// waiting for another window to be the active one.
    pub fn is_lowered(&self) -> bool {
        self.policy != "normal" || self.io != "normal"
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct LogEntry {
    /// Seconds since the epoch.
    pub at: u64,
    pub text: String,
}

fn is_zero(n: &u64) -> bool {
    *n == 0
}

/// What the supervisor is doing, for everyone to read.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct SupervisorState {
    pub running: bool,
    /// The supervisor's process, and when that started: one that has gone
    /// (it crashed) left a file that is no longer true, read as off,
    /// whoever has its number now. (0 from a supervisor before `start`.)
    pub pid: u32,
    #[serde(skip_serializing_if = "is_zero")]
    pub start: u64,
    /// The process favoured (the active window's app), if any.
    pub favoured: Option<(i32, String)>,
    pub findings: Vec<Finding>,
    pub lowered: Vec<Lowered>,
    /// Background programs neither lowered nor limited now: the active
    /// window's app started them, and no core limit is on.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub background: Vec<Lowered>,
    /// Processes that are background work no more, with something still to
    /// be undone.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub owed: Vec<Owed>,
    /// Processes that have everything back (each one's pid and start). What
    /// they have now is their own choice, even where it looks like what was
    /// done to them.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub let_go: Vec<(i32, u64)>,
    /// The units it lowered whole. (None from a supervisor before this
    /// field: those are the lowered processes' whose weight is idle.)
    #[serde(skip_serializing_if = "Option::is_none")]
    pub units: Option<Vec<String>>,
    /// The processors background programs are to be limited to now, if they
    /// are: the supervisor after this one finds by it what they left
    /// running. (Which of them each one was put on: `Limited::to`.)
    #[serde(skip_serializing_if = "Option::is_none")]
    pub limited_to: Option<String>,
    /// Every process that has had the active window (its pid and start):
    /// the person's own since, whatever started it.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub had_window: Vec<(i32, u64)>,
    /// Those that have had a window, the active one or not: never given a
    /// nice, which can't be taken back.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub windowed: Vec<(i32, u64)>,
    /// Windows whose process couldn't be told yet from another with its
    /// number: the pid, when it was last seen to have a window, and when to
    /// have the active one, if it was (in clock ticks after boot; a process
    /// that started later isn't that window's).
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub unsure_windows: Vec<(i32, u64, Option<u64>)>,
    /// Olo's own programs it found above their tier and raised
    /// ([`tier`]); each asks for itself as it starts, so usually none.
    pub raised: Vec<Raised>,
    /// What it did lately, newest last.
    pub log: Vec<LogEntry>,
    /// The system's memory: available (% of RAM) and stalls (% some,
    /// last 10 s).
    pub memory_available: f32,
    pub memory_stall: f32,
}

/// The laptop's embedded controller is flooding the kernel with events
/// (`olo_system::ec_storm`): the supervisor's measure of it, in a file
/// there while it lasts (`EcStorm::path`) for Olo Doctor and whoever
/// else wants to say so.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct EcStorm {
    /// When it was found (seconds since the epoch).
    pub since: u64,
    /// ACPI interrupts a second.
    pub events_per_second: f32,
    /// Handlers standing blocked in the kernel.
    pub waiting: u32,
}

impl EcStorm {
    /// Under `runtime` (the runtime folder: `XDG_RUNTIME_DIR`).
    pub fn path_under(runtime: &std::path::Path) -> std::path::PathBuf {
        runtime.join("olo-state").join("ec-storm.json")
    }

    pub fn path() -> std::path::PathBuf {
        Self::path_under(&crate::runtime::dir())
    }

    /// The storm going on, if the file at `path` says one is.
    pub fn load(path: &std::path::Path) -> Option<EcStorm> {
        serde_json::from_slice(&std::fs::read(path).ok()?).ok()
    }

    /// In words, for a notification and for Olo Doctor: what is
    /// happening, what it holds up, and what clears it.
    pub fn title() -> &'static str {
        "The laptop’s controller is flooding the system"
    }

    /// The few words a notification has room for: what to expect, and
    /// what clears it.
    pub fn summary() -> &'static str {
        "The brightness keys and charging may stop working until the computer is shut down fully and started again. Olo Doctor says more."
    }

    pub fn detail(&self) -> String {
        format!(
            "Its embedded controller is reporting about {} power events a second, faster than they can be handled: {} are waiting. Until it stops, the brightness and other top-row keys and news of the charger and the USB-C ports wait behind them, and the battery may not charge though a charger is in. Shutting down fully and starting again clears it (a restart may not); plug the charger in while the computer is off.",
            self.events_per_second.round() as u32,
            self.waiting
        )
    }
}

/// Terminal's shells belong to olo-termd. The window's PID alone
/// can't tell Supervisor which shell has the keyboard.
#[derive(Serialize, Deserialize)]
pub struct TerminalTab {
    display: String,
    terminal: (i32, u64),
    shell: (i32, u64),
}

impl TerminalTab {
    fn path() -> std::io::Result<(String, std::path::PathBuf)> {
        use std::os::unix::fs::MetadataExt as _;
        let dir = crate::runtime::dir();
        let meta = std::fs::symlink_metadata(&dir)?;
        let display = std::env::var("WAYLAND_DISPLAY").unwrap_or_default();
        let name = olo_xdg::display_name();
        if name.is_empty() || !meta.is_dir() || meta.uid() != rustix::process::getuid().as_raw() || meta.mode() & 0o077 != 0 {
            return Err(std::io::ErrorKind::PermissionDenied.into());
        }
        Ok((display, dir.join(format!("olo-terminal-tab-{name}.json"))))
    }

    /// Publish a tab change from Terminal's worker. A shell that exited
    /// before the worker got here leaves no selection.
    pub fn publish(shell: Option<i32>) -> std::io::Result<()> {
        let (display, path) = Self::path()?;
        let pid = std::process::id() as i32;
        let identity = |pid| crate::program::started(pid).ok().flatten().map(|start| (pid, start));
        if let (Some(terminal), Some(shell)) = (identity(pid), shell.and_then(identity)) {
            let tab = Self { display, terminal, shell };
            return olo_xdg::replace_file(&path, &serde_json::to_vec(&tab)?);
        }
        match std::fs::remove_file(path) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
            result => result,
        }
    }

    /// Only a live Terminal and its original shell on this display count.
    pub fn shell_for(pid: i32, start: u64) -> Option<(i32, u64)> {
        use std::{
            io::Read as _,
            os::unix::fs::{MetadataExt as _, OpenOptionsExt as _},
        };
        let (display, path) = Self::path().ok()?;
        let file = std::fs::File::options().read(true).custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK).open(path).ok()?;
        let meta = file.metadata().ok()?;
        if !meta.is_file() || meta.uid() != rustix::process::getuid().as_raw() || meta.len() > 1024 {
            return None;
        }
        let tab: Self = serde_json::from_reader(file.take(1024)).ok()?;
        let alive = |(pid, start)| crate::program::started(pid).ok() == Some(Some(start));
        (tab.display == display && tab.terminal == (pid, start) && alive(tab.terminal) && alive(tab.shell)).then_some(tab.shell)
    }
}

impl SupervisorState {
    pub fn path() -> std::path::PathBuf {
        crate::runtime::dir().join("olo-supervisor.json")
    }

    /// What it published, if its process is still there (else off).
    pub fn load() -> SupervisorState {
        Self::load_from(&Self::path())
    }

    pub fn load_from(path: &std::path::Path) -> SupervisorState {
        let s = Self::read_from(path);
        let there = match (s.pid, s.start) {
            (0, _) => true,
            (pid, 0) => std::path::Path::new("/proc").join(pid.to_string()).exists(),
            // (Where that can't be told now, it is as the file says.)
            (pid, start) => crate::program::started(pid as i32).map_or(true, |now| now == Some(start)),
        };
        if there { s } else { SupervisorState { log: s.log, ..Default::default() } }
    }

    /// The file as it is, whoever wrote it (the supervisor itself,
    /// taking over from the one before it).
    pub fn read_from(path: &std::path::Path) -> SupervisorState {
        read_regular(path).ok().and_then(|t| serde_json::from_str(&t).ok()).unwrap_or_default()
    }

    pub fn save_to(&self, path: &std::path::Path) -> std::io::Result<()> {
        olo_xdg::replace_file(path, &serde_json::to_vec(self)?)
    }

    pub fn urgent(&self) -> usize {
        self.findings.iter().filter(|f| f.urgent).count()
    }
}

#[cfg(all(test, target_os = "linux"))]
#[path = "../../../tools/dev/test_child.rs"]
mod test_child;
#[cfg(all(test, target_os = "linux"))]
#[path = "../../../tools/dev/test_invocation.rs"]
mod test_invocation;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn settings_read_with_what_they_lack() {
        let s: PerformanceSettings = serde_json::from_str(r#"{"enabled": true, "thresholds": {"spin_cpu": 80}}"#).unwrap();
        assert!(s.enabled && s.priorities && s.watchdog);
        assert_eq!(s.thresholds.spin_cpu, 80.0);
        assert_eq!(s.thresholds.leak_minutes, 30.0);
        assert!(s.background.iter().any(|b| b == "rustc"));
        assert!(s.background.iter().any(|b| b == "jato"));
        assert!(!PerformanceSettings::default().enabled, "off by default");
        let mut s = PerformanceSettings::default();
        s.ignored.push("my-sim".into());
        assert!(s.ignores("my-sim", "") && s.ignores("python3", "python3 my-sim --fast") && !s.ignores("other", "other"));
    }

    #[test]
    fn saved_unmodified_background_lists_migrate_jato_once_and_survive_old_writer() {
        // Frozen historical V0 (pre-e0da52773) and V1 (pre-jato) fixtures.
        let v0_json = serde_json::json!({ "enabled": true, "background": BACKGROUND_V0 }).to_string();
        let migrated_v0 = PerformanceSettings::from_json(&v0_json).unwrap();
        assert!(migrated_v0.background.iter().any(|b| b == "jato"), "frozen V0 default list must gain jato");
        assert_eq!(migrated_v0.background_migrated, BACKGROUND_MIGRATION);

        let v1_json = serde_json::json!({ "enabled": true, "background": BACKGROUND_V1 }).to_string();
        let migrated_v1 = PerformanceSettings::from_json(&v1_json).unwrap();
        assert!(migrated_v1.background.iter().any(|b| b == "jato"), "frozen V1 default list must gain jato");
        assert_eq!(migrated_v1.background_migrated, BACKGROUND_MIGRATION);

        // User-customized pre-jato list stays untouched.
        let custom_json = serde_json::json!({ "enabled": true, "background": ["rustc", "cargo"] }).to_string();
        let custom = PerformanceSettings::from_json(&custom_json).unwrap();
        assert_eq!(custom.background, vec!["rustc", "cargo"]);

        // Explicit opt-out survives BOTH same-version reload AND an old-schema
        // rewrite (e.g. a still-running older Deskbar dropping background_migrated).
        let dir = crate::test_dir::new("performance-");
        let path = dir.path().join("performance.json");
        let mut opted_out = migrated_v1;
        opted_out.background.retain(|b| b != "jato");
        PerformanceSettings::change_in(&path, |s| s.clone_from(&opted_out)).unwrap();
        // Simulate an older Deskbar loading and resaving without `background_migrated`.
        let old_rewritten = serde_json::json!({ "enabled": false, "background": opted_out.background }).to_string();
        std::fs::write(&path, old_rewritten).unwrap();
        let reloaded = PerformanceSettings::load_from(&path);
        assert!(!reloaded.background.iter().any(|b| b == "jato"), "explicit opt-out must survive an old-schema rewrite");
    }

    /// A file from an earlier Olo keeps the person's list and their
    /// choice for memory, and limits nothing until they ask.
    #[test]
    fn an_upgrade_keeps_the_list_and_the_memory_choice() {
        let dir = crate::test_dir::new("performance-");
        let path = dir.path().join("performance.json");
        for list in [serde_json::json!(["rustc", "my-render"]), serde_json::json!(BACKGROUND)] {
            let before =
                serde_json::json!({ "enabled": true, "priorities": true, "background_nice": 7, "background": list, "background_memory": true, "background_reserve": 20.0, "background_migrated": 1 });
            std::fs::write(&path, before.to_string()).unwrap();
            let s = PerformanceSettings::change_in(&path, |s| s.alerts = false).unwrap();
            assert_eq!(serde_json::json!(s.background), list);
            assert!(s.enabled && s.background_memory && !s.background_limit);
            assert_eq!((s.background_nice, s.background_reserve), (7, 20.0));
            assert_eq!(s.background_cores, BackgroundCores { performance: Share::Count(0), efficiency: Share::All, same: None });
            assert_eq!(PerformanceSettings::read_from(&path).unwrap(), s);
        }
    }

    /// The core limit as a person or an agent writes it in the file.
    #[test]
    fn the_core_limit_reads_as_it_is_written() {
        let s = PerformanceSettings::from_json(r#"{"background_limit": true, "background_cores": {"performance": 2, "efficiency": "all"}}"#).unwrap();
        assert!(s.background_limit);
        assert_eq!(s.background_cores, BackgroundCores { performance: Share::Count(2), efficiency: Share::All, same: None });
        let written = serde_json::to_value(s.background_cores).unwrap();
        assert_eq!(written, serde_json::json!({ "performance": 2, "efficiency": "all" }));
        assert!(PerformanceSettings::from_json(r#"{"background_cores": {"efficiency": "some"}}"#).is_err());
    }

    /// Preferences and Activity Monitor changing the settings at once: what
    /// each did stays.
    #[test]
    fn two_programs_changing_the_settings_lose_nothing() {
        let dir = crate::test_dir::new("performance-");
        let path = dir.path().join("performance.json");
        std::thread::scope(|threads| {
            for who in ["preferences", "activity"] {
                let path = &path;
                threads.spawn(move || {
                    for n in 0..40 {
                        PerformanceSettings::change_in(path, |s| s.background.push(format!("{who}-{n}"))).unwrap();
                    }
                });
            }
        });
        let s = PerformanceSettings::read_from(&path).unwrap();
        assert_eq!(s.background.len(), BACKGROUND.len() + 80);
    }

    /// A settings file someone damaged (a comma short, edited by hand)
    /// isn't replaced by the defaults at the next change.
    #[test]
    fn a_damaged_file_is_left_as_it_is() {
        let dir = crate::test_dir::new("performance-");
        let path = dir.path().join("performance.json");
        let damaged = r#"{ "enabled": true "background": ["my-render"] }"#;
        std::fs::write(&path, damaged).unwrap();
        let refused = PerformanceSettings::change_in(&path, |s| s.enabled = false).unwrap_err();
        assert_eq!(refused.kind(), std::io::ErrorKind::InvalidData);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), damaged);
    }

    /// A file cut short by a full disk or a crash is damaged too: it isn't
    /// taken for one that was never there, and written over with defaults.
    #[test]
    fn an_empty_file_isnt_taken_for_none() {
        let dir = crate::test_dir::new("performance-");
        let path = dir.path().join("performance.json");
        for left in ["", " \n\n", "\0\0\0\0", "{"] {
            std::fs::write(&path, left).unwrap();
            assert!(PerformanceSettings::read_from(&path).is_err(), "{left:?}");
            assert!(PerformanceSettings::change_in(&path, |s| s.enabled = true).is_err(), "{left:?}");
            assert_eq!(std::fs::read_to_string(&path).unwrap(), left);
        }
        // None at all is the settings as they come.
        std::fs::remove_file(&path).unwrap();
        assert_eq!(PerformanceSettings::read_from(&path).unwrap(), PerformanceSettings::default());
    }

    /// Settings kept in a folder of the person's own, with a link to them:
    /// a change goes into that file and the link stays. One whose file isn't
    /// there now (a disk not mounted yet) is left alone.
    #[test]
    fn linked_settings_stay_linked() {
        let dir = crate::test_dir::new("performance-");
        let (path, kept) = (dir.path().join("performance.json"), dir.path().join("dotfiles/performance.json"));
        std::os::unix::fs::symlink("dotfiles/performance.json", &path).unwrap();
        assert!(PerformanceSettings::read_from(&path).is_err());
        assert!(PerformanceSettings::change_in(&path, |s| s.enabled = true).is_err());
        assert!(!kept.exists());
        std::fs::create_dir(kept.parent().unwrap()).unwrap();
        std::fs::write(&kept, r#"{"background_nice": 7}"#).unwrap();
        PerformanceSettings::change_in(&path, |s| s.enabled = true).unwrap();
        assert!(std::fs::symlink_metadata(&path).unwrap().is_symlink());
        let s = PerformanceSettings::read_from(&kept).unwrap();
        assert!(s.enabled && s.background_nice == 7);
        // Led to another file while a change is made: what was read of the
        // first isn't written into that one, nor into the first.
        let (other, link) = (dir.path().join("other.json"), dir.path().join("new-link"));
        std::fs::write(&other, r#"{"background_nice": 9}"#).unwrap();
        std::os::unix::fs::symlink(&other, &link).unwrap();
        let turned = PerformanceSettings::change_in(&path, |s| {
            s.enabled = false;
            std::fs::rename(&link, &path).unwrap();
        });
        assert!(turned.is_err());
        assert!(PerformanceSettings::read_from(&kept).unwrap().enabled);
        assert_eq!(std::fs::read_to_string(&other).unwrap(), r#"{"background_nice": 9}"#);
        // Nor where the folder is a link that leads to another one by then.
        let (folder, link) = (dir.path().join("olo"), dir.path().join("another-link"));
        for (name, nice) in [("one", 7), ("two", 9)] {
            std::fs::create_dir(dir.path().join(name)).unwrap();
            std::fs::write(dir.path().join(name).join("performance.json"), format!(r#"{{"background_nice": {nice}}}"#)).unwrap();
        }
        std::os::unix::fs::symlink("one", &folder).unwrap();
        std::os::unix::fs::symlink("two", &link).unwrap();
        let path = folder.join("performance.json");
        PerformanceSettings::change_in(&path, |s| s.enabled = true).unwrap();
        let turned = PerformanceSettings::change_in(&path, |s| {
            s.enabled = false;
            std::fs::rename(&link, &folder).unwrap();
        });
        assert!(turned.is_err());
        let now = |names: [&str; 2]| names.map(|name| PerformanceSettings::read_from(&dir.path().join(name).join("performance.json")).unwrap()).map(|s| (s.enabled, s.background_nice));
        assert_eq!(now(["one", "two"]), [(true, 7), (false, 9)]);
        // Nor is a change that asks for what the first says already taken for
        // done, though nothing is to be written: the other says otherwise.
        let lead_to = |name: &str| {
            std::os::unix::fs::symlink(name, &link).unwrap();
            std::fs::rename(&link, &folder).unwrap();
        };
        lead_to("one");
        let turned = PerformanceSettings::change_in(&path, |s| {
            s.enabled = true;
            lead_to("two");
        });
        assert!(turned.is_err());
        // The first folder is moved and the link follows it, while another
        // folder takes its old name: the change goes where it was read.
        lead_to("one");
        PerformanceSettings::change_in(&path, |s| {
            s.background_nice = 8;
            std::fs::rename(dir.path().join("one"), dir.path().join("saved")).unwrap();
            std::fs::rename(dir.path().join("two"), dir.path().join("one")).unwrap();
            lead_to("saved");
        })
        .unwrap();
        assert_eq!(now(["saved", "one"]), [(true, 8), (false, 9)]);
        // Another folder's file leads to this same one, but changes made
        // there wait for that folder's lock: one that began here isn't made.
        std::fs::remove_file(dir.path().join("one/performance.json")).unwrap();
        std::os::unix::fs::symlink("../saved/performance.json", dir.path().join("one/performance.json")).unwrap();
        let turned = PerformanceSettings::change_in(&path, |s| {
            s.background_nice = 9;
            lead_to("one");
        });
        assert!(turned.is_err());
        assert_eq!(now(["saved", "one"]), [(true, 8); 2]);

        // Two names can still have the same inode. A save replaces only
        // the first name and would leave Preferences reading the other.
        let (first, second, path) = (dir.path().join("first"), dir.path().join("second"), dir.path().join("linked.json"));
        std::fs::write(&first, r#"{"background_nice": 7}"#).unwrap();
        std::fs::hard_link(&first, &second).unwrap();
        std::os::unix::fs::symlink(&first, &path).unwrap();
        let changed = PerformanceSettings::change_in(&path, |s| {
            s.background_nice = 8;
            std::os::unix::fs::symlink(&second, &link).unwrap();
            std::fs::rename(&link, &path).unwrap();
        });
        assert!(changed.is_err());
        for file in [&first, &second] {
            assert_eq!(PerformanceSettings::read_from(file).unwrap().background_nice, 7);
        }
    }

    #[test]
    fn a_settings_save_cannot_write_the_migration_stamp_over_the_settings() {
        let dir = crate::test_dir::new("performance-");
        let settings = dir.path().join("performance.json");
        let stamp = settings.with_extension("migrations");
        let before = r#"{"background_nice": 7}"#;
        std::fs::write(&stamp, before).unwrap();
        std::os::unix::fs::symlink(&stamp, &settings).unwrap();
        assert!(PerformanceSettings::change_in(&settings, |s| s.background_nice = 8).is_err());
        assert_eq!(std::fs::read_to_string(&settings).unwrap(), before);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn supervisor_readers_do_not_wait_for_a_writer_on_a_stray_pipe() {
        use std::{
            ffi::CString,
            path::Path,
            process::Command,
            time::{Duration, Instant},
        };

        const TEST: &str = "performance::tests::supervisor_readers_do_not_wait_for_a_writer_on_a_stray_pipe";
        let run = test_invocation::Invocation { marker: "OLO_TEST_PERFORMANCE_FIFO", test: TEST, args: &["--exact", TEST] };
        if run.is_child() {
            assert!(PerformanceSettings::read_from(Path::new("pipe.json")).is_err());
            assert!(PerformanceSettings::read_from(Path::new("performance.json")).unwrap().enabled);
            assert!(!SupervisorState::load_from(Path::new("olo-supervisor.json")).running);
            return;
        }
        let dir = crate::test_dir::new("supervisor-pipes-");
        for name in ["pipe.json", "performance.migrations", "olo-supervisor.json"] {
            let path = CString::new(dir.path().join(name).as_os_str().as_encoded_bytes()).unwrap();
            // SAFETY: the private test path is terminated and lives through mkfifo.
            assert_eq!(unsafe { libc::mkfifo(path.as_ptr(), 0o600) }, 0);
        }
        std::fs::write(dir.path().join("performance.json"), r#"{"enabled":true}"#).unwrap();
        let mut child = run.prepare(Command::new(std::env::current_exe().unwrap()).current_dir(dir.path())).spawn().unwrap();
        assert!(test_child::wait(&mut child, Instant::now() + Duration::from_secs(4)).success());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_settings_save_never_locks_the_same_file_twice() {
        use std::{
            os::unix::fs::symlink,
            process::Command,
            time::{Duration, Instant},
        };
        const TEST: &str = "performance::tests::a_settings_save_never_locks_the_same_file_twice";
        let run = test_invocation::Invocation { marker: "OLO_TEST_PERFORMANCE_LOCK", test: TEST, args: &["--exact", TEST] };
        let cases = ["hard", "link", "reverse", "dangling"];
        if run.is_child() {
            for name in cases {
                let path = std::path::Path::new(name).join("performance.json");
                assert!(PerformanceSettings::change_in(&path, |s| s.background_nice = 8).is_err(), "{name}");
            }
            return;
        }
        let dir = crate::test_dir::new("performance-");
        let before = r#"{"background_nice": 7}"#;
        for name in cases {
            let folder = dir.path().join(name);
            std::fs::create_dir(&folder).unwrap();
            let (settings, lock) = (folder.join("performance.json"), folder.join("performance.lock"));
            std::fs::write(&settings, before).unwrap();
            match name {
                "hard" => std::fs::hard_link(&settings, &lock).unwrap(),
                "link" => symlink(&settings, &lock).unwrap(),
                "reverse" => {
                    std::fs::rename(&settings, &lock).unwrap();
                    symlink(&lock, &settings).unwrap();
                }
                _ => symlink("missing", &lock).unwrap(),
            }
        }
        // The parent owns the folder. A blocked flock dies with the child.
        let mut child = run.prepare(Command::new(std::env::current_exe().unwrap()).current_dir(dir.path())).spawn().unwrap();
        assert!(test_child::wait(&mut child, Instant::now() + Duration::from_secs(10)).success());
        for name in cases {
            assert_eq!(std::fs::read_to_string(dir.path().join(name).join("performance.json")).unwrap(), before);
        }
        assert!(!dir.path().join("dangling/missing").exists());
    }

    /// The settings' file is saved by an editor, or goes, while a change is
    /// made to what it said before. The change is refused, also one that
    /// asks for nothing new, and what the editor saved stays.
    #[test]
    fn a_change_that_another_save_overtook_isnt_made() {
        for linked in [false, true] {
            for (nice, asked) in [(8, "something"), (7, "nothing")] {
                for saved in ["a new file", "the same file", "none"] {
                    let dir = crate::test_dir::new("performance-");
                    let (path, kept) = (dir.path().join("performance.json"), dir.path().join("kept.json"));
                    let file = if linked { &kept } else { &path };
                    std::fs::write(file, r#"{"background_nice": 7}"#).unwrap();
                    if linked {
                        std::os::unix::fs::symlink(&kept, &path).unwrap();
                    }
                    let theirs = r#"{"background_nice": 7, "enabled": true}"#;
                    let overtaken = PerformanceSettings::change_in(&path, |s| {
                        s.background_nice = nice;
                        match saved {
                            "a new file" => {
                                std::fs::write(dir.path().join("new"), theirs).unwrap();
                                std::fs::rename(dir.path().join("new"), file).unwrap();
                            }
                            "the same file" => std::fs::write(file, theirs).unwrap(),
                            _ => std::fs::remove_file(file).unwrap(),
                        }
                    });
                    let now = std::fs::read_to_string(file).ok();
                    assert_eq!((overtaken.is_err(), now.as_deref()), (true, (saved != "none").then_some(theirs)), "{linked} {asked} {saved}");
                }
            }
        }
    }

    /// Two programs change the same settings at once, one by a link and one
    /// by the folder that the link leads to. The second waits for the first,
    /// and both changes are there.
    #[test]
    fn changes_made_by_two_paths_are_both_kept() {
        use std::os::unix::fs::MetadataExt as _;
        let dir = crate::test_dir::new("performance-");
        let (path, kept) = (dir.path().join("performance.json"), dir.path().join("dotfiles/performance.json"));
        std::fs::create_dir(kept.parent().unwrap()).unwrap();
        std::fs::write(&kept, r#"{"background_nice": 7}"#).unwrap();
        std::os::unix::fs::symlink(&kept, &path).unwrap();
        for (first, second) in [(&path, &kept), (&kept, &path)] {
            PerformanceSettings::change_in(&kept, |s| (s.enabled, s.background_nice) = (false, 7)).unwrap();
            let mut other = None;
            PerformanceSettings::change_in(first, |s| {
                s.background_nice = 8;
                let file = format!(":{} ", std::fs::metadata(&kept).unwrap().ino());
                let second = second.clone();
                let other = other.insert(std::thread::spawn(move || PerformanceSettings::change_in(&second, |s| s.enabled = true)));
                // (Until it waits, or is done, not having waited.)
                let waits = || std::fs::read_to_string("/proc/locks").unwrap().lines().any(|l| l.contains("-> FLOCK") && l.contains(&file));
                while !other.is_finished() && !waits() {
                    std::thread::yield_now();
                }
            })
            .unwrap();
            other.unwrap().join().unwrap().unwrap();
            let s = PerformanceSettings::read_from(&path).unwrap();
            assert_eq!((s.enabled, s.background_nice), (true, 8));
        }
    }

    /// Links planted under the names the files were once written by before
    /// they took their place: what they lead to is neither followed nor
    /// emptied, and they stay.
    #[test]
    fn a_save_follows_no_link_beside_it() {
        let dir = crate::test_dir::new("performance-");
        let (settings, state) = (dir.path().join("performance.json"), dir.path().join("olo-supervisor.json"));
        let theirs = dir.path().join("theirs");
        std::fs::write(&theirs, "theirs").unwrap();
        let planted = [format!("performance.json.{}.new", std::process::id()), "performance.migrations.new".into(), "olo-supervisor.json.new".into()].map(|name| dir.path().join(name));
        for link in &planted {
            std::os::unix::fs::symlink(&theirs, link).unwrap();
        }
        PerformanceSettings::change_in(&settings, |s| s.enabled = true).unwrap();
        SupervisorState { running: true, ..Default::default() }.save_to(&state).unwrap();
        assert!(PerformanceSettings::read_from(&settings).unwrap().enabled && SupervisorState::read_from(&state).running);
        assert_eq!(std::fs::read_to_string(&theirs).unwrap(), "theirs");
        assert!(planted.iter().all(|link| std::fs::read_link(link).unwrap() == theirs));
    }

    /// The supervisor crashed and its pid is another program's now: it isn't
    /// taken to be running. A file from before the start was written tells
    /// by the pid alone.
    #[test]
    fn a_crashed_supervisors_pid_used_again_is_not_the_supervisor() {
        let dir = crate::test_dir::new("performance-");
        let path = dir.path().join("olo-supervisor.json");
        let me = std::process::id();
        let start = crate::program::started(me as i32).unwrap().unwrap();
        let written = |start: u64| {
            SupervisorState { running: true, pid: me, start, ..Default::default() }.save_to(&path).unwrap();
            SupervisorState::load_from(&path).running
        };
        assert!(written(start));
        assert!(!written(start - 1), "started before it was");
        std::fs::write(&path, format!(r#"{{"running": true, "pid": {me}}}"#)).unwrap();
        assert!(SupervisorState::load_from(&path).running, "an earlier Olo's file");
    }
}
