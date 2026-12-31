//! What Activity Monitor measures, read from /proc and /sys on a worker
//! thread at the update interval (never on the UI thread): CPU (total,
//! by kind of time, per core, each core's frequency and governor), memory
//! and swap (with zram and every /proc/meminfo field), pressure stall
//! information, each disk's and network interface's traffic, every GPU
//! (gpus.rs: Asahi's, amdgpu's, Intel's xe, NVIDIA's), the battery, every
//! temperature, power and fan sensor (the Mac's SMC included), the
//! kernel's tunables, and processes (with their parents, priorities and
//! I/O) and network connections while someone looks at them.

use std::{
    collections::{BTreeMap, HashMap},
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

use olo_kit::style;
use olo_system::procs::{Before, Known, gpu_clients, processes, socket_owners, traffic};
pub use olo_system::procs::{GpuClient, Proc, users};
use olo_theme::Hue;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub enum Unit {
    Percent,
    Bytes,
    /// Bytes per second.
    Rate,
    Count,
    PerSecond,
    Watts,
    Celsius,
    Rpm,
    Megahertz,
    /// A load average (runnable tasks).
    Load,
}

impl Unit {
    pub fn format(self, v: f64) -> String {
        match self {
            Unit::Percent => style::percent(v, 1),
            Unit::Bytes => olo_kit::files::format_size(v.max(0.0) as u64),
            Unit::Rate => olo_kit::files::format_rate(v),
            Unit::Count => style::fixed(v, 0),
            Unit::PerSecond => olo_kit::tr!("{}/s", style::fixed(v, 0)),
            Unit::Watts => olo_kit::tr!("{} W", style::fixed(v, 1)),
            Unit::Celsius => format!("{} °C", style::fixed(v, 1)),
            Unit::Rpm => olo_kit::tr!("{} rpm", style::fixed(v, 0)),
            Unit::Megahertz => olo_kit::tr!("{} MHz", style::fixed(v, 0)),
            Unit::Load => style::fixed(v, 2),
        }
    }
}

/// What a source is about (the sections and the graph menus group by it).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Group {
    Main,
    Cpus,
    Frequencies,
    Disks,
    Network,
    Gpu,
    Pressure,
    Sensors,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Source {
    pub key: String,
    pub name: String,
    pub unit: Unit,
    /// Its line and swatch: one of the look's hues.
    pub color: Hue,
    /// A fixed top of the scale; None scales to what the graph shows.
    pub max: Option<f64>,
    pub group: Group,
}

impl Source {
    /// The window keeps the original names from both samplers. Rebuild
    /// the translated labels when it receives sources or changes language.
    pub fn show_name(&mut self, original: &str) {
        use olo_kit::words::{lookup, tr, tr_keyed};

        self.name = match self.group {
            Group::Main | Group::Pressure => lookup(original).unwrap_or(original).to_owned(),
            Group::Cpus | Group::Frequencies => {
                let core = self.group == Group::Cpus;
                let Some(n) = self.key.strip_prefix(if core { "cpu" } else { "freq" }).and_then(|n| n.parse::<usize>().ok()).and_then(|n| n.checked_add(1)) else { return };
                if core { olo_kit::tr!("CPU {}", n) } else { olo_kit::tr!("CPU {} frequency", n) }
            }
            // Live and example labels differ, but their keys both contain
            // the exact device name, including any colons in it.
            Group::Disks | Group::Network => {
                let Some((device, reading)) = self.key.split_once(':').and_then(|(_, rest)| rest.rsplit_once(':')) else { return };
                let label = match (self.group, reading) {
                    (Group::Disks, "read") => tr_keyed("Disk Read", "Read"),
                    (Group::Disks, "write") => tr_keyed("Disk Written", "Written"),
                    (Group::Disks, "busy") => tr("Busy"),
                    (Group::Network, "rx") => tr_keyed("Network In", "In"),
                    (Group::Network, "tx") => tr_keyed("Network Out", "Out"),
                    _ => return,
                };
                format!("{device} · {label}")
            }
            Group::Gpu => {
                let Some((model, reading)) = original.rsplit_once(" · ") else { return };
                let label = match reading {
                    "Busy" => tr("Busy"),
                    "Jobs" => tr("Jobs"),
                    "Power" => tr_keyed("Electrical Power", "Power"),
                    "Render" => tr("Render"),
                    "Media" => tr("Media"),
                    "Clock" => tr_keyed("GPU Clock", "Clock"),
                    "Graphics" => tr("Graphics"),
                    "Encoder" => tr("Encoder"),
                    "Decoder" => tr("Decoder"),
                    "Temperature" => tr("Temperature"),
                    "Memory" => tr("Memory"),
                    _ => return,
                };
                format!("{model} · {label}")
            }
            // Preserve the distinction between NVMe’s “Composite” and
            // a driver label of “temperature” for both sensor layouts.
            Group::Sensors => return,
        };
    }

    pub(super) fn display_name(&self, route: crate::Route) -> String {
        // The example and its comparison use the same short captions.
        if route == crate::Route::Example
            && matches!(self.group, Group::Main | Group::Gpu | Group::Sensors)
            && let Some(series) = crate::example::example_series(&self.key)
        {
            return olo_kit::words::tr(series.name).to_owned();
        }
        if self.group == Group::Sensors { self.sensor_label(false) } else { self.name.clone() }
    }

    // A sensor card already names the quantity. Shorten only labels we
    // generated, keeping driver labels and duplicate sensor numbers intact.
    pub(super) fn sensor_label(&self, compact: bool) -> String {
        use olo_kit::words::{tr, tr_keyed};

        let Some(chip) = self.key.strip_prefix("hwmon:").and_then(|s| s.split(':').next()) else { return self.name.clone() };
        let (name, number) = match self.name.rsplit_once(' ') {
            Some((s, n)) if n.parse::<usize>().is_ok() => (s, &self.name[s.len()..]),
            _ => (self.name.as_str(), ""),
        };
        let quantity = || match self.unit {
            Unit::Celsius => tr("Temperature"),
            Unit::Watts => tr_keyed("Electrical Power", "Power"),
            _ => tr("Fans"),
        };
        let label = match (chip, name) {
            ("nvme", "Composite") => (if compact { "SSD" } else { tr("SSD temperature") }).to_owned(),
            ("macsmc_battery", _) if compact => tr("Battery").to_owned(),
            ("macsmc_battery", _) if self.unit == Unit::Watts => tr("Battery power").to_owned(),
            ("macsmc_battery", _) => format!("{} · {}", tr("Battery"), quantity()),
            ("tas2764" | "tas2770", _) if compact => olo_kit::tr!("Speaker amp {}", "").trim_end().to_owned(),
            ("tas2764" | "tas2770", _) => olo_kit::tr!("Speaker amp {}", quantity()),
            _ => return self.name.clone(),
        };
        format!("{label}{number}")
    }
}

/// A network connection (TCP or UDP, v4 or v6).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Connection {
    pub proto: String,
    pub local: String,
    pub remote: String,
    pub state: String,
    /// Who has it open, if that can be seen.
    pub pid: Option<i32>,
    pub process: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Zram {
    pub name: String,
    pub algorithm: String,
    /// What is stored, as it was and as it is compressed, and the memory
    /// it takes in all.
    pub original: u64,
    pub compressed: u64,
    pub used: u64,
    pub disk_size: u64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Pressure {
    pub resource: String,
    /// Some tasks stalled: the share of the last 10, 60, 300 seconds.
    pub some: [f64; 3],
    /// All of them at once (not for the CPU).
    pub full: Option<[f64; 3]>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Disk {
    pub name: String,
    pub model: String,
    pub size: u64,
    pub rotational: bool,
    pub removable: bool,
    /// Requests each second, and how long one takes (ms).
    pub iops: f64,
    pub latency_ms: f64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Interface {
    pub name: String,
    pub up: bool,
    pub mac: String,
    pub mtu: u64,
    pub addresses: Vec<String>,
    pub received: u64,
    pub sent: u64,
    pub errors: u64,
    pub drops: u64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Battery {
    pub status: String,
    pub capacity: f64,
    pub health: String,
    pub cycles: u64,
    /// Watt-hours now, when full, and when new.
    pub energy: f64,
    pub full: f64,
    pub design: f64,
    pub watts: f64,
    pub volts: f64,
    pub model: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Gpu {
    /// Its series' names start so: "gpu" (the first), "gpu1", …
    #[serde(default)]
    pub prefix: String,
    pub driver: String,
    pub name: String,
    pub memory_used: u64,
    pub memory_limit: u64,
    pub jobs: u64,
    /// Asleep (runtime-suspended): nothing is using it, and it isn't asked.
    #[serde(default)]
    pub asleep: bool,
    /// The driver gave no readings and the card didn't report sleep.
    #[serde(default)]
    pub unavailable: bool,
}

impl Gpu {
    /// Use one reading for the card and the eight series sent to the graphs.
    fn nvidia(&mut self, device: &Path, bus: &str) -> [f64; 8] {
        match crate::gpus::nvidia_now(device, bus) {
            Some(n) => {
                (self.memory_used, self.memory_limit) = (n.memory_used, n.memory_total);
                [n.total(), n.busy, n.encode, n.decode, n.watts, n.celsius, n.mhz, n.memory_used as f64]
            }
            None if crate::gpus::asleep(device) => {
                self.asleep = true;
                [0.0, 0.0, 0.0, 0.0, 0.0, f64::NAN, 0.0, 0.0]
            }
            None => {
                self.unavailable = true;
                [f64::NAN; 8]
            }
        }
    }
}

/// A cpufreq policy: cores that change frequency together (a cluster:
/// Apple's efficiency and performance cores).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Policy {
    pub id: usize,
    pub cores: Vec<usize>,
    pub governor: String,
    pub governors: Vec<String>,
    /// MHz.
    pub min: f64,
    pub max: f64,
    pub now: f64,
}

/// A CPU idle state (cpuidle): how much of all cores' time was spent in
/// it since the last sample.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct IdleState {
    pub name: String,
    pub what: String,
    /// Of all cores' time (%).
    pub share: f64,
    /// How long waking from it takes (µs).
    pub latency_us: u64,
}

/// An NVMe controller and its health log (None: it needs full access).
pub type Health = (String, Option<crate::smart::Health>);

/// A mounted file system.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Volume {
    pub mount: String,
    pub device: String,
    pub kind: String,
    /// Bytes in all and free; None for a network or FUSE file system
    /// (asking those can hang).
    pub size: Option<u64>,
    pub free: Option<u64>,
    pub read_only: bool,
}

/// Who keeps the fans (Olo's `olo-fans`, if it's here) and how, and
/// whether the processor was held back for heat.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Cooling {
    /// The fan profile chosen (`/etc/olo/fans`: "cool-1", "cool-2" or
    /// "cool-3", Olo's Cool, Cooler and Coolest, or "auto", the
    /// firmware's own curve); empty where there's no such choice.
    pub profile: String,
    /// The level the service holds the fans at ("auto": left to the
    /// firmware; "3" to "7"; "full-speed"), and what asked for it;
    /// empty: Cool isn't chosen, or isn't in force (`amiss`).
    pub level: String,
    pub why: String,
    /// Why a chosen Cool isn't what the fans are doing, for people ("the
    /// fan service isn't running", "the fans can't be set until the
    /// computer's next start"); empty: it is.
    #[serde(default)]
    pub amiss: String,
    /// How often the processor's package was throttled for heat since
    /// the computer started, and for how long in all (None: the
    /// processor doesn't say).
    pub throttled: Option<u64>,
    pub throttled_ms: Option<u64>,
}

/// The fans' keeper as `olo_system::fans` finds it (the one reader of
/// the service's files: what Preferences ▸ Power and Olo Doctor go by).
/// A service that's running and has said nothing holds "auto": this
/// read the missing line as "isn't running" once, of a service that was
/// (Ben, 2026-11-12).
fn fan_state(state: Option<&olo_system::fans::State>) -> (String, String, String, String) {
    let Some(state) = state.filter(|s| s.installed || matches!(s.level(), Some((olo_system::fans::STUCK, _)))) else { return Default::default() };
    let (level, why) = state.level().map(|(l, w)| (l.to_owned(), w.to_owned())).unwrap_or_default();
    // (Fans left on Olo's curve by a service that has stopped: said so,
    // on any profile.)
    let amiss = if level == olo_system::fans::STUCK { (!state.running).then_some(olo_system::fans::Amiss::Stopped) } else { state.amiss() };
    (state.profile.word().to_owned(), level, why, amiss.map(|a| a.words().to_owned()).unwrap_or_default())
}

fn cooling() -> Cooling {
    let (profile, level, why, amiss) = fan_state(olo_system::fans::look(&olo_system::fans::Places::here()).as_ref());
    let count = |name: &str| read(format!("/sys/devices/system/cpu/cpu0/thermal_throttle/{name}")).trim().parse().ok();
    Cooling { profile, level, why, amiss, throttled: count("package_throttle_count"), throttled_ms: count("package_throttle_total_time_ms") }
}

/// What isn't a series: the machine, and the state of things now.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct System {
    /// The fans' keeper and the processor's throttling.
    #[serde(default)]
    pub cooling: Cooling,
    pub host: String,
    pub kernel: String,
    pub model: String,
    pub uptime: f64,
    /// When it started (seconds since 1970).
    pub boot: u64,
    pub load: [f64; 3],
    pub cores: usize,
    pub policies: Vec<Policy>,
    /// What the CPU is ("Apple M2 Pro", or the device tree's names).
    pub cpu_model: String,
    pub memory: Vec<(String, u64)>,
    pub zram: Vec<Zram>,
    pub pressure: Vec<Pressure>,
    pub disks: Vec<Disk>,
    pub interfaces: Vec<Interface>,
    pub battery: Option<Battery>,
    /// Every GPU, the one the computer started on first.
    #[serde(default)]
    pub gpus: Vec<Gpu>,
    /// The kernel's tunables Olo shows (sysctl name, value).
    pub tunables: Vec<(String, String)>,
    pub open_files: (u64, u64),
    pub volumes: Vec<Volume>,
    pub idle_states: Vec<IdleState>,
    /// Each NVMe controller's health log (None: it needs full access).
    pub health: Vec<Health>,
    /// Who uses the GPU (while the GPU section shows).
    pub gpu_clients: Option<Vec<GpuClient>>,
    /// Whether this was measured with full access (as root).
    pub privileged: bool,
}

#[derive(Default, Serialize, Deserialize)]
pub struct Sample {
    /// When (seconds since the sampler started).
    pub at: f64,
    /// One value per source, in order (NaN until it can be known, e.g. a
    /// rate's first sample).
    #[serde(with = "nan_as_null")]
    pub values: Vec<f64>,
    pub system: Box<System>,
    pub processes: Option<Vec<Proc>>,
    pub connections: Option<Vec<Connection>>,
}

/// NaN (not known yet) as JSON's null, which serde_json can't read back
/// into an f64.
mod nan_as_null {
    use serde::{Deserialize, Deserializer, Serializer, ser::SerializeSeq};

    pub fn serialize<S: Serializer>(v: &[f64], s: S) -> Result<S::Ok, S::Error> {
        let mut seq = s.serialize_seq(Some(v.len()))?;
        for x in v {
            seq.serialize_element(&x.is_finite().then_some(*x))?;
        }
        seq.end()
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<Vec<f64>, D::Error> {
        Ok(Vec::<Option<f64>>::deserialize(d)?.into_iter().map(|x| x.unwrap_or(f64::NAN)).collect())
    }
}

/// What the sampler is asked for, shared with its thread (or sent to the
/// privileged helper's).
#[derive(Clone, Default)]
pub struct Control {
    pub interval_ms: Arc<AtomicU64>,
    pub want_processes: Arc<AtomicBool>,
    pub want_connections: Arc<AtomicBool>,
    pub want_gpu_clients: Arc<AtomicBool>,
    /// Stop sampling here (the helper measures instead).
    pub paused: Arc<AtomicBool>,
    /// The owner closed its view while its host is still running.
    pub stopped: Arc<AtomicBool>,
}

/// [`Control`]'s settings as a value (what the helper is sent).
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct Wants {
    pub interval_ms: u64,
    pub processes: bool,
    pub connections: bool,
    pub gpu_clients: bool,
}

impl Control {
    pub fn new(interval_ms: u64) -> Control {
        let c = Control::default();
        c.interval_ms.store(interval_ms, Ordering::Relaxed);
        c
    }

    pub fn wants(&self) -> Wants {
        Wants {
            interval_ms: self.interval_ms.load(Ordering::Relaxed),
            processes: self.want_processes.load(Ordering::Relaxed),
            connections: self.want_connections.load(Ordering::Relaxed),
            gpu_clients: self.want_gpu_clients.load(Ordering::Relaxed),
        }
    }

    pub fn set(&self, w: Wants) {
        self.interval_ms.store(w.interval_ms, Ordering::Relaxed);
        self.want_processes.store(w.processes, Ordering::Relaxed);
        self.want_connections.store(w.connections, Ordering::Relaxed);
        self.want_gpu_clients.store(w.gpu_clients, Ordering::Relaxed);
    }
}

fn read(path: impl AsRef<Path>) -> String {
    std::fs::read_to_string(path).unwrap_or_default()
}

fn num(s: &str) -> u64 {
    s.trim().parse().unwrap_or(0)
}

/// Colours for many sources of a kind (CPUs, sensors), in turn.
const SPREAD: [Hue; 10] = [Hue::Blue, Hue::Red, Hue::Green, Hue::Orange, Hue::Purple, Hue::Teal, Hue::Brown, Hue::Pink, Hue::Yellow, Hue::Gray];

/// The kernel tunables shown under System: (name, what it does).
pub const TUNABLES: &[(&str, &str)] = &[
    ("vm.swappiness", "How readily memory is swapped out (0 to 200)"),
    ("vm.vfs_cache_pressure", "How readily file metadata caches are freed"),
    ("vm.dirty_ratio", "Memory that may wait to be written before writers wait (%)"),
    ("vm.dirty_background_ratio", "Memory that may wait before writing starts (%)"),
    ("vm.overcommit_memory", "Memory overcommit (0 guess, 1 always, 2 never)"),
    ("vm.page-cluster", "Pages read from swap at once (2ⁿ)"),
    ("vm.min_free_kbytes", "Memory kept free (KB)"),
    ("kernel.sched_autogroup_enabled", "Group a session’s tasks for fairness"),
    ("kernel.pid_max", "The highest process ID"),
    ("kernel.threads-max", "The most threads at once"),
    ("fs.file-max", "The most open files at once"),
    ("fs.inotify.max_user_watches", "Files a user may watch for changes"),
    ("net.core.somaxconn", "Connections waiting to be accepted, at most"),
    ("net.ipv4.tcp_congestion_control", "TCP congestion control"),
];

pub fn tunable_description(key: &str) -> &'static str {
    TUNABLES.iter().find(|(name, _)| *name == key).map_or("", |(_, description)| olo_kit::words::tr(description))
}

pub fn sysctl_path(name: &str) -> PathBuf {
    Path::new("/proc/sys").join(name.replace('.', "/"))
}

/// A sensor in /sys/class/hwmon.
struct Sensor {
    path: PathBuf,
    /// Multiply the raw reading by this.
    scale: f64,
    /// The AMD card that owns this sensor, if any.
    card: Option<usize>,
}

struct Card<'a> {
    gpu: &'a crate::gpus::Probe,
    /// Keep the series even if the driver later hides its memory counters.
    memory: bool,
}

