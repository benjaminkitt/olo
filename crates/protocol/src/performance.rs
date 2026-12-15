//! Preferences ▸ Performance (`performance.json` in Olo's config folder)
//! and what the supervisor (`olo-supervisor`) makes of it, published for
//! Deskbar, Activity Monitor and agents (`olo-supervisor.json` in the
//! runtime folder). The supervisor keeps the desktop responsive: builds
//! and other background work lowered, the active window's app favoured
//! (Olo itself is never lowered), and a watch for stuck processes, leaks,
//! memory that threatens the system, and zombies, each found from several
//! signals with its evidence. Off by default.

use serde::{Deserialize, Serialize};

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

/// The background work that goes in the session's background group
/// (`PerformanceSettings::background_memory`), of the names the person
/// has down as background work: compilers and linkers, by their own
/// name. Never what starts them (cargo, make, ninja, a shell), a cache's
/// server or a language server: those start programs someone is waiting
/// for (a window, a server an editor asks) or are waited on themselves,
/// and what a process starts is born in its group. What a compiler
/// starts (a driver's passes, its linker) is background work too; a
/// program that runs what it built is not here for that (rustdoc runs
/// a crate's examples as tests: a person's own code would be born in
/// the group).
pub const COMPILERS: &[&str] = &[
    "rustc",
    "clippy-driver",
    "cc1",
    "cc1plus",
    "cc1obj",
    "lto1",
    "lto-wrapper",
    "collect2",
    "cc",
    "c++",
    "gcc",
    "g++",
    "clang",
    "clang++",
    "ld",
    "ld.lld",
    "ld.bfd",
    "ld.gold",
    "lld",
    "rust-lld",
    "mold",
    // (mold as a compiler's driver starts it, `cc -fuse-ld=mold`: the
    // name it runs under is the link's it was found by.)
    "ld.mold",
    "wasm-ld",
    "as",
];

