//! A fixed minute for previews. No sampler, helper or network client runs.

use olo_kit::{Cx, View, WindowOptions, metrics as m};
use olo_theme::Hue;

mod facts;
pub use facts::{ExampleDetail, example_detail};

use crate::{
    Activity, Msg, Route, Shared,
    details::{Details, Limit, OpenFile, Region, Thread},
    inspector::{self, Inspector, Seen},
    sample::{Battery, Connection, Disk, Gpu, GpuClient, Group, Interface, Pressure, Proc, Sample, Source, System, Unit, Volume},
};

const MIB: u64 = 1024 * 1024;

pub(super) fn inspector_title(name: &str) -> String {
    format!("{name} · {}", olo_kit::words::tr("Example data"))
}

fn details(p: &Proc) -> Details {
    let threads = (0..p.threads)
        .map(|i| Thread {
            tid: if i == 0 { p.pid } else { 100 * p.pid + i as i32 },
            start: p.start,
            name: if i == 0 { p.name.clone() } else { format!("Worker {i}") },
            state: if i == 0 { p.state } else { 'S' },
            ticks: (p.cpu_time * 100.) as u64 / u64::from(p.threads),
            core: (i % 4) as i32,
            nice: 0,
        })
        .collect();
    let folder = "/home/example/Documents";
    let file = format!("{folder}/Coast.txt");
    Details {
        pid: p.pid,
        exe: Some(format!("/apps/{}", p.name)),
        cwd: Some(folder.into()),
        command: vec![p.name.clone()],
        status: vec![("voluntary_ctxt_switches".into(), (18_412 + p.threads * 337).to_string()), ("nonvoluntary_ctxt_switches".into(), (p.cpu_time * 2.0).round().to_string())],
        threads,
        files: Some(vec![OpenFile { fd: 3, kind: "File".into(), target: file.clone(), mode: "r".into() }]),
        memory: Some(vec![("Rss".into(), p.memory), ("Pss".into(), p.memory), ("Private_Clean".into(), p.memory - MIB), ("Private_Dirty".into(), MIB)]),
        regions: Some(vec![Region { path: file, count: 1, size: MIB, perms: "r--".into() }, Region { path: "[heap]".into(), count: 1, size: p.memory - MIB, perms: "rw-".into() }]),
        environment: Some(vec![("HOME".into(), "/home/example".into()), ("LANG".into(), "de_DE.UTF-8".into())]),
        limits: vec![Limit { name: "Max open files".into(), resource: None, soft: "1024".into(), hard: "4096".into(), units: "files".into() }],
        affinity: Some(vec![0, 1, 2, 3]),
        policy: "Normal".into(),
        ..Default::default()
    }
}

impl Activity {
    /// The example knows only the processes in its own table. It never
    /// asks a live inspector or the kernel about a number from that table.
    pub(super) fn inspect_example(&mut self, process: crate::Id, tab: usize) {
        let Some(proc) = self.proc(process) else { return };
        let name = proc.name.clone();
        let details = details(proc);
        let seen = Seen::of(&self.processes, &self.system, process);
        let mut shared = Shared::new(self.settings.clone(), Route::Example);
        shared.supervisor = self.supervisor.clone().into();
        let Some(browser) = &mut self.browser else { return };
        browser.examples.retain(|(_, w)| w.is_open());
        if let Some((_, window)) = browser.examples.iter().find(|(id, _)| *id == process) {
            if tab != 0 {
                window.messenger().send(inspector::Msg::Tab(tab));
            }
            olo_kit::raise(Some(window));
            return;
        }
        let width = olo_kit::widgets::tabs_width(&inspector::TABS) + 2. * m::WINDOW_INSET;
        let options = WindowOptions::new(inspector_title(&name), width.max(620.), 520.).min_size(crate::MIN_WIDTH, crate::MIN_HEIGHT);
        let window = olo_kit::open_window(options, move |cx| {
            let mut inspector = Inspector::new(process, name, tab, shared, None, cx);
            inspector.message(inspector::Msg::Seen(Box::new(seen)), cx);
            inspector.message(inspector::Msg::Details(Ok(Box::new(details))), cx);
            inspector
        });
        browser.examples.push((process, window));
    }
}

/// CPU percentages are per core. These rows add up to 38% of four cores.
/// Memory is in MiB, as in the sample system counters.
pub const EXAMPLE_PROCESSES: [(&str, f64, u64); 8] =
    [("Map Studio", 56., 1280), ("Sound Desk", 36., 960), ("Atlas", 24., 768), ("Photo Album", 16., 580), ("Sketch", 8., 448), ("Postbox", 8., 300), ("Calendar", 4., 192), ("Timer", 0., 80)];