struct Devices<'a> {
    cards: Vec<Card<'a>>,
    sensors: Vec<Sensor>,
}

/// Everything the machine can report, found once at start.
struct Probe<'a> {
    sources: Vec<Source>,
    /// The processors there are, by the kernel's numbers: one that is
    /// offline is missing, and the others keep theirs.
    cpus: Vec<usize>,
    devices: Devices<'a>,
    battery: Option<PathBuf>,
    /// Where each of those that says it says how fast it runs.
    freq: Vec<(usize, PathBuf)>,
    disks: Vec<String>,
    interfaces: Vec<String>,
}

/// Network interfaces worth showing: not loopback or virtual bridges.
fn interfaces() -> Vec<String> {
    let mut v: Vec<String> = std::fs::read_dir("/sys/class/net")
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|n| n != "lo" && !n.starts_with("veth") && !n.starts_with("docker") && !n.starts_with("virbr"))
        .collect();
    v.sort();
    v
}

fn probe(gpus: &[crate::gpus::Probe]) -> Probe<'_> {
    use olo_kit::words::en;

    let mut sources = Vec::new();
    let mut add = |key: &str, name: &str, unit: Unit, color: Hue, max: Option<f64>, group: Group| {
        sources.push(Source { key: key.into(), name: name.into(), unit, color, max, group });
    };
    let mem_total = mem_kb(&read("/proc/meminfo"), "MemTotal:") as f64 * 1024.0;
    let swap_total = mem_kb(&read("/proc/meminfo"), "SwapTotal:") as f64 * 1024.0;
    add("cpu", en("CPU usage"), Unit::Percent, Hue::Blue, Some(100.0), Group::Main);
    add("cpu-user", en("User time"), Unit::Percent, Hue::Green, Some(100.0), Group::Main);
    add("cpu-system", en("System time"), Unit::Percent, Hue::Red, Some(100.0), Group::Main);
    add("cpu-iowait", en("Waiting for I/O"), Unit::Percent, Hue::Orange, Some(100.0), Group::Main);
    add("memory", en("Used memory"), Unit::Bytes, Hue::Red, Some(mem_total), Group::Main);
    add("cached", en("Cached memory"), Unit::Bytes, Hue::Green, Some(mem_total), Group::Main);
    add("swap", en("Swap space"), Unit::Bytes, Hue::Orange, Some(swap_total.max(1.0)), Group::Main);
    add("net-rx", en("Network receive"), Unit::Rate, Hue::Teal, None, Group::Main);
    add("net-tx", en("Network send"), Unit::Rate, Hue::Purple, None, Group::Main);
    add("disk-read", en("Disk read"), Unit::Rate, Hue::Brown, None, Group::Main);
    add("disk-write", en("Disk write"), Unit::Rate, Hue::Pink, None, Group::Main);
    add("faults", en("Page faults"), Unit::PerSecond, Hue::Yellow, None, Group::Main);
    add("switches", en("Context switches"), Unit::PerSecond, Hue::Gray, None, Group::Main);
    add("interrupts", en("Interrupts"), Unit::PerSecond, Hue::Teal, None, Group::Main);
    add("processes", en("Processes"), Unit::Count, Hue::Red, None, Group::Main);
    add("threads", en("Threads"), Unit::Count, Hue::Blue, None, Group::Main);
    add("load", en("Load average"), Unit::Load, Hue::Purple, None, Group::Main);

    let cpus: Vec<usize> = cpu_lines(&read("/proc/stat")).into_keys().flatten().collect();
    let freq: Vec<(usize, PathBuf)> = cpus.iter().map(|&n| (n, PathBuf::from(format!("/sys/devices/system/cpu/cpu{n}/cpufreq/scaling_cur_freq")))).filter(|(_, p)| p.exists()).collect();
    if !freq.is_empty() {
        add("cpu-freq", en("CPU frequency"), Unit::Megahertz, Hue::Orange, None, Group::Main);
    }
    let battery = std::fs::read_dir("/sys/class/power_supply")
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| e.path())
        .find(|p| read(p.join("type")).trim() == "Battery" && p.join("capacity").exists() && read(p.join("scope")).trim() != "Device");
    if battery.is_some() {
        add("battery", en("Battery charge"), Unit::Percent, Hue::Green, Some(100.0), Group::Main);
        add("battery-power", en("Battery power"), Unit::Watts, Hue::Yellow, None, Group::Main);
    }

    // (Each by its own number, from 1: Preferences and Doctor say the same
    // ones, `olo_system::cores::activity_numbers`.)
    for &n in &cpus {
        add(&format!("cpu{n}"), &format!("CPU {}", n + 1), Unit::Percent, SPREAD[n % SPREAD.len()], Some(100.0), Group::Cpus);
    }
    for (n, _) in &freq {
        add(&format!("freq{n}"), &olo_kit::en!("CPU {} frequency", n + 1), Unit::Megahertz, SPREAD[n % SPREAD.len()], None, Group::Frequencies);
    }
    for (res, name, hue) in [("cpu", "CPU pressure", Hue::Blue), ("memory", "Memory pressure", Hue::Red), ("io", "I/O pressure", Hue::Orange)] {
        if Path::new("/proc/pressure").join(res).exists() {
            add(&format!("psi-{res}"), en(name), Unit::Percent, hue, Some(100.0), Group::Pressure);
        }
    }
    for (res, name, hue) in [("memory", "Memory stalled (all)", Hue::Purple), ("io", "I/O stalled (all)", Hue::Brown)] {
        if Path::new("/proc/pressure").join(res).exists() {
            add(&format!("psi-{res}-full"), en(name), Unit::Percent, hue, Some(100.0), Group::Pressure);
        }
    }

    // Whole physical disks (not partitions, loop or RAM devices; zram is
    // in Memory).
    let mut disks: Vec<String> = std::fs::read_dir("/sys/block")
        .into_iter()
        .flatten()
        .flatten()
        .filter(|e| e.path().join("device").exists())
        // Not a controller's own tiny namespaces (Apple's SSD has two).
        .filter(|e| num(&read(e.path().join("size"))) * 512 >= 1 << 30)
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .collect();
    disks.sort();
    for (i, d) in disks.iter().enumerate() {
        add(&format!("disk:{d}:read"), &format!("{d} · Read"), Unit::Rate, SPREAD[(2 * i) % SPREAD.len()], None, Group::Disks);
        add(&format!("disk:{d}:write"), &format!("{d} · Written"), Unit::Rate, SPREAD[(2 * i + 1) % SPREAD.len()], None, Group::Disks);
        add(&format!("disk:{d}:busy"), &format!("{d} · {}", en("Busy")), Unit::Percent, SPREAD[(2 * i + 2) % SPREAD.len()], Some(100.0), Group::Disks);
    }
    let ifaces = interfaces();
    for (i, n) in ifaces.iter().enumerate() {
        add(&format!("net:{n}:rx"), &format!("{n} · In"), Unit::Rate, SPREAD[(2 * i + 5) % SPREAD.len()], None, Group::Network);
        add(&format!("net:{n}:tx"), &format!("{n} · Out"), Unit::Rate, SPREAD[(2 * i + 6) % SPREAD.len()], None, Group::Network);
    }
    let devices = probe_devices(gpus, &olo_system::fans::Places::here().hwmon(), &mut sources);
    Probe { sources, cpus, devices, battery, freq, disks, interfaces: ifaces }
}

