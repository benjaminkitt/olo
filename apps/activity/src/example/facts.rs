//! Fixed figures for the monitor controls in an OTalk comparison.
use super::{EXAMPLE_PROCESSES, NOTEBOOK, Unit, connections, example_series, inputs, pointer, processes};

/// Public figures from the fixed notebook. Only formatted labels and
/// values leave Activity. No sampler or inspector is needed to draw them.
#[derive(Hash)]
pub struct ExampleDetail {
    pub title: &'static str,
    pub value: String,
    pub rows: Vec<(String, String)>,
    pub traces: Vec<&'static str>,
}

impl ExampleDetail {
    fn new(title: &'static str, value: impl Into<String>) -> Self {
        Self { title: olo_kit::words::tr(title), value: value.into(), rows: vec![], traces: vec![] }
    }

    fn row(&mut self, label: &'static str, value: impl Into<String>) {
        self.rows.push((olo_kit::words::tr(label).into(), value.into()));
    }
}

/// A detail card for a declared monitor part. Sources without a reading
/// on the example notebook show that absence instead of a made-up value.
pub fn example_detail(part: &str) -> Option<ExampleDetail> {
    use crate::sections::{duration, percent, pressure, us_text};
    use olo_kit::{
        files::format_size,
        style,
        words::{tr, tr_keyed},
    };

    let missing = tr("Unavailable");
    let latest = |key| example_series(key).map(|s| s.format(s.values[60])).unwrap_or_else(|| missing.into());
    let memory = |key| NOTEBOOK.memory.iter().find(|(name, _)| name == key).map(|(_, bytes)| *bytes);
    let card = match part {
        "ProcessStatus" => {
            let total = style::thousands(EXAMPLE_PROCESSES.len());
            let cpu = example_series("cpu").map(|s| style::percent(s.values[60], 0)).unwrap_or_else(|| missing.into());
            ExampleDetail::new("Processes", olo_kit::tr!("{} of {} processes, {} threads · {} CPU", total, total, latest("threads"), cpu))
        }
        "SupervisorStatus" => {
            let mut card = ExampleDetail::new("Supervisor", tr("On"));
            if let (Some(total), Some(available)) = (memory("MemTotal").filter(|&n| n > 0), memory("MemAvailable")) {
                card.row("Memory free", percent(available as f64 / total as f64));
            }
            if let Some(stall) = NOTEBOOK.pressure.iter().find(|p| p.resource == "memory") {
                card.row("Memory stalls", Unit::Percent.format(stall.some[0]));
            }
            card
        }
        "SupervisorFindings" => ExampleDetail::new("Finding", tr("Nothing found")),
        "BackgroundJobs" => ExampleDetail::new("Lowered", tr("Nothing")),
        "ProcessorCores" => {
            let mut card = ExampleDetail::new("Cores", style::thousands(NOTEBOOK.cores));
            for i in 0..NOTEBOOK.cores {
                if let Some(core) = example_series(&format!("cpu{i}")) {
                    card.rows.push((core.name.into(), core.format(core.values[60])));
                    card.traces.push(core.key);
                }
            }
            card
        }
        "ProcessorSpeeds" => ExampleDetail::new("Frequencies", missing),
        "IdleStates" => ExampleDetail::new("Idle States", missing),
        "SystemLoad" => {
            let mut card = ExampleDetail::new("Load", latest("load"));
            card.row("Load average", olo_kit::tr!("{} (1, 5 and 15 minutes)", NOTEBOOK.load.map(|v| Unit::Load.format(v)).join(", ")));
            for (label, source) in [("Processes", "processes"), ("Threads", "threads"), ("Context switches", "switches"), ("Interrupts", "interrupts"), ("Page faults", "faults")] {
                card.row(label, latest(source));
            }
            card
        }
        "CompressedSwap" => {
            let used = latest("swap");
            let value = memory("SwapTotal").map(|total| olo_kit::tr!("{} of {}", used, format_size(total))).unwrap_or(used);
            ExampleDetail::new("Compressed Swap", value)
        }
        "MemoryPressure" | "ResourcePressure" => {
            let mut card = ExampleDetail::new("Memory Pressure", missing);
            if part == "ResourcePressure" {
                card.title = tr_keyed("Resource Pressure", "Pressure");
            }
            for p in &NOTEBOOK.pressure {
                if part == "ResourcePressure" {
                    let label = match p.resource.as_str() {
                        "cpu" => "CPU",
                        "memory" => "Memory",
                        "io" => "I/O",
                        _ => continue,
                    };
                    card.row(label, pressure(p.some));
                } else if p.resource == "memory" {
                    card.row("Some waiting", pressure(p.some));
                    if let Some(full) = p.full {
                        card.row("All waiting", pressure(full));
                    }
                }
            }
            if !card.rows.is_empty() {
                card.value = [olo_kit::tr!("{} s", 10), olo_kit::tr!("{} min", 1), olo_kit::tr!("{} min", 5)].join(" · ");
            }
            card
        }
        "MemoryCounters" => {
            let mut card = ExampleDetail::new("Every Counter", "/proc/meminfo");
            card.rows.extend(NOTEBOOK.memory.iter().map(|(key, bytes)| (key.clone(), format_size(*bytes))));
            card
        }
        "VolumeSpace" => {
            let mut card = ExampleDetail::new("Volumes", missing);
            if let Some(volume) = NOTEBOOK.volumes.first() {
                card.value = volume.mount.clone();
                card.row("Device", format!("{} · {}", volume.device, volume.kind));
                if let Some(total) = volume.size {
                    card.row("Size", format_size(total));
                    if let Some(used) = volume.free.and_then(|bytes| total.checked_sub(bytes)) {
                        card.row("Used", format_size(used));
                    }
                }
                if let Some(free) = volume.free {
                    card.row("Free", format_size(free));
                }
            }
            card
        }
        "StoragePressure" => ExampleDetail::new("I/O Pressure", missing),
        "NetworkPrograms" => {
            let mut card = ExampleDetail::new("Programs Using the Network", "TCP");
            for app in processes() {
                let (rx, tx) = (app.received.unwrap_or_default(), app.sent.unwrap_or_default());
                if rx + tx > 0. {
                    card.rows.push((format!("{} ({})", app.name, app.pid), olo_kit::tr!("{} in · {} out", Unit::Rate.format(rx), Unit::Rate.format(tx))));
                }
            }
            if card.rows.is_empty() {
                card.value = tr("None just now").into();
            }
            card
        }
        "NetworkConnections" => {
            let mut card = ExampleDetail::new("Connections", tr("None just now"));
            if let Some(c) = connections().first() {
                card.value = c.proto.clone();
                card.row("Program", c.process.clone());
                card.row("Local", c.local.clone());
                card.row("Remote", c.remote.clone());
                card.row("State", c.state.clone());
            }
            card
        }
        "GraphicsReadings" => {
            let mut card = ExampleDetail::new("Memory on the GPU", latest("gpu-memory"));
            if let Some(gpu) = NOTEBOOK.gpus.first().filter(|g| g.memory_limit > 0) {
                card.row("Capacity", format_size(gpu.memory_limit));
            }
            card
        }
        "GraphicsPrograms" => {
            let mut card = ExampleDetail::new("Programs", tr("None just now"));
            for app in NOTEBOOK.gpu_clients.iter().flatten().filter(|client| client.gpu == 0) {
                let busy = app.busy.map(|b| format!(" · {}", style::percent(b, 0))).unwrap_or_default();
                card.rows.push((format!("{} ({})", app.name, app.pid), format!("{}{busy}", format_size(app.memory))));
            }
            if !card.rows.is_empty() {
                card.value = tr("Integrated graphics").into();
            }
            card
        }
        "DisplayFrames" => {
            let frames = crate::demo_frames();
            let mut card = ExampleDetail::new("Displays", style::thousands(frames.len()));
            for d in frames {
                let rate = olo_kit::tr!("{} Hz", style::fixed(f64::from(d.refresh_mhz) / 1000., 0));
                let fps = if d.resting { tr("resting").to_owned() } else { olo_kit::tr!("{} fps", style::fixed(d.fps, 0)) };
                let drawing = olo_kit::tr!("{} ms", style::decimal(d.render_p50_us as f64 / 1000.));
                card.rows.push((d.output, if d.resting { format!("{rate} · {fps}") } else { format!("{rate} · {fps} · {drawing}") }));
            }
            card
        }
        "FrameCapture" => ExampleDetail::new("Capture debug information", tr("Off")),
        "PointerReports" => {
            let p = pointer();
            let rate = 1_000_000_u64.checked_div(p.interval_us).map(|r| olo_kit::tr!("{} Hz", style::integer(r))).unwrap_or_else(|| missing.into());
            let mut card = ExampleDetail::new("Pointer", rate);
            card.row("Reports", olo_kit::tr!("{} in the last second", style::integer(p.reports_second)));
            let longest = olo_kit::tr!("{} ms", style::fixed(p.longest_gap_us as f64 / 1000., 0));
            card.row("Gaps", olo_kit::tr!("{} over 5 ms in the last minute, the longest {}", style::integer(p.gaps_minute), longest));
            card
        }
        "TouchpadReports" => {
            let t = crate::demo_touch();
            let mut card = ExampleDetail::new("Touchpad", olo_kit::tr!("{} in the last second", style::integer(t.reports_second)));
            card.row("Latency", olo_kit::tr!("{} µs", t.latency_p50_us));
            card.row("Palms caught", percent(f64::from(t.palms_caught)));
            card
        }
        "InputCounts" => {
            let a = inputs();
            let total = a.clicks_minute + a.scrolls_minute + a.gestures_minute + a.keys_minute;
            let mut card = ExampleDetail::new("What You Did", olo_kit::tr!("{} a minute", style::integer(total)));
            for (label, count) in [("Clicks", a.clicks_minute), ("Scrolling", a.scrolls_minute), ("Gestures", a.gestures_minute), ("Keys", a.keys_minute)] {
                card.row(label, style::integer(count));
            }
            card
        }
        "CommandSuggestions" | "SuggestionLatency" | "SuggestionTraining" => {
            static MODEL: std::sync::LazyLock<olo_complete::protocol::Stats> = std::sync::LazyLock::new(olo_complete::protocol::demo_stats);
            let s = &*MODEL;
            match part {
                "CommandSuggestions" => {
                    let taken = if s.offered == 0 { tr("nothing yet").to_owned() } else { olo_kit::tr!("{} taken", percent(s.accepted as f64 / s.offered as f64)) };
                    let mut card = ExampleDetail::new("Command Suggestions", taken);
                    card.row("Offered", style::integer(s.offered));
                    card.row("Taken", style::integer(s.accepted));
                    card.row("Knows", olo_kit::tr!("{} different commands, of {} run", style::thousands(s.known), style::integer(s.seen)));
                    card
                }
                "SuggestionLatency" => {
                    let mut card = ExampleDetail::new("Latency", if s.latency_count > 0 { us_text(s.latency_p50_us) } else { missing.into() });
                    if s.latency_count > 0 {
                        card.row("95th percentile", us_text(s.latency_p95_us));
                        card.row("Slowest", olo_kit::tr!("{} (of the last {})", us_text(s.latency_worst_us), style::thousands(s.latency_count)));
                    }
                    card
                }
                _ => {
                    let mut card = ExampleDetail::new("Learning", missing);
                    if let Some(t) = &s.last_tune {
                        let score = if t.kept { t.after.top1 } else { t.before.top1 };
                        card.value = olo_kit::tr!("{} right first", percent(f64::from(score)));
                        card.row("Steps", style::thousands(t.steps));
                        card.row("Kept", if t.kept { tr("Yes") } else { tr("No") });
                    }
                    card.row("Waiting", style::thousands(s.pending));
                    card
                }
            }
        }
        "FanSpeeds" => ExampleDetail::new("Fans", missing),
        "ComputerInfo" => {
            let mut card = ExampleDetail::new("This Computer", tr("Example notebook"));
            card.row("Name", NOTEBOOK.host.clone());
            card.row("Kernel", NOTEBOOK.kernel.clone());
            card.row("Processor", olo_kit::words::grouped_count(NOTEBOOK.cores as u64, "1 core", "{n} cores"));
            card.row("Up for", duration(NOTEBOOK.uptime));
            if let Some(total) = memory("MemTotal") {
                card.row("Memory", format_size(total));
            }
            card
        }
        "KernelSettings" => {
            let mut card = ExampleDetail::new("Tuning", tr("None just now"));
            card.title = tr_keyed("Kernel Tuning", "Tuning");
            card.rows.clone_from(&NOTEBOOK.tunables);
            if !card.rows.is_empty() {
                card.value.clear();
            }
            card
        }
        _ => return None,
    };
    Some(card)
}