fn processes() -> Vec<Proc> {
    EXAMPLE_PROCESSES
        .into_iter()
        .enumerate()
        .map(|(i, (name, cpu, memory))| Proc {
            pid: 101 + i as i32,
            ppid: 1,
            kernel_thread: Some(false),
            name: name.into(),
            user: "example".into(),
            uid: 1000,
            cpu,
            memory: memory * MIB,
            threads: 9 - i as u32,
            state: if i == 0 { 'R' } else { 'S' },
            nice: 0,
            cpu_time: 10. * cpu,
            started: 1800.,
            start: 180_000,
            read: Some(if i == 1 { 3_200_000. } else { 0. }),
            written: Some(if i == 0 { 245_000. } else { 0. }),
            sent: Some(if i == 2 { 27_000. } else { 0. }),
            received: Some(if i == 2 { 519_000. } else { 0. }),
            gpus: vec![(i == 0).then_some(18.)],
            command: name.into(),
            program: Default::default(),
        })
        .collect()
}

fn system() -> System {
    System {
        host: "example".into(),
        kernel: "Linux".into(),
        uptime: 10_800.,
        boot: 1_798_111_200,
        load: [1.52, 1.28, 1.17],
        cores: 4,
        memory: [("MemTotal", 8192), ("MemAvailable", 3584), ("Cached", 1024), ("SwapTotal", 2048)].into_iter().map(|(k, n)| (k.to_owned(), n * MIB)).collect(),
        pressure: vec![Pressure { resource: "memory".into(), some: [0.4, 0.6, 0.5], full: Some([0., 0., 0.]) }],
        disks: vec![Disk { name: "sda".into(), size: 512_000_000_000, iops: 481., latency_ms: 0.12, ..Default::default() }],
        volumes: vec![Volume { mount: "/".into(), device: "/dev/sda1".into(), kind: "ext4".into(), size: Some(510_000_000_000), free: Some(221_000_000_000), read_only: false }],
        interfaces: vec![Interface { name: "wlan0".into(), up: true, addresses: vec!["192.0.2.12".into()], mtu: 1500, received: 736 * MIB, sent: 46 * MIB, ..Default::default() }],
        gpus: vec![Gpu { prefix: "gpu".into(), memory_used: 240 * MIB, memory_limit: 1024 * MIB, ..Default::default() }],
        gpu_clients: Some(vec![GpuClient { pid: 101, name: "Map Studio".into(), memory: 240 * MIB, busy: Some(18.), ..Default::default() }]),
        battery: Some(Battery { status: "Discharging".into(), capacity: 78., health: "Good".into(), cycles: 52, energy: 39., full: 50., design: 52., watts: 9.8, volts: 12., ..Default::default() }),
        open_files: (624, 1_048_576),
        ..Default::default()
    }
}

static NOTEBOOK: std::sync::LazyLock<System> = std::sync::LazyLock::new(system);

/// These names describe the sample. Real device names come from the
/// computer and stay as supplied when the desktop changes language.
pub(super) fn translate_devices(sample: &mut System) {
    use olo_kit::words::tr;

    sample.model = tr("Example notebook").into();
    if let Some(disk) = sample.disks.first_mut() {
        disk.model = tr("Example SSD").into();
    }
    if let Some(gpu) = sample.gpus.first_mut() {
        gpu.name = tr("Integrated graphics").into();
        gpu.driver = tr("Example").into();
    }
    if let Some(battery) = &mut sample.battery {
        battery.model = tr("Example").into();
    }
}

fn connections() -> Vec<Connection> {
    vec![Connection { proto: "TCP".into(), local: "192.0.2.12:57432".into(), remote: "198.51.100.40:443".into(), state: "ESTABLISHED".into(), pid: Some(103), process: "Atlas".into() }]
}

fn pointer() -> olo_protocol::PointerHealth {
    olo_protocol::PointerHealth { reports_second: 998, gaps_minute: 3, longest_gap_us: 31_000, interval_us: 1_000 }
}

fn inputs() -> olo_protocol::InputActivity {
    olo_protocol::InputActivity { clicks_minute: 42, scrolls_minute: 1280, gestures_minute: 7, keys_minute: 310 }
}