fn probe_devices<'a>(gpus: &'a [crate::gpus::Probe], hwmon: &Path, sources: &mut Vec<Source>) -> Devices<'a> {
    use olo_kit::words::en;

    let mut add = |key: &str, name: &str, unit: Unit, color: Hue, max: Option<f64>, group: Group| {
        sources.push(Source { key: key.into(), name: name.into(), unit, color, max, group });
    };
    let mut cards = Vec::with_capacity(gpus.len());
    let several = gpus.len() > 1;
    for g in gpus {
        use crate::gpus::Kind;
        let x = &g.prefix;
        let gpu = if several { g.name.as_str() } else { "GPU" };
        let label = |what: &str| format!("{gpu} · {what}");
        add(&format!("{x}-busy"), &label(en("Busy")), Unit::Percent, Hue::Purple, Some(100.0), Group::Gpu);
        match &g.kind {
            Kind::Agx => {
                add(&format!("{x}-jobs"), &label(en("Jobs")), Unit::PerSecond, Hue::Teal, None, Group::Gpu);
                add(&format!("{x}-power"), &label("Power"), Unit::Watts, Hue::Orange, None, Group::Gpu);
            }
            // (A GPU of several engines: "busy" is its busiest, and each
            // is a series of its own.)
            Kind::Xe { gts } => {
                if gts.len() > 1 {
                    add(&format!("{x}-render"), &label(en("Render")), Unit::Percent, Hue::Purple, Some(100.0), Group::Gpu);
                    add(&format!("{x}-media"), &label(en("Media")), Unit::Percent, Hue::Teal, Some(100.0), Group::Gpu);
                }
                add(&format!("{x}-freq"), &label("Clock"), Unit::Megahertz, Hue::Blue, None, Group::Gpu);
            }
            Kind::Nvidia { .. } => {
                add(&format!("{x}-render"), &label(en("Graphics")), Unit::Percent, Hue::Purple, Some(100.0), Group::Gpu);
                add(&format!("{x}-encode"), &label(en("Encoder")), Unit::Percent, Hue::Orange, Some(100.0), Group::Gpu);
                add(&format!("{x}-decode"), &label(en("Decoder")), Unit::Percent, Hue::Teal, Some(100.0), Group::Gpu);
                add(&format!("{x}-power"), &label("Power"), Unit::Watts, Hue::Orange, None, Group::Gpu);
                add(&format!("{x}-temp"), &label(en("Temperature")), Unit::Celsius, Hue::Red, None, Group::Gpu);
                add(&format!("{x}-freq"), &label("Clock"), Unit::Megahertz, Hue::Blue, None, Group::Gpu);
            }
            Kind::Amd => {}
        }
        let memory = matches!(g.kind, Kind::Agx | Kind::Nvidia { .. }) || g.device.join("mem_info_vram_used").exists();
        cards.push(Card { gpu: g, memory });
        if memory {
            add(&format!("{x}-memory"), &label(en("Memory")), Unit::Bytes, Hue::Red, None, Group::Gpu);
        }
    }

    let mut sensors = Vec::new();
    let mut hwmons: Vec<PathBuf> = std::fs::read_dir(hwmon).into_iter().flatten().flatten().map(|e| e.path()).collect();
    hwmons.sort_by_key(|h| h.file_name().and_then(|n| n.to_str()?.strip_prefix("hwmon")?.parse::<u32>().ok()).unwrap_or(u32::MAX));
    let mut seen: HashMap<String, usize> = HashMap::new();
    for h in hwmons {
        let chip = read(h.join("name")).trim().to_owned();
        // Several GPUs can use the same driver. Match the device behind the hwmon link.
        let dir = h.canonicalize().unwrap_or_else(|_| h.clone());
        let link = dir.join("device").canonicalize().ok();
        let owner = link.as_deref().or_else(|| dir.parent().filter(|p| p.ends_with("hwmon"))?.parent());
        let card = gpus.iter().position(|g| matches!(g.kind, crate::gpus::Kind::Amd) && Some(g.device.as_path()) == owner);
        let mut inputs: Vec<PathBuf> =
            std::fs::read_dir(&dir).into_iter().flatten().flatten().map(|e| e.path()).filter(|p| p.file_name().is_some_and(|n| n.to_string_lossy().ends_with("_input"))).collect();
        inputs.sort();
        for input in inputs {
            let file = input.file_name().unwrap_or_default().to_string_lossy().into_owned();
            let stem = file.trim_end_matches("_input");
            let (unit, scale) = if stem.starts_with("temp") {
                (Unit::Celsius, 0.001)
            } else if stem.starts_with("power") {
                (Unit::Watts, 0.000_001)
            } else if stem.starts_with("fan") {
                (Unit::Rpm, 1.0)
            } else {
                continue;
            };
            let label = read(h.join(format!("{stem}_label"))).trim().to_owned();
            let mut name = sensor_name(&chip, stem, &label);
            // Several chips of a kind (speaker amps) report the same names.
            // Another driver's “Composite” is distinct from the SSD reading.
            let display = if chip == "nvme" && name == "Composite" { "SSD temperature" } else { name.as_str() };
            let n = seen.entry(display.to_owned()).or_default();
            *n += 1;
            if *n > 1 {
                name = format!("{name} {n}");
            }
            let key = format!("hwmon:{chip}:{}:{stem}", h.file_name().unwrap_or_default().to_string_lossy());
            let color = SPREAD[sensors.len() % SPREAD.len()];
            sources.push(Source { key, name, unit, color, max: None, group: Group::Sensors });
            sensors.push(Sensor { path: input, scale, card });
        }
    }
    Devices { cards, sensors }
}