/// Work that's background by its name: builds and compilers (every one
/// of `COMPILERS`: a name left out here is never put in the group by
/// its name, as Rust's own linker and gcc's link driver weren't until
/// 2026-11-21), indexers, package managers.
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
    /// changed it).
    pub background: Vec<String>,
    /// Compilers and linkers get only the memory that is to be had for
    /// nothing: the supervisor puts them (`COMPILERS`, of `background`)
    /// in the session's background group, whose allowance follows what
    /// is free and what cache nobody is using, so that what a build
    /// needs comes out of its own cache and memory first
    /// (`olo_system::background`). With `priorities`, and only in a
    /// session Olo's login divided (`olo_system::session_groups`). Off
    /// as it comes.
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
        std::fs::read_to_string(Self::migration_stamp_for(path)).ok().and_then(|s| s.trim().parse().ok()).unwrap_or(0)
    }

    fn write_stamp(path: &std::path::Path, level: u8) {
        let stamp = Self::migration_stamp_for(path);
        if let Some(dir) = stamp.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        let tmp = stamp.with_extension("migrations.new");
        if std::fs::write(&tmp, format!("{level}\n")).is_ok() {
            let _ = std::fs::rename(tmp, stamp);
        }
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

    pub fn load_from(path: &std::path::Path) -> PerformanceSettings {
        let stamp = Self::read_stamp(path);
        std::fs::read_to_string(path).ok().and_then(|t| Self::from_json_with_stamp(&t, stamp).ok()).unwrap_or_default()
    }

    pub fn load() -> PerformanceSettings {
        Self::load_from(&Self::path())
    }

    pub fn save_to(&self, path: &std::path::Path) -> std::io::Result<()> {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let tmp = path.with_extension("json.new");
        std::fs::write(&tmp, serde_json::to_string_pretty(self).unwrap_or_default())?;
        std::fs::rename(tmp, path)?;
        Self::write_stamp(path, self.background_migrated.max(BACKGROUND_MIGRATION));
        Ok(())
    }

    /// Write them (atomically: readers never see half a file).
    pub fn save(&self) -> std::io::Result<()> {
        self.save_to(&Self::path())
    }

    /// Whether `name` (or `command`) is on the ignore list.
    pub fn ignores(&self, name: &str, command: &str) -> bool {
        self.ignored.iter().any(|i| !i.is_empty() && (i == name || command.contains(i.as_str())))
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
        "olo-session" | "olo-deskbar" | "olo-wlproxy" | "olo-termd" | "olo-terminal" | "olo-rex" => Some(SHELL_NICE),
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

/// A process the supervisor lowered, and how.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Lowered {
    pub pid: i32,
    pub name: String,
    pub why: String,
    pub nice_before: i32,
    pub nice: i32,
    /// "batch" or "normal".
    pub policy: String,
    /// "idle" or "normal".
    pub io: String,
    /// The person's own manager's unit it runs in, lowered whole
    /// (`CPUWeight=idle`) with it: a build run as a service.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unit: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct LogEntry {
    /// Seconds since the epoch.
    pub at: u64,
    pub text: String,
}

/// What the supervisor is doing, for everyone to read.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct SupervisorState {
    pub running: bool,
    /// The supervisor's process: one that has gone (it crashed) left a
    /// file that is no longer true, read as off.
    pub pid: u32,
    /// The process favoured (the active window's app), if any.
    pub favoured: Option<(i32, String)>,
    pub findings: Vec<Finding>,
    pub lowered: Vec<Lowered>,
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
        Self::path_under(&std::env::var_os("XDG_RUNTIME_DIR").map(std::path::PathBuf::from).unwrap_or_else(std::env::temp_dir))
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

impl SupervisorState {
    pub fn path() -> std::path::PathBuf {
        let dir = std::env::var_os("XDG_RUNTIME_DIR").map(std::path::PathBuf::from).unwrap_or_else(std::env::temp_dir);
        dir.join("olo-supervisor.json")
    }

    /// What it published, if its process is still there (else off).
    pub fn load() -> SupervisorState {
        let s = Self::read();
        if s.pid == 0 || std::path::Path::new("/proc").join(s.pid.to_string()).exists() { s } else { SupervisorState { log: s.log, ..Default::default() } }
    }

    /// The file as it is, whoever wrote it (the supervisor itself,
    /// taking over from the one before it).
    pub fn read() -> SupervisorState {
        std::fs::read_to_string(Self::path()).ok().and_then(|t| serde_json::from_str(&t).ok()).unwrap_or_default()
    }

    pub fn save(&self) -> std::io::Result<()> {
        let path = Self::path();
        let tmp = path.with_extension("json.new");
        std::fs::write(&tmp, serde_json::to_string(self).unwrap_or_default())?;
        std::fs::rename(tmp, path)
    }

    pub fn urgent(&self) -> usize {
        self.findings.iter().filter(|f| f.urgent).count()
    }
}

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

    /// A compiler or linker goes in the background group by its name
    /// only where that name is background work too.
    #[test]
    fn every_compiler_is_background_work_as_it_comes() {
        let missing: Vec<_> = COMPILERS.iter().filter(|c| !BACKGROUND.contains(c)).collect();
        assert!(missing.is_empty(), "{missing:?}");
        let s = PerformanceSettings::default();
        // (mold run by a compiler's driver, and Rust's own linker.)
        assert!(["ld.mold", "rust-lld", "collect2"].iter().all(|n| COMPILERS.contains(n) && s.background.iter().any(|b| b == n)));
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
        opted_out.save_to(&path).unwrap();
        // Simulate an older Deskbar loading and resaving without `background_migrated`.
        let old_rewritten = serde_json::json!({ "enabled": false, "background": opted_out.background }).to_string();
        std::fs::write(&path, old_rewritten).unwrap();
        let reloaded = PerformanceSettings::load_from(&path);
        assert!(!reloaded.background.iter().any(|b| b == "jato"), "explicit opt-out must survive an old-schema rewrite");
    }
}