/// The same notebook supplies the captions and readings. Translate each
/// caption when drawing a comparison so it follows the window's language.
pub fn example_caption(section: crate::Section) -> String {
    use crate::Section;
    use olo_kit::{files::format_size, words::grouped_count};

    let sys = &*NOTEBOOK;
    match section {
        Section::Cpu => olo_kit::tr!("{}{} · load {}", grouped_count(sys.cores as u64, "1 core", "{n} cores"), "", Unit::Load.format(sys.load[0])),
        Section::Memory => {
            let total = sys.memory.iter().find(|(key, _)| key == "MemTotal").map_or(0, |(_, bytes)| *bytes);
            let swap = example_series("swap").map(|s| s.format(s.values[60])).unwrap_or_default();
            olo_kit::tr!("of {} · {} swap used", format_size(total), swap)
        }
        Section::Gpu => format!("{} · {}", olo_kit::words::tr("Integrated graphics"), olo_kit::words::tr("Example")),
        Section::Network => sys.interfaces.iter().filter(|i| i.up).map(|i| i.name.as_str()).collect::<Vec<_>>().join(", "),
        Section::Disks => sys.volumes.first().and_then(|v| Some(olo_kit::tr!("{} free on {}", format_size(v.free?), v.mount.as_str()))).unwrap_or_default(),
        Section::Sensors => sys.battery.as_ref().map(|b| format!("{} · {}", crate::sections::battery_status(&b.status), Unit::Watts.format(b.watts.abs()))).unwrap_or_default(),
        _ => String::new(),
    }
}

type ExampleSource = (&'static str, &'static str, Unit, Hue, Group, f64);

fn sources() -> &'static [ExampleSource] {
    use Group::{Cpus, Disks, Gpu, Main, Network, Sensors};
    use Hue::{Blue, Brown, Gray, Green, Orange, Pink, Purple, Red, Teal, Yellow};
    use Unit::{Bytes, Celsius, Count, Load, PerSecond, Percent, Rate, Watts};
    &[
        ("cpu", "CPU", Percent, Blue, Main, 38.),
        ("cpu-user", "User", Percent, Green, Main, 30.),
        ("cpu-system", "System", Percent, Red, Main, 8.),
        ("cpu-iowait", "I/O wait", Percent, Orange, Main, 2.),
        ("cpu0", "CPU 1", Percent, Blue, Cpus, 42.),
        ("cpu1", "CPU 2", Percent, Red, Cpus, 35.),
        ("cpu2", "CPU 3", Percent, Green, Cpus, 27.),
        ("cpu3", "CPU 4", Percent, Orange, Cpus, 48.),
        ("load", "Load", Load, Purple, Main, 1.52),
        ("processes", "Processes", Count, Red, Main, 8.),
        ("threads", "Threads", Count, Blue, Main, 44.),
        ("switches", "Context switches", PerSecond, Gray, Main, 1840.),
        ("interrupts", "Interrupts", PerSecond, Teal, Main, 481.),
        ("faults", "Page faults", PerSecond, Yellow, Main, 65.),
        ("memory", "Memory", Bytes, Red, Main, 4608. * MIB as f64),
        ("cached", "Cached", Bytes, Green, Main, 1024. * MIB as f64),
        ("swap", "Swap", Bytes, Orange, Main, 0.),
        ("disk-read", "Disk read", Rate, Brown, Main, 3_200_000.),
        ("disk-write", "Disk write", Rate, Pink, Main, 245_000.),
        ("disk:sda:read", "sda read", Rate, Blue, Disks, 3_200_000.),
        ("disk:sda:write", "sda written", Rate, Red, Disks, 245_000.),
        ("disk:sda:busy", "sda busy", Percent, Green, Disks, 5.8),
        ("net-rx", "Network receive", Rate, Teal, Main, 519_000.),
        ("net-tx", "Network send", Rate, Purple, Main, 27_000.),
        ("net:wlan0:rx", "wlan0 in", Rate, Teal, Network, 519_000.),
        ("net:wlan0:tx", "wlan0 out", Rate, Brown, Network, 27_000.),
        ("gpu-busy", "GPU", Percent, Purple, Gpu, 18.),
        ("gpu-memory", "Memory on the GPU", Bytes, Teal, Gpu, 240. * MIB as f64),
        ("battery", "Charge", Percent, Green, Main, 78.),
        ("battery-power", "Battery power", Watts, Yellow, Main, 9.8),
        ("temperature", "Processor", Celsius, Orange, Sensors, 49.),
    ]
}

/// One minute of fixed values. An update comparison can draw this sample
/// without constructing an Activity view or opening a monitor.
pub struct ExampleSeries {
    pub key: &'static str,
    pub name: &'static str,
    pub values: [f64; 61],
    pub ceiling: f64,
    /// Graph Collection scales each line independently over this minute.
    pub graph_top: f64,
    unit: Unit,
}