/// Name a sensor by its driver label or chip. Keep the standard NVMe
/// label until the window picks its language.
fn sensor_name(chip: &str, stem: &str, label: &str) -> String {
    let kind = if stem.starts_with("temp") {
        "temperature"
    } else if stem.starts_with("power") {
        "power"
    } else {
        "fan"
    };
    match chip {
        "nvme" if label == "Composite" || label.is_empty() => "Composite".into(),
        "nvme" => format!("SSD {label}"),
        "macsmc_battery" => format!("Battery {kind}"),
        "tas2764" | "tas2770" => olo_kit::en!("Speaker amp {}", kind),
        _ if !label.is_empty() => label.into(),
        _ => format!("{chip} {stem}"),
    }
}

fn mem_kb(meminfo: &str, key: &str) -> u64 {
    meminfo.lines().find_map(|l| l.strip_prefix(key)).and_then(|v| v.split_whitespace().next()).map_or(0, num)
}

/// Counters that become rates.
#[derive(Default, Clone)]
struct Counters {
    cpu: CpuLines,
    rx: u64,
    tx: u64,
    read: u64,
    written: u64,
    faults: u64,
    switches: u64,
    interrupts: u64,
    /// Per disk: sectors read, written, ms busy, requests, ms waiting.
    disks: HashMap<String, [u64; 5]>,
    /// Per interface: bytes in, out.
    ifaces: HashMap<String, (u64, u64)>,
    /// Per GPU (by prefix): Asahi's busy nanoseconds and jobs.
    gpu_busy_ns: HashMap<String, u64>,
    gpu_jobs: HashMap<String, u64>,
    /// Per xe GT: its idle milliseconds so far.
    gt_idle: HashMap<PathBuf, u64>,
    /// Per process: (utime + stime) ticks, and bytes read and written.
    ticks: HashMap<i32, u64>,
    io: HashMap<i32, (u64, u64)>,
    /// Per GPU client (by device and client id): engine nanoseconds, or
    /// engine cycles and the cycles there were (xe).
    gpu_busy: HashMap<(u64, u64), (u64, u64)>,
    /// Per TCP socket (by inode): bytes sent and received, for processes'
    /// network rates; None until a first look.
    sockets: Option<HashMap<u64, (u64, u64)>>,
    /// Per idle state (by its index): µs spent in it, all cores.
    idle: Vec<u64>,
}

/// A CPU line of /proc/stat: busy, total, and the kinds of time.
#[derive(Debug, Default, Clone, Copy, PartialEq)]
struct CpuTimes {
    busy: u64,
    total: u64,
    user: u64,
    system: u64,
    iowait: u64,
}

/// Each processor's line by its number, and by None that of them all.
type CpuLines = BTreeMap<Option<usize>, CpuTimes>;

fn cpu_lines(stat: &str) -> CpuLines {
    stat.lines()
        .filter_map(|l| {
            let (which, rest) = l.strip_prefix("cpu")?.split_once(' ')?;
            let which = if which.is_empty() { None } else { Some(which.parse().ok()?) };
            let f: Vec<u64> = rest.split_whitespace().map(num).collect();
            let g = |i: usize| f.get(i).copied().unwrap_or(0);
            let total: u64 = f.iter().take(8).sum();
            let idle = g(3) + g(4);
            Some((which, CpuTimes { busy: total - idle.min(total), total, user: g(0) + g(1), system: g(2) + g(5) + g(6), iowait: g(4) }))
        })
        .collect()
}

/// How much of processor `which`'s time between two looks went to `kind`,
/// in %. NaN for one that wasn't there at both.
fn cpu_share(now: &CpuLines, before: Option<&CpuLines>, which: Option<usize>, kind: fn(&CpuTimes) -> u64) -> f64 {
    let (Some(now), Some(before)) = (now.get(&which), before.and_then(|lines| lines.get(&which))) else { return f64::NAN };
    let all = now.total.saturating_sub(before.total);
    if all == 0 { 0.0 } else { kind(now).saturating_sub(kind(before)) as f64 / all as f64 * 100.0 }
}

/// `\040`-style escapes in /proc/self/mounts.
fn unescape(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'\\' && i + 3 < b.len() && b[i + 1..i + 4].iter().all(|d| (b'0'..=b'7').contains(d)) {
            out.push((b[i + 1] - b'0') * 64 + (b[i + 2] - b'0') * 8 + (b[i + 3] - b'0'));
            i += 4;
        } else {
            out.push(b[i]);
            i += 1;
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// File systems on devices and the network (not the kernel's own: proc,
/// sysfs, cgroups, tmpfs), one a device (Fedora mounts one btrfs at / and
/// /home: it is listed once, at both).
fn volumes(mounts: &str) -> Vec<Volume> {
    let network = ["nfs", "nfs4", "cifs", "smb3", "sshfs", "9p", "ceph", "glusterfs", "davfs"];
    let mut out: Vec<Volume> = Vec::new();
    for l in mounts.lines() {
        let f: Vec<&str> = l.split_whitespace().collect();
        if f.len() < 4 {
            continue;
        }
        let (device, mount, kind) = (unescape(f[0]), unescape(f[1]), f[2]);
        let remote = network.contains(&kind) || kind.starts_with("fuse");
        if !device.starts_with("/dev/") && !remote {
            continue;
        }
        if device.starts_with("/dev/loop") || mount.starts_with("/var/lib/snapd") {
            continue;
        }
        if let Some(v) = out.iter_mut().find(|v| v.device == device) {
            v.mount = format!("{}, {mount}", v.mount);
            continue;
        }
        let (size, free) = if remote { (None, None) } else { statvfs(&mount).map_or((None, None), |(s, f)| (Some(s), Some(f))) };
        out.push(Volume { mount, device, kind: kind.into(), size, free, read_only: f[3].split(',').any(|o| o == "ro") });
    }
    out
}

/// A file system's size and what is free of it for users.
fn statvfs(path: &str) -> Option<(u64, u64)> {
    let c = std::ffi::CString::new(path).ok()?;
    let mut st: libc::statvfs = unsafe { std::mem::zeroed() };
    // SAFETY: a NUL-terminated path and a statvfs to fill.
    if unsafe { libc::statvfs(c.as_ptr(), &mut st) } != 0 {
        return None;
    }
    let frag = st.f_frsize as u64;
    Some((st.f_blocks as u64 * frag, st.f_bavail as u64 * frag))
}

/// "1.2.3.4:80" from /proc/net's hex for v4 or v6.
pub fn socket_address(hex: &str) -> String {
    let Some((addr, port)) = hex.split_once(':') else { return hex.into() };
    let port = u16::from_str_radix(port, 16).unwrap_or(0);
    let bytes: Vec<u8> = (0..addr.len() / 2).filter_map(|i| u8::from_str_radix(&addr[2 * i..2 * i + 2], 16).ok()).collect();
    match bytes.len() {
        4 => format!("{}.{}.{}.{}:{port}", bytes[3], bytes[2], bytes[1], bytes[0]),
        16 => {
            // Four little-endian words.
            let mut b = [0u8; 16];
            for w in 0..4 {
                for k in 0..4 {
                    b[w * 4 + k] = bytes[w * 4 + 3 - k];
                }
            }
            let ip = std::net::Ipv6Addr::from(b);
            match ip.to_ipv4_mapped() {
                Some(v4) => format!("{v4}:{port}"),
                None => format!("[{ip}]:{port}"),
            }
        }
        _ => hex.into(),
    }
}

fn tcp_state(code: &str) -> &'static str {
    match code {
        "01" => "Established",
        "02" => "SYN sent",
        "03" => "SYN received",
        "04" => "FIN wait 1",
        "05" => "FIN wait 2",
        "06" => "Time wait",
        "07" => "Closed",
        "08" => "Close wait",
        "09" => "Last ACK",
        "0A" => "Listening",
        "0B" => "Closing",
        _ => "",
    }
}

/// TCP's state by number (netlink's), as the list says it.
fn tcp_state_of(n: u8) -> &'static str {
    tcp_state(&format!("{n:02X}"))
}

fn endpoint((ip, port): (std::net::IpAddr, u16)) -> String {
    match ip {
        std::net::IpAddr::V6(v6) => format!("[{v6}]:{port}"),
        v4 => format!("{v4}:{port}"),
    }
}

/// Every connection from netlink's sockets (`netdiag::sockets`), with
/// who has it.
fn connections_of(sockets: &[crate::netdiag::Socket], owner: &HashMap<u64, i32>, procs: &[Proc]) -> Vec<Connection> {
    let names: HashMap<i32, &str> = procs.iter().map(|p| (p.pid, p.name.as_str())).collect();
    sockets
        .iter()
        .map(|s| {
            let pid = owner.get(&s.inode).copied();
            let state = if s.tcp {
                tcp_state_of(s.state)
            } else if s.state == 7 {
                ""
            } else {
                "Connected"
            };
            Connection {
                proto: if s.tcp { "TCP" } else { "UDP" }.into(),
                local: endpoint(s.local),
                remote: endpoint(s.remote),
                state: state.into(),
                pid,
                process: pid.and_then(|p| names.get(&p).map(|n| (*n).to_owned())).unwrap_or_default(),
            }
        })
        .collect()
}

/// Each interface's counters: from netlink, else /proc/net/dev.
fn links() -> Vec<crate::netdiag::Link> {
    if let Ok(l) = crate::netdiag::interfaces() {
        return l;
    }
    read("/proc/net/dev")
        .lines()
        .skip(2)
        .filter_map(|l| {
            let (iface, rest) = l.split_once(':')?;
            let f: Vec<u64> = rest.split_whitespace().map(num).collect();
            let g = |i: usize| f.get(i).copied().unwrap_or(0);
            Some(crate::netdiag::Link { name: iface.trim().to_owned(), received: g(0), sent: g(8), errors: g(2) + g(10), drops: g(3) + g(11) })
        })
        .collect()
}

/// Every connection read from /proc/net, if netlink can't be had.
fn connections(procs: &[Proc]) -> Vec<Connection> {
    let (owner, _) = socket_owners(procs);
    let names: HashMap<i32, &str> = procs.iter().map(|p| (p.pid, p.name.as_str())).collect();
    let mut out = Vec::new();
    for (file, proto) in [("tcp", "TCP"), ("tcp6", "TCP"), ("udp", "UDP"), ("udp6", "UDP")] {
        for l in read(format!("/proc/net/{file}")).lines().skip(1) {
            let f: Vec<&str> = l.split_whitespace().collect();
            if f.len() < 10 {
                continue;
            }
            let inode: u64 = f[9].parse().unwrap_or(0);
            let pid = owner.get(&inode).copied();
            let state = if proto == "UDP" { if f[3] == "07" { "" } else { "Connected" } } else { tcp_state(f[3]) };
            out.push(Connection {
                proto: proto.into(),
                local: socket_address(f[1]),
                remote: socket_address(f[2]),
                state: state.into(),
                pid,
                process: pid.and_then(|p| names.get(&p).map(|n| (*n).to_owned())).unwrap_or_default(),
            });
        }
    }
    out
}

/// Each interface's addresses (getifaddrs).
fn addresses() -> HashMap<String, Vec<String>> {
    let mut out: HashMap<String, Vec<String>> = HashMap::new();
    let mut head: *mut libc::ifaddrs = std::ptr::null_mut();
    // SAFETY: getifaddrs fills `head` with a list we free below.
    if unsafe { libc::getifaddrs(&mut head) } != 0 {
        return out;
    }
    let mut cur = head;
    while !cur.is_null() {
        // SAFETY: `cur` is a node of the list getifaddrs gave.
        let ifa = unsafe { &*cur };
        cur = ifa.ifa_next;
        if ifa.ifa_addr.is_null() || ifa.ifa_name.is_null() {
            continue;
        }
        // SAFETY: a NUL-terminated name from the kernel.
        let name = unsafe { std::ffi::CStr::from_ptr(ifa.ifa_name) }.to_string_lossy().into_owned();
        // SAFETY: the address's family says which struct it is.
        let family = unsafe { (*ifa.ifa_addr).sa_family } as i32;
        let text = match family {
            libc::AF_INET => {
                // SAFETY: an AF_INET address is a sockaddr_in.
                let a = unsafe { &*(ifa.ifa_addr as *const libc::sockaddr_in) };
                Some(std::net::Ipv4Addr::from(u32::from_be(a.sin_addr.s_addr)).to_string())
            }
            libc::AF_INET6 => {
                // SAFETY: an AF_INET6 address is a sockaddr_in6.
                let a = unsafe { &*(ifa.ifa_addr as *const libc::sockaddr_in6) };
                Some(std::net::Ipv6Addr::from(a.sin6_addr.s6_addr).to_string())
            }
            _ => None,
        };
        if let Some(t) = text {
            out.entry(name).or_default().push(t);
        }
    }
    // SAFETY: the list getifaddrs made.
    unsafe { libc::freeifaddrs(head) };
    out
}

/// "some avg10=0.02 avg60=… total=…" lines of a pressure file.
fn pressure(text: &str) -> (Option<[f64; 3]>, Option<[f64; 3]>) {
    let line = |kind: &str| {
        let l = text.lines().find(|l| l.starts_with(kind))?;
        let v = |k: &str| l.split_whitespace().find_map(|f| f.strip_prefix(k)).and_then(|v| v.parse::<f64>().ok()).unwrap_or(0.0);
        Some([v("avg10="), v("avg60="), v("avg300=")])
    };
    (line("some"), line("full"))
}

fn policies() -> Vec<Policy> {
    let mut v: Vec<Policy> = std::fs::read_dir("/sys/devices/system/cpu/cpufreq")
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|e| {
            let id = e.file_name().to_str()?.strip_prefix("policy")?.parse().ok()?;
            let d = e.path();
            let khz = |f: &str| num(&read(d.join(f))) as f64 / 1000.0;
            Some(Policy {
                id,
                cores: read(d.join("related_cpus")).split_whitespace().filter_map(|c| c.parse().ok()).collect(),
                governor: read(d.join("scaling_governor")).trim().into(),
                governors: read(d.join("scaling_available_governors")).split_whitespace().map(str::to_owned).collect(),
                min: khz("cpuinfo_min_freq"),
                max: khz("cpuinfo_max_freq"),
                now: khz("scaling_cur_freq"),
            })
        })
        .collect();
    v.sort_by_key(|p| p.id);
    v
}

/// Apple's chip, from the machine's name ("M2 Max" in "MacBook Pro
/// (16-inch, M2 Max, 2023)").
pub fn apple_chip(model: &str) -> Option<String> {
    let words: Vec<&str> = model.split([',', '(', ')']).map(str::trim).collect();
    words.into_iter().find(|w| w.len() >= 2 && w.starts_with('M') && w[1..].chars().next().is_some_and(|c| c.is_ascii_digit())).map(str::to_owned)
}

/// The CPU's name: /proc/cpuinfo's model name, else (Apple's) the chip
/// and its kinds of core, from the device tree ("Apple M2 Max: 4
/// Blizzard and 8 Avalanche cores").
fn cpu_model() -> String {
    let info = read("/proc/cpuinfo");
    if let Some(m) = info.lines().find_map(|l| l.strip_prefix("model name").and_then(|r| r.split_once(':')).map(|(_, v)| v.trim().to_owned())) {
        return m;
    }
    let mut kinds: Vec<(String, usize)> = Vec::new();
    let mut nodes: Vec<PathBuf> =
        std::fs::read_dir("/sys/firmware/devicetree/base/cpus").into_iter().flatten().flatten().filter(|e| e.file_name().to_string_lossy().starts_with("cpu@")).map(|e| e.path()).collect();
    nodes.sort();
    for n in nodes {
        let c = read(n.join("compatible"));
        if let Some(first) = c.split('\0').next().filter(|s| !s.is_empty()) {
            let mut name = first.split_once(',').map_or(first, |(_, n)| n).to_owned();
            if let Some(f) = name.get_mut(0..1) {
                f.make_ascii_uppercase();
            }
            match kinds.iter_mut().find(|(k, _)| *k == name) {
                Some((_, count)) => *count += 1,
                None => kinds.push((name, 1)),
            }
        }
    }
    let cores = kinds.iter().map(|(k, n)| format!("{n} {k}")).collect::<Vec<_>>().join(" and ");
    match apple_chip(&machine_model()) {
        Some(chip) if !cores.is_empty() => format!("Apple {chip}: {cores} cores"),
        Some(chip) => format!("Apple {chip}"),
        None => cores,
    }
}

/// The machine's name, as the device tree or DMI says.
fn machine_model() -> String {
    let dt = read("/sys/firmware/devicetree/base/model").trim_end_matches('\0').trim().to_owned();
    if !dt.is_empty() {
        return dt;
    }
    let vendor = read("/sys/class/dmi/id/sys_vendor").trim().to_owned();
    let product = read("/sys/class/dmi/id/product_name").trim().to_owned();
    [vendor, product].into_iter().filter(|s| !s.is_empty()).collect::<Vec<_>>().join(" ")
}

/// What isn't a series, read now.
fn system(probe: &Probe<'_>, mi: &str, static_disks: &[Disk], disk_rates: &HashMap<String, (f64, f64)>, links: &[crate::netdiag::Link]) -> System {
    let mut s = System {
        // SAFETY: geteuid has no preconditions.
        privileged: unsafe { libc::geteuid() } == 0,
        host: read("/proc/sys/kernel/hostname").trim().into(),
        kernel: read("/proc/sys/kernel/osrelease").trim().into(),
        model: machine_model(),
        uptime: read("/proc/uptime").split_whitespace().next().and_then(|v| v.parse().ok()).unwrap_or(0.0),
        boot: read("/proc/stat").lines().find_map(|l| l.strip_prefix("btime ")).map_or(0, num),
        cores: probe.cpus.len(),
        ..Default::default()
    };
    let load: Vec<f64> = read("/proc/loadavg").split_whitespace().take(3).filter_map(|v| v.parse().ok()).collect();
    if load.len() == 3 {
        s.load = [load[0], load[1], load[2]];
    }
    s.policies = policies();
    s.cpu_model = cpu_model();
    s.memory = mi
        .lines()
        .filter_map(|l| {
            let (k, v) = l.split_once(':')?;
            let kb = v.split_whitespace().next()?.parse::<u64>().ok()?;
            Some((k.trim().to_owned(), if v.contains("kB") { kb * 1024 } else { kb }))
        })
        .collect();
    for e in std::fs::read_dir("/sys/block").into_iter().flatten().flatten() {
        let name = e.file_name().to_string_lossy().into_owned();
        if !name.starts_with("zram") {
            continue;
        }
        let mm: Vec<u64> = read(e.path().join("mm_stat")).split_whitespace().map(num).collect();
        let algorithm = read(e.path().join("comp_algorithm")).split_whitespace().find(|a| a.starts_with('[')).map(|a| a.trim_matches(['[', ']']).to_owned()).unwrap_or_default();
        s.zram.push(Zram {
            name,
            algorithm,
            original: mm.first().copied().unwrap_or(0),
            compressed: mm.get(1).copied().unwrap_or(0),
            used: mm.get(2).copied().unwrap_or(0),
            disk_size: num(&read(e.path().join("disksize"))),
        });
    }
    for res in ["cpu", "memory", "io", "irq"] {
        let text = read(format!("/proc/pressure/{res}"));
        if text.is_empty() {
            continue;
        }
        let (some, full) = pressure(&text);
        // (The CPU's "full" line is all zero by definition.)
        s.pressure.push(Pressure { resource: res.into(), some: some.unwrap_or_default(), full: if res == "cpu" { None } else { full } });
    }
    s.disks = static_disks
        .iter()
        .map(|d| {
            let (iops, latency_ms) = disk_rates.get(&d.name).copied().unwrap_or_default();
            Disk { iops, latency_ms, ..d.clone() }
        })
        .collect();
    let addrs = addresses();
    for n in &probe.interfaces {
        let d = Path::new("/sys/class/net").join(n);
        let l = links.iter().find(|l| l.name == *n).cloned().unwrap_or_default();
        s.interfaces.push(Interface {
            name: n.clone(),
            up: read(d.join("operstate")).trim() == "up",
            mac: read(d.join("address")).trim().into(),
            mtu: num(&read(d.join("mtu"))),
            addresses: addrs.get(n).cloned().unwrap_or_default(),
            received: l.received,
            sent: l.sent,
            errors: l.errors,
            drops: l.drops,
        });
    }
    if let Some(b) = &probe.battery {
        let f = |k: &str| num(&read(b.join(k))) as f64;
        s.battery = Some(Battery {
            status: read(b.join("status")).trim().into(),
            capacity: f("capacity"),
            health: read(b.join("health")).trim().into(),
            cycles: f("cycle_count") as u64,
            energy: f("energy_now") / 1e6,
            full: f("energy_full") / 1e6,
            design: f("energy_full_design") / 1e6,
            watts: f("power_now") / 1e6,
            volts: f("voltage_now") / 1e6,
            model: read(b.join("model_name")).trim().into(),
        });
    }
    s.cooling = cooling();
    s.tunables = TUNABLES.iter().map(|(k, _)| ((*k).to_owned(), read(sysctl_path(k)).trim().to_owned())).filter(|(_, v)| !v.is_empty()).collect();
    let nr: Vec<u64> = read("/proc/sys/fs/file-nr").split_whitespace().map(num).collect();
    s.open_files = (nr.first().copied().unwrap_or(0), nr.get(2).copied().unwrap_or(0));
    s
}

/// The idle states the first processor has: (index, name, what it is, wake
/// latency µs).
fn idle_states(cpus: &[usize]) -> Vec<(usize, String, String, u64)> {
    let Some(first) = cpus.first() else { return Vec::new() };
    (0..16)
        .map(|i| (i, PathBuf::from(format!("/sys/devices/system/cpu/cpu{first}/cpuidle/state{i}"))))
        .take_while(|(_, d)| d.exists())
        .map(|(i, d)| (i, read(d.join("name")).trim().to_owned(), read(d.join("desc")).trim().to_owned(), num(&read(d.join("latency")))))
        .collect()
}