impl ExampleSeries {
    /// Pair the fixed readings with the monitor's line and legend colors.
    /// Skip missing readings without shifting another reading's color.
    pub fn lines(p: &olo_theme::Palette, keys: &[&str]) -> Vec<(&'static Self, olo_kit::Hsla)> {
        static SOURCES: std::sync::OnceLock<Vec<Source>> = std::sync::OnceLock::new();
        let sources = SOURCES.get_or_init(chart_sources);
        let series = readings();
        let indices = keys.iter().filter_map(|&key| sources.iter().position(|s| s.key == key));
        crate::sections::line_colors(Route::Example, p, sources, indices).into_iter().map(|(i, ink)| (&series[i], olo_kit::style::c(ink))).collect()
    }

    pub fn format(&self, value: f64) -> String {
        self.unit.format(value)
    }
}

pub fn example_series(key: &str) -> Option<&'static ExampleSeries> {
    readings().iter().find(|s| s.key == key)
}

fn readings() -> &'static [ExampleSeries] {
    static SERIES: std::sync::OnceLock<Vec<ExampleSeries>> = std::sync::OnceLock::new();
    SERIES.get_or_init(|| {
        sources()
            .iter()
            .map(|&(key, name, unit, _, _, last)| {
                let values = minute(key, unit, last);
                let ceiling = match unit {
                    Unit::Percent => 100.,
                    Unit::Bytes => 8192. * MIB as f64,
                    _ => values.iter().copied().fold(1., f64::max) * 1.12,
                };
                let graph_top = if unit == Unit::Percent { 100. } else { olo_kit::widgets::nice_ceiling(values.iter().copied().fold(0., f64::max)) };
                ExampleSeries { key, name, values, ceiling, graph_top, unit }
            })
            .collect()
    })
}

/// Each process accounts for the same share of the CPU graph as it
/// does in the last reading. The first 60 samples precede that reading.
pub(super) fn process_history(at: f64, cpu: f64) -> impl Iterator<Item = (f64, f64)> {
    example_series("cpu").into_iter().filter(|s| s.values[60] > 0.0).flat_map(move |s| {
        let share = cpu / s.values[60];
        s.values[..60].iter().enumerate().map(move |(i, value)| (at - (60 - i) as f64, value * share))
    })
}

fn minute(key: &str, unit: Unit, last: f64) -> [f64; 61] {
    use Unit::{Bytes, Celsius, Count, Percent, Rate};
    let mut value = last;
    let mut seed = match key {
        "disk-read" | "disk:sda:read" => 7,
        "disk-write" | "disk:sda:write" => 9,
        "net-rx" | "net:wlan0:rx" => 11,
        "net-tx" | "net:wlan0:tx" => 13,
        "cpu" | "cpu0" | "cpu1" | "cpu2" | "cpu3" | "cpu-system" | "cpu-user" => 2,
        _ => key.bytes().map(u32::from).sum::<u32>(),
    };
    let mut levels = [last; 61];
    for ago in 1..=60 {
        seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
        let delta = f64::from(seed >> 16) / 65535. - 0.5;
        let change = match unit {
            Count => 0.,
            Bytes | Celsius => 0.025,
            Rate => 0.85,
            _ if key == "battery" => 0.,
            _ => 0.28,
        };
        value += last * change * delta + (last - value) * 0.16;
        value = value.clamp(0., if unit == Percent { 100. } else { f64::MAX });
        levels[60 - ago] = value;
    }
    levels
}

fn chart_sources() -> Vec<Source> {
    sources().iter().map(|&(key, name, unit, color, group, _)| Source { key: key.into(), name: name.into(), unit, color, group, max: (unit == Unit::Percent).then_some(100.) }).collect()
}

pub(super) fn populate(app: &mut Activity, cx: &mut Cx<Activity>) {
    let series = sources();
    app.take_sources(chart_sources(), false);
    app.supervisor.running = true;
    let mut notebook = Box::new(system());
    translate_devices(&mut notebook);
    app.take_sample(Sample { at: 0., values: series.iter().map(|s| s.5).collect(), system: notebook, processes: Some(processes()), connections: Some(connections()) }, false, cx);
    // Fix the clock at the latest reading. The example never ticks.
    app.settings.smooth = false;
    let now = app.t();
    app.last = Some(now);
    for (history, &(key, ..)) in app.history.iter_mut().zip(series) {
        let Some(series) = example_series(key) else { continue };
        let history = std::rc::Rc::make_mut(history);
        for (ago, &value) in series.values.iter().rev().enumerate().skip(1) {
            history.push_front((now - ago as f64, value));
        }
    }
    app.message(Msg::Frames(crate::demo_frames(), false, pointer(), crate::demo_touch(), inputs()), cx);
    app.message(Msg::Model(true, Some(Box::new(olo_complete::protocol::demo_stats()))), cx);
}