/// µs all cores spent in idle state `i`.
fn idle_time(cpus: &[usize], i: usize) -> u64 {
    cpus.iter().map(|c| num(&read(format!("/sys/devices/system/cpu/cpu{c}/cpuidle/state{i}/time")))).sum()
}

/// The disks' fixed facts (model, size, kind).
fn disk_facts(disks: &[String]) -> Vec<Disk> {
    disks
        .iter()
        .map(|d| {
            let b = Path::new("/sys/block").join(d);
            Disk {
                name: d.clone(),
                model: read(b.join("device/model")).trim().into(),
                size: num(&read(b.join("size"))) * 512,
                rotational: read(b.join("queue/rotational")).trim() == "1",
                removable: read(b.join("removable")).trim() == "1",
                ..Default::default()
            }
        })
        .collect()
}

impl Devices<'_> {
    /// Use the same power state for each GPU and its sensors throughout a sample.
    fn sample(&self, sample: &mut Sample, c: &mut Counters, p: Option<&Counters>, elapsed: Option<f64>) {
        use crate::gpus::Kind;

        let values = &mut sample.values;
        for card in &self.cards {
            let g = card.gpu;
            let x = &g.prefix;
            let asleep = !matches!(g.kind, Kind::Nvidia { .. }) && crate::gpus::asleep(&g.device);
            let name = match (&g.kind, apple_chip(&sample.system.model)) {
                (Kind::Agx, Some(chip)) => olo_kit::tr!("Apple {} GPU", chip),
                _ => g.name.clone(),
            };
            let mut gpu = Gpu { prefix: x.clone(), name, driver: g.driver.clone(), asleep, ..Default::default() };
            match &g.kind {
                Kind::Agx => {
                    let stats = read(g.device.join("agx_stats"));
                    let field = |k: &str| stats.lines().find_map(|l| l.strip_prefix(k)).map_or(0, num);
                    let (busy, jobs) = (field("busy_ns "), field("jobs "));
                    c.gpu_busy_ns.insert(x.clone(), busy);
                    c.gpu_jobs.insert(x.clone(), jobs);
                    values.push(match (p.and_then(|p| p.gpu_busy_ns.get(x)), elapsed) {
                        (Some(was), Some(e)) => (busy.saturating_sub(*was) as f64 / (e * 1e9) * 100.0).min(100.0),
                        _ => f64::NAN,
                    });
                    values.push(match (p.and_then(|p| p.gpu_jobs.get(x)), elapsed) {
                        (Some(was), Some(e)) => jobs.saturating_sub(*was) as f64 / e,
                        _ => f64::NAN,
                    });
                    values.push(field("power_mw ") as f64 / 1000.0);
                    let mem = read(g.device.join("gpu_memory"));
                    let field = |k: &str| mem.lines().find_map(|l| l.strip_prefix(k)).map_or(0, num);
                    gpu.jobs = jobs;
                    gpu.memory_used = field("user_resident ") + field("kernel_resident ");
                    gpu.memory_limit = field("limit ");
                    values.push(gpu.memory_used as f64);
                }
                Kind::Amd => {
                    let counter = |name: &str| if asleep { 0 } else { num(&read(g.device.join(name))) };
                    values.push(counter("gpu_busy_percent") as f64);
                    if card.memory {
                        gpu.memory_used = counter("mem_info_vram_used");
                        gpu.memory_limit = counter("mem_info_vram_total");
                        values.push(gpu.memory_used as f64);
                    }
                }
                Kind::Xe { gts } => {
                    // Busy: what of the time since it wasn't idle (a
                    // GT asleep counts as idle).
                    let mut busy = |gt: &PathBuf| {
                        let idle = crate::gpus::xe_idle_ms(gt);
                        c.gt_idle.insert(gt.clone(), idle);
                        match (p.and_then(|p| p.gt_idle.get(gt)), elapsed) {
                            (Some(was), Some(e)) => (100.0 - idle.saturating_sub(*was) as f64 / (e * 1000.0) * 100.0).clamp(0.0, 100.0),
                            _ => f64::NAN,
                        }
                    };
                    let render = gts.iter().find(|gt| crate::gpus::xe_gt_name(gt) == "render").or(gts.first());
                    let rendering = render.map_or(f64::NAN, &mut busy);
                    if gts.len() > 1 {
                        // As busy as the busier of the two, and each.
                        let media = gts.iter().find(|gt| crate::gpus::xe_gt_name(gt) == "media").or(gts.get(1));
                        let playing = media.map_or(f64::NAN, &mut busy);
                        values.extend([crate::gpus::busiest(&[rendering, playing]), rendering, playing]);
                    } else {
                        values.push(rendering);
                    }
                    values.push(render.map_or(f64::NAN, |gt| crate::gpus::xe_mhz(gt)));
                }
                Kind::Nvidia { bus } => values.extend(gpu.nvidia(&g.device, bus)),
            }
            sample.system.gpus.push(gpu);
        }
        for sensor in &self.sensors {
            if sensor.card.is_some_and(|i| sample.system.gpus[i].asleep) {
                values.push(f64::NAN);
                continue;
            }
            let raw = read(&sensor.path);
            values.push(raw.trim().parse::<f64>().map_or(f64::NAN, |v| v * sensor.scale));
        }
    }
}

/// Start sampling; `send` gets the source list once, then each sample.
pub fn start(control: Control, send_sources: impl FnOnce(Vec<Source>) + Send + 'static, send: impl Fn(Sample) + Send + 'static) {
    std::thread::Builder::new()
        .name("activity-sampler".into())
        .spawn(move || {
            let gpus = crate::gpus::find();
            let probe = probe(&gpus);
            send_sources(probe.sources.clone());
            let users = users();
            let facts = disk_facts(&probe.disks);
            // SAFETY: sysconf has no preconditions.
            let page = unsafe { libc::sysconf(libc::_SC_PAGESIZE) }.max(4096) as u64;
            // SAFETY: as above.
            let hz = unsafe { libc::sysconf(libc::_SC_CLK_TCK) }.max(1) as f64;
            let begun = Instant::now();
            let mut prev: Option<(Instant, Counters)> = None;
            let mut known = Known::default();
            let mut volumes_at: Option<(Instant, Vec<Volume>)> = None;
            // Socket inode → its process, and when every process's open
            // files were last read for it.
            let mut owners: (HashMap<u64, i32>, Option<Instant>) = (HashMap::new(), None);
            let mut health_at: Option<(Instant, Vec<Health>)> = None;
            let idle_names = idle_states(&probe.cpus);
            let mut gpu_readers = None;
            while !control.stopped.load(Ordering::Relaxed) {
                if control.paused.load(Ordering::Relaxed) {
                    // The helper samples the cards until it stops.
                    gpu_readers = None;
                    prev = None;
                    std::thread::sleep(Duration::from_millis(100));
                    continue;
                }
                gpu_readers.get_or_insert_with(|| crate::gpus::NvidiaReaders::new(&gpus));
                let now = Instant::now();
                let mut c = Counters::default();
                let mut values = Vec::with_capacity(probe.sources.len());
                let elapsed = prev.as_ref().map(|(t, _)| now.duration_since(*t).as_secs_f64().max(0.001));
                let p = prev.as_ref().map(|(_, c)| c);
                let rate = |now: u64, before: Option<u64>| match (before, elapsed) {
                    (Some(b), Some(e)) => now.saturating_sub(b) as f64 / e,
                    _ => f64::NAN,
                };

                let stat = read("/proc/stat");
                c.cpu = cpu_lines(&stat);
                let lines = c.cpu.clone();
                let share = |which: Option<usize>, kind: fn(&CpuTimes) -> u64| cpu_share(&lines, p.map(|p| &p.cpu), which, kind);
                values.push(share(None, |t| t.busy));
                values.push(share(None, |t| t.user));
                values.push(share(None, |t| t.system));
                values.push(share(None, |t| t.iowait));

                let mi = read("/proc/meminfo");
                let kb = |k| mem_kb(&mi, k) as f64 * 1024.0;
                let cached = kb("Cached:") + kb("Buffers:") + kb("SReclaimable:") - kb("Shmem:").min(kb("Cached:"));
                values.push(kb("MemTotal:") - kb("MemAvailable:"));
                values.push(cached.max(0.0));
                values.push(kb("SwapTotal:") - kb("SwapFree:"));

                let links = links();
                for l in links.iter().filter(|l| l.name != "lo") {
                    c.rx += l.received;
                    c.tx += l.sent;
                    c.ifaces.insert(l.name.clone(), (l.received, l.sent));
                }
                values.push(rate(c.rx, p.map(|p| p.rx)));
                values.push(rate(c.tx, p.map(|p| p.tx)));

                for l in read("/proc/diskstats").lines() {
                    let f: Vec<&str> = l.split_whitespace().collect();
                    if f.len() > 13 && probe.disks.iter().any(|d| d == f[2]) {
                        c.read += num(f[5]) * 512;
                        c.written += num(f[9]) * 512;
                        // Sectors read and written, ms busy, requests, ms they waited.
                        c.disks.insert(f[2].to_owned(), [num(f[5]), num(f[9]), num(f[12]), num(f[3]) + num(f[7]), num(f[6]) + num(f[10])]);
                    }
                }
                values.push(rate(c.read, p.map(|p| p.read)));
                values.push(rate(c.written, p.map(|p| p.written)));

                c.faults = read("/proc/vmstat").lines().find_map(|l| l.strip_prefix("pgfault ")).map_or(0, num);
                values.push(rate(c.faults, p.map(|p| p.faults)));
                c.switches = stat.lines().find_map(|l| l.strip_prefix("ctxt ")).map_or(0, num);
                values.push(rate(c.switches, p.map(|p| p.switches)));
                c.interrupts = stat.lines().find_map(|l| l.strip_prefix("intr ")).and_then(|r| r.split_whitespace().next()).map_or(0, num);
                values.push(rate(c.interrupts, p.map(|p| p.interrupts)));

                let mut processes = if control.want_processes.load(Ordering::Relaxed) {
                    let (no_ticks, no_io) = (HashMap::new(), HashMap::new());
                    let (t0, i0) = (p.map_or(&no_ticks, |p| &p.ticks), p.map_or(&no_io, |p| &p.io));
                    let (list, ticks, io) = processes(Before { ticks: t0, io: i0, with_io: true }, elapsed.unwrap_or(1.0), &users, page, hz, &mut known);
                    c.ticks = ticks;
                    c.io = io;
                    Some(list)
                } else {
                    None
                };
                // (How many: the list's, where it's read; /proc read
                // twice was 1.8 ms of a sample's 27.)
                let procs = match &processes {
                    Some(list) => list.len(),
                    None => std::fs::read_dir("/proc").map(|rd| rd.flatten().filter(|e| e.file_name().to_str().is_some_and(|s| s.bytes().all(|b| b.is_ascii_digit()))).count()).unwrap_or(0),
                };
                values.push(procs as f64);
                // "running/total" scheduling entities: the total is threads.
                let loadavg = read("/proc/loadavg");
                let threads = loadavg.split_whitespace().nth(3).and_then(|s| s.split_once('/')).map_or(0, |(_, t)| num(t));
                values.push(threads as f64);
                values.push(loadavg.split_whitespace().next().and_then(|v| v.parse().ok()).unwrap_or(f64::NAN));

                // (One that has gone offline since says nothing.)
                let freqs: Vec<f64> = probe.freq.iter().map(|(_, f)| read(f).trim().parse::<f64>().map_or(f64::NAN, |khz| khz / 1000.0)).collect();
                if !freqs.is_empty() {
                    let now: Vec<f64> = freqs.iter().copied().filter(|f| f.is_finite()).collect();
                    values.push(now.iter().sum::<f64>() / now.len() as f64);
                }
                if let Some(b) = &probe.battery {
                    values.push(num(&read(b.join("capacity"))) as f64);
                    values.push(num(&read(b.join("power_now"))) as f64 / 1e6);
                }
                for &n in &probe.cpus {
                    values.push(share(Some(n), |t| t.busy));
                }
                values.extend(freqs.iter().copied());
                for res in ["cpu", "memory", "io"] {
                    if Path::new("/proc/pressure").join(res).exists() {
                        values.push(pressure(&read(format!("/proc/pressure/{res}"))).0.map_or(f64::NAN, |v| v[0]));
                    }
                }
                for res in ["memory", "io"] {
                    if Path::new("/proc/pressure").join(res).exists() {
                        values.push(pressure(&read(format!("/proc/pressure/{res}"))).1.map_or(f64::NAN, |v| v[0]));
                    }
                }
                let mut disk_rates = HashMap::new();
                for d in &probe.disks {
                    let now_d = c.disks.get(d).copied().unwrap_or_default();
                    let was = p.and_then(|p| p.disks.get(d).copied());
                    values.push(rate(now_d[0] * 512, was.map(|w| w[0] * 512)));
                    values.push(rate(now_d[1] * 512, was.map(|w| w[1] * 512)));
                    values.push(match (was, elapsed) {
                        (Some(w), Some(e)) => (now_d[2].saturating_sub(w[2]) as f64 / (e * 1000.0) * 100.0).min(100.0),
                        _ => f64::NAN,
                    });
                    if let (Some(w), Some(e)) = (was, elapsed) {
                        let requests = now_d[3].saturating_sub(w[3]) as f64;
                        let waited = now_d[4].saturating_sub(w[4]) as f64;
                        disk_rates.insert(d.clone(), (requests / e, if requests > 0.0 { waited / requests } else { 0.0 }));
                    }
                }
                for n in &probe.interfaces {
                    let (rx, tx) = c.ifaces.get(n).copied().unwrap_or_default();
                    let was = p.and_then(|p| p.ifaces.get(n).copied());
                    values.push(rate(rx, was.map(|w| w.0)));
                    values.push(rate(tx, was.map(|w| w.1)));
                }
                let system = Box::new(system(&probe, &mi, &facts, &disk_rates, &links));
                let mut sample = Sample { at: now.duration_since(begun).as_secs_f64(), values, system, processes: None, connections: None };
                probe.devices.sample(&mut sample, &mut c, p, elapsed);
                debug_assert_eq!(sample.values.len(), probe.sources.len());
                let system = &mut sample.system;

                // The sockets (netlink), whose owners give each process's
                // traffic and each connection's program.
                let want_connections = control.want_connections.load(Ordering::Relaxed);
                let sockets = processes.as_ref().and_then(|_| crate::netdiag::sockets().ok());
                let mut connections = None;
                if let (Some(list), Some(sockets)) = (processes.as_mut(), &sockets) {
                    // Who has each socket: every process's open files are
                    // read again only when a socket nobody is known to
                    // have is moving bytes (or, for the list of
                    // connections, now and then): a socket keeps its owner.
                    let before = p.and_then(|p| p.sockets.as_ref());
                    let active_unknown = sockets.iter().any(|s| s.tcp && s.inode != 0 && !owners.0.contains_key(&s.inode) && before.is_some_and(|b| b.get(&s.inode) != Some(&(s.sent, s.received))));
                    let stale = want_connections && owners.1.is_none_or(|t: Instant| t.elapsed() > Duration::from_secs(5));
                    if active_unknown || stale || owners.1.is_none() {
                        owners = (socket_owners(list).0, Some(now));
                    }
                    // (Whose files can be seen: as for its disk counters.)
                    let seen: std::collections::HashSet<i32> = list.iter().filter(|p| p.read.is_some()).map(|p| p.pid).collect();
                    c.sockets = Some(traffic(list, sockets, &owners.0, &seen, before, elapsed.unwrap_or(1.0)));
                    if want_connections {
                        connections = Some(connections_of(sockets, &owners.0, list));
                    }
                }
                if want_connections && connections.is_none() {
                    connections = processes.as_deref().map(self::connections);
                }
                // Volumes every few seconds: they change rarely, and a
                // slow disk can make statvfs wait.
                if volumes_at.as_ref().is_none_or(|(t, _)| t.elapsed() > Duration::from_secs(5)) {
                    volumes_at = Some((now, volumes(&read("/proc/self/mounts"))));
                }
                system.volumes = volumes_at.as_ref().map(|(_, v)| v.clone()).unwrap_or_default();
                // Disks' health once a minute: it changes slowly.
                if health_at.as_ref().is_none_or(|(t, _)| t.elapsed() > Duration::from_secs(60)) {
                    let mut ctrls: Vec<String> = probe.disks.iter().filter_map(|d| crate::smart::controller_of(d)).collect();
                    ctrls.dedup();
                    health_at = Some((
                        now,
                        ctrls
                            .into_iter()
                            .map(|c| {
                                let h = crate::smart::read(&c).ok();
                                (c, h)
                            })
                            .collect(),
                    ));
                }
                system.health = health_at.as_ref().map(|(_, h)| h.clone()).unwrap_or_default();
                c.idle = idle_names.iter().map(|(i, ..)| idle_time(&probe.cpus, *i)).collect();
                if let (Some(p), Some(e)) = (p, elapsed) {
                    let all = e * 1e6 * probe.cpus.len().max(1) as f64;
                    system.idle_states = idle_names
                        .iter()
                        .zip(&c.idle)
                        .zip(&p.idle)
                        .map(|(((_, name, what, latency), now), was)| IdleState {
                            name: name.clone(),
                            what: what.clone(),
                            share: (now.saturating_sub(*was) as f64 / all * 100.0).min(100.0),
                            latency_us: *latency,
                        })
                        .collect();
                }
                if control.want_gpu_clients.load(Ordering::Relaxed)
                    && !gpus.is_empty()
                    && let Some(pids) = processes.as_ref().map(|list| list.iter().filter(|p| p.memory > 0).map(|p| (p.pid, p.name.clone())).collect::<Vec<(i32, String)>>())
                {
                    let before = p.map(|p| p.gpu_busy.clone()).unwrap_or_default();
                    let (clients, busy) = gpu_clients(&gpus, &pids, &before, elapsed.unwrap_or(1.0));
                    c.gpu_busy = busy;
                    // Each process's use of each GPU, for its columns.
                    if let Some(list) = processes.as_mut() {
                        let n = gpus.len();
                        for pr in list.iter_mut() {
                            pr.gpus = vec![None; n];
                        }
                        let at: HashMap<i32, usize> = list.iter().enumerate().map(|(i, pr)| (pr.pid, i)).collect();
                        for cl in &clients {
                            if let Some(&i) = at.get(&cl.pid)
                                && let Some(slot) = list[i].gpus.get_mut(cl.gpu)
                            {
                                *slot = Some(slot.unwrap_or(0.0) + cl.busy.unwrap_or(0.0));
                            }
                        }
                    }
                    system.gpu_clients = Some(clients);
                }
                sample.processes = processes;
                sample.connections = connections;
                send(sample);
                prev = Some((now, c));
                let ms = control.interval_ms.load(Ordering::Relaxed).clamp(100, 10_000);
                std::thread::sleep(Duration::from_millis(ms).saturating_sub(now.elapsed()));
            }
        })
        .expect("the sampler thread");
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn amd_samples_skip_only_the_sleeping_cards_counters_and_sensors() {
        use std::{
            fs,
            io::Write as _,
            os::{fd::AsRawFd as _, unix::fs::symlink},
        };

        let dir = crate::test_dir::new("activity-amd-");
        let root = dir.path().canonicalize().unwrap();
        let hwmon = root.join("hwmon");
        fs::create_dir(&hwmon).unwrap();
        let card = |prefix: &str, node: &str| {
            let device = root.join(prefix);
            fs::create_dir_all(device.join("power")).unwrap();
            let sensors = device.join("hwmon").join(node);
            fs::create_dir_all(&sensors).unwrap();
            symlink(&device, sensors.join("device")).unwrap();
            symlink(&sensors, hwmon.join(node)).unwrap();
            fs::write(sensors.join("name"), "amdgpu").unwrap();
            crate::gpus::Probe { device, kind: crate::gpus::Kind::Amd, prefix: prefix.into(), name: "AMD GPU".into(), driver: "amdgpu".into() }
        };
        let gpus = [card("gpu", "hwmon5"), card("gpu1", "hwmon6")];
        let first = &gpus[0].device;
        let second = &gpus[1].device;
        fs::write(second.join("power/runtime_status"), "active").unwrap();
        fs::write(second.join("gpu_busy_percent"), "8").unwrap();
        fs::write(hwmon.join("hwmon6/temp1_input"), "41000").unwrap();

        // Each pipe holds one reading. Consuming any of them during sleep
        // leaves nothing for the first sample after wake.
        let _readers = [
            (first.join("gpu_busy_percent"), 35),
            (first.join("mem_info_vram_used"), 128),
            (first.join("mem_info_vram_total"), 512),
            (hwmon.join("hwmon5/fan1_input"), 1500),
            (hwmon.join("hwmon5/power1_input"), 19_000_000),
            (hwmon.join("hwmon5/temp1_input"), 52_000),
        ]
        .map(|(path, value)| {
            let (reader, mut writer) = std::io::pipe().unwrap();
            writeln!(writer, "{value}").unwrap();
            symlink(format!("/proc/self/fd/{}", reader.as_raw_fd()), path).unwrap();
            reader
        });
        let mut sources = Vec::new();
        let devices = probe_devices(&gpus, &hwmon, &mut sources);
        let capture = |status: &str| {
            fs::write(first.join("power/runtime_status"), status).unwrap();
            let mut reading = Sample::default();
            devices.sample(&mut reading, &mut Counters::default(), None, None);
            assert_eq!(reading.values.len(), sources.len());
            serde_json::to_value(reading).unwrap()
        };
        let sleeping = capture("suspended");
        assert_eq!(sleeping["system"]["gpus"][0]["asleep"], true);
        assert_eq!(sleeping["values"], serde_json::json!([0.0, 0.0, 8.0, null, null, null, 41.0]));
        let awake = capture("active");
        let gpu = &awake["system"]["gpus"][0];
        assert_eq!(gpu["asleep"], false);
        assert_eq!(gpu["memory_used"], 128);
        assert_eq!(gpu["memory_limit"], 512);
        assert_eq!(awake["values"], serde_json::json!([35.0, 128.0, 8.0, 1500.0, 19.0, 52.0, 41.0]));

        // A disappearing counter must leave the other GPU's series in place.
        fs::remove_file(first.join("mem_info_vram_used")).unwrap();
        let later = capture("active");
        assert_eq!(later["values"][2], 8.0);
        assert_eq!(later["values"][6], 41.0);
    }

    #[test]
    fn nvidia_samples_distinguish_a_sleeping_card_from_a_failed_one() {
        let device = crate::test_dir::new("activity-gpu-");
        std::fs::create_dir(device.path().join("power")).unwrap();
        let sample = |status| {
            std::fs::write(device.path().join("power/runtime_status"), status).unwrap();
            let mut sample = Sample::default();
            let mut gpu = Gpu::default();
            sample.values.extend(gpu.nvidia(device.path(), "00000000:ff:1f.7"));
            sample.system.gpus.push(gpu);
            serde_json::to_value(sample).unwrap()
        };
        let sleeping = sample("suspended\n");
        assert_eq!(sleeping["system"]["gpus"][0]["asleep"], true);
        assert_eq!(sleeping["system"]["gpus"][0]["unavailable"], false);
        assert_eq!(sleeping["values"][0], 0.0);
        let failed = sample("error\n");
        assert_eq!(failed["system"]["gpus"][0]["asleep"], false);
        assert_eq!(failed["system"]["gpus"][0]["unavailable"], true);
        assert_eq!(failed["values"], serde_json::json!([null, null, null, null, null, null, null, null]));
    }

    #[test]
    fn cpu_lines_read() {
        let stat = "cpu  100 0 50 800 50 0 0 0 0 0\ncpu0 60 0 20 400 20 0 0 0 0 0\nintr 1\n";
        let lines = cpu_lines(stat);
        let all = lines[&None];
        assert_eq!((all.busy, all.total, all.user, all.system, all.iowait), (150, 1000, 100, 50, 50));
        assert_eq!((lines[&Some(0)].busy, lines[&Some(0)].total), (80, 500));
    }

    /// The second processor goes offline: the third's figures stay its own.
    #[test]
    fn a_processor_offline_moves_no_others_figures() {
        let before = cpu_lines("cpu0 0 0 0 0\ncpu1 0 0 0 0\ncpu2 0 0 0 0\n");
        let now = cpu_lines("cpu0 100 0 0 900\ncpu2 300 0 0 700\n");
        let busy = |n| cpu_share(&now, Some(&before), Some(n), |t| t.busy);
        assert_eq!((busy(0), busy(2)), (10.0, 30.0));
        assert!(busy(1).is_nan());
    }

    #[test]
    fn fan_service_state() {
        use olo_system::fans::{Profile, State};
        let own = |(a, b, c, d): (&str, &str, &str, &str)| (a.to_owned(), b.to_owned(), c.to_owned(), d.to_owned());
        let mut s = State { profile: Profile::Cool, installed: true, control: true, control_kept: true, running: true, held: Some(("6".into(), "coretemp Package id 0 74° (+4 rising)".into())) };
        assert_eq!(fan_state(Some(&s)), own(("cool-1", "6", "coretemp Package id 0 74° (+4 rising)", "")));
        // Running and silent (an older service before its first change):
        // the firmware's for now, not "isn't running".
        s.held = None;
        assert_eq!(fan_state(Some(&s)), own(("cool-1", "auto", "", "")));
        s.running = false;
        assert_eq!(fan_state(Some(&s)), own(("cool-1", "", "", "the fan service isn't running")));
        // A driver that takes no levels: whatever the service says.
        (s.running, s.control, s.held) = (true, false, Some(("auto".into(), String::new())));
        assert_eq!(fan_state(Some(&s)), own(("cool-1", "", "", "the fans can't be set until the computer's next start")));
        s.control_kept = false;
        assert_eq!(fan_state(Some(&s)), own(("cool-1", "", "", "the fans' driver doesn't let them be set")));
        s.profile = Profile::Auto;
        assert_eq!(fan_state(Some(&s)), own(("auto", "", "", "")));
        // Not installed, or no fans to set: no profile to speak of.
        s.installed = false;
        assert_eq!(fan_state(Some(&s)), own(("", "", "", "")));
        assert_eq!(fan_state(None), own(("", "", "", "")));
    }

    #[test]
    fn sensor_names() {
        assert_eq!(sensor_name("nvme", "temp1", "Composite"), "Composite");
        assert_eq!(sensor_name("nvme", "temp1", "temperature"), "SSD temperature");
        assert_eq!(sensor_name("macsmc_battery", "power1", ""), "Battery power");
        assert_eq!(sensor_name("macsmc_hwmon", "fan1", "Fan 1"), "Fan 1");
        assert_eq!(sensor_name("k10temp", "temp1", ""), "k10temp temp1");
    }

    #[test]
    fn apple_chips() {
        assert_eq!(apple_chip("Apple MacBook Pro (16-inch, M2 Max, 2023)").as_deref(), Some("M2 Max"));
        assert_eq!(apple_chip("Apple MacBook Air (M1, 2020)").as_deref(), Some("M1"));
        assert_eq!(apple_chip("LENOVO ThinkPad X1"), None);
    }

    #[test]
    fn russian_rates_keep_the_smallest_values_and_promote_at_the_boundary() {
        crate::test_language::in_language("ru", || {
            assert_eq!(Unit::Rate.format(0.0), "0 КБ/с");
            assert_eq!(Unit::Rate.format(0.5), "<1 КБ/с");
            assert_eq!(Unit::Rate.format(300.0), "<1 КБ/с");
            assert_eq!(Unit::Rate.format(1536.0), "1,5 КБ/с");
            assert_eq!(Unit::Rate.format(1_048_064.0), "1,0 МБ/с");
            assert_eq!(Unit::PerSecond.format(42.0), "42/с");
            assert_eq!(Unit::Watts.format(12.5), "12,5 Вт");
            assert_eq!(Unit::Megahertz.format(950.0), "950 МГц");
            assert_eq!(Unit::Rpm.format(800.0), "800 об/мин");
        });
    }

    #[test]
    fn units() {
        assert_eq!(Unit::Percent.format(12.345), "12.3%");
        assert_eq!(Unit::Rate.format(2048.0), "2.0 KB/s");
        assert_eq!(Unit::Rate.format(0.0), "0 KB/s");
        assert_eq!(Unit::Rate.format(300.0), "<1 KB/s");
        assert_eq!(Unit::Celsius.format(41.25), "41.2 °C");
        assert_eq!(Unit::Load.format(1.5), "1.50");
    }

    #[test]
    fn probes_this_machine() {
        let gpus = crate::gpus::find();
        let p = probe(&gpus);
        // Every processor online, by the numbers Preferences and Doctor
        // use too.
        let named: Vec<&str> = p.sources.iter().filter(|s| s.group == Group::Cpus).map(|s| s.name.as_str()).collect();
        let online = olo_system::cores::activity_numbers(&olo_system::cores::online());
        assert_eq!(named, online.iter().map(|n| format!("CPU {n}")).collect::<Vec<_>>());
        // Every key is unique (settings refer to sources by key).
        let mut keys: Vec<&str> = p.sources.iter().map(|s| s.key.as_str()).collect();
        keys.sort_unstable();
        keys.dedup();
        assert_eq!(keys.len(), p.sources.len());
    }

    #[test]
    fn lists_processes() {
        let (list, ticks, _) = processes(Before { ticks: &HashMap::new(), io: &HashMap::new(), with_io: true }, 1.0, &users(), 4096, 100.0, &mut Known::default());
        let me = std::process::id() as i32;
        let mine = list.iter().find(|p| p.pid == me).expect("this test's process");
        assert!(mine.threads >= 1 && mine.ppid > 0);
        // Its own I/O can be read.
        assert!(mine.read.is_some());
        assert!(ticks.contains_key(&me));
    }

    #[test]
    fn mounts() {
        assert_eq!(unescape("/run/media/a\\040b"), "/run/media/a b");
        let v = volumes("/dev/nvme0n1p6 / btrfs rw,subvol=root 0 0\nproc /proc proc rw 0 0\n/dev/nvme0n1p6 /home btrfs rw 0 0\nhost:/x /mnt/x nfs4 ro 0 0\n");
        assert_eq!(v.len(), 2);
        assert_eq!(v[0].mount, "/, /home");
        assert!(v[0].size.is_some());
        assert!(v[1].size.is_none() && v[1].read_only);
    }

    #[test]
    fn addresses_and_pressure() {
        assert_eq!(socket_address("0100007F:0050"), "127.0.0.1:80");
        assert_eq!(socket_address("00000000000000000000000001000000:01BB"), "[::1]:443");
        assert_eq!(socket_address("0000000000000000FFFF00000100007F:0016"), "127.0.0.1:22");
        let (some, full) = pressure("some avg10=1.50 avg60=0.20 avg300=0.10 total=5\nfull avg10=0.00 avg60=0.00 avg300=0.00 total=0\n");
        assert_eq!(some, Some([1.5, 0.2, 0.1]));
        assert_eq!(full, Some([0.0, 0.0, 0.0]));
        assert_eq!(tcp_state("0A"), "Listening");
    }

    #[test]
    fn samples_add_up() {
        // Every source gets a value each sample.
        let control = Control::new(100);
        control.set(Wants { interval_ms: 100, processes: true, connections: true, gpu_clients: true });
        let (tx, rx) = std::sync::mpsc::channel();
        let (stx, srx) = std::sync::mpsc::channel();
        start(
            control,
            move |s| stx.send(s).unwrap(),
            move |s| {
                let _ = tx.send(s);
            },
        );
        let sources = srx.recv_timeout(Duration::from_secs(5)).unwrap();
        let _first = rx.recv_timeout(Duration::from_secs(5)).unwrap();
        let second = rx.recv_timeout(Duration::from_secs(5)).unwrap();
        assert_eq!(second.values.len(), sources.len());
        assert!(second.values[0].is_finite());
        assert!(second.processes.is_some() && second.connections.is_some());
        assert!(second.system.cores >= 1 && !second.system.kernel.is_empty());
        assert!(second.system.gpu_clients.is_some() || second.system.gpus.is_empty());
        assert!(!second.system.volumes.is_empty());
        // It goes over the helper's pipe and back.
        let text = serde_json::to_string(&second).unwrap();
        let back: Sample = serde_json::from_str(&text).unwrap();
        assert_eq!(back.values.len(), second.values.len());
    }
}
