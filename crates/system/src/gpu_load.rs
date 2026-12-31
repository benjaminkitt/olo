//! Every GPU the computer has, and how busy each is (Activity Monitor's
//! GPU section and Deskbar's GPU widgets): Apple's AGX
//! (Asahi's `agx_stats`), AMD's (`gpu_busy_percent`, VRAM), Intel's xe
//! (each GT's idle residency, its clock) and NVIDIA's (NVML, its own
//! library, in process: busy, memory, power, temperature, clock). A GPU
//! asleep (runtime-suspended, as a hybrid laptop's NVIDIA one is while
//! nothing uses it) is shown asleep and never asked, which would wake it.

use std::{
    path::{Path, PathBuf},
    time::Instant,
};

/// What kind of GPU, and what it is read through.
#[derive(Debug, Clone)]
pub enum Kind {
    Agx,
    Amd,
    /// Its GTs' idle residency files (render, then media).
    Xe {
        gts: Vec<PathBuf>,
    },
    /// Its PCI address as NVML names it ("00000000:01:00.0").
    Nvidia {
        bus: String,
    },
}

/// A GPU found, and the sources its samples go to: `prefix` is "gpu" for
/// the first (as before there were more), "gpu1", "gpu2" after.
#[derive(Debug, Clone)]
pub struct Probe {
    pub device: PathBuf,
    pub kind: Kind,
    pub prefix: String,
    pub name: String,
    pub driver: String,
}

fn read(p: impl AsRef<Path>) -> String {
    std::fs::read_to_string(p).unwrap_or_default()
}

/// The GPUs, with the preferred renderer first.
pub fn find() -> Vec<Probe> {
    find_in(Path::new("/sys"))
}

fn find_in(sys: &Path) -> Vec<Probe> {
    let inventory = olo_boot_gpu::Inventory::read(sys);
    let mut found: Vec<(bool, Probe)> = Vec::new();
    for card in inventory.cards {
        let device = card.device;
        if found.iter().any(|(_, p)| p.device == device) {
            continue;
        }
        let driver = std::fs::read_link(device.join("driver")).ok().and_then(|p| p.file_name().map(|n| n.to_string_lossy().into_owned())).unwrap_or_default();
        let kind = if device.join("agx_stats").exists() {
            Kind::Agx
        } else if device.join("gpu_busy_percent").exists() {
            Kind::Amd
        } else if driver == "xe" {
            let mut gts: Vec<PathBuf> = std::fs::read_dir(device.join("tile0")).into_iter().flatten().flatten().map(|e| e.path()).filter(|p| p.join("gtidle/idle_residency_ms").exists()).collect();
            gts.sort();
            Kind::Xe { gts }
        } else if driver == "nvidia" {
            let bus = device.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
            Kind::Nvidia { bus: format!("0000{bus}") }
        } else {
            continue;
        };
        let preferred = inventory.choice.as_ref().is_some_and(|c| c.gpu.device == device);
        let name = name_of(&device, &kind, &driver);
        found.push((preferred, Probe { device, kind, prefix: String::new(), name, driver }));
    }
    found.sort_by_key(|(preferred, _)| !*preferred);
    found
        .into_iter()
        .enumerate()
        .map(|(i, (_, mut p))| {
            p.prefix = if i == 0 { "gpu".into() } else { format!("gpu{i}") };
            p
        })
        .collect()
}

/// What to call a GPU: its maker and the name its driver or the PCI
/// database gives, else the driver's name.
fn name_of(device: &Path, kind: &Kind, driver: &str) -> String {
    let compatible = read(device.join("uevent")).lines().find_map(|l| l.strip_prefix("OF_COMPATIBLE_0=").map(str::to_owned)).unwrap_or_default();
    // (Never NVIDIA's library here: asking a GPU asleep wakes it.)
    let maker = match kind {
        Kind::Nvidia { .. } => "NVIDIA",
        Kind::Xe { .. } => "Intel",
        Kind::Amd => "AMD",
        Kind::Agx => "Apple",
    };
    match kind {
        Kind::Agx if !compatible.is_empty() => compatible,
        Kind::Agx => driver.to_owned(),
        _ => {
            let id = |f: &str| u16::from_str_radix(read(device.join(f)).trim().trim_start_matches("0x"), 16).unwrap_or(0);
            crate::gpus::pci_name(id("vendor"), id("device")).map_or_else(|| format!("{maker} GPU"), |model| if model.starts_with(maker) { model } else { format!("{maker} {model}") })
        }
    }
}

/// The tuning follower's persistent handle. The sampler keeps its
/// own reference so that it can let go of a failed device.
pub fn nvml() -> Option<&'static nvml_wrapper::Nvml> {
    crate::gpu_tuning::nvml().ok()
}

/// Whether the GPU is asleep (runtime-suspended): asking it would wake it.
pub fn asleep(device: &Path) -> bool {
    read(device.join("power/runtime_status")).trim() == "suspended"
}

/// Whether the GPU's power management failed (the kernel's
/// `runtime_status` "error": a suspend or a resume its driver couldn't
/// finish). Its driver answers nothing then, until the computer
/// restarts, and **it isn't asked**: each question of NVIDIA's library
/// is refused in the kernel with a line in its log, a library started
/// then opens the card's device and holds it, and neither brings
/// anything back. With twelve Deskbars holding a dead card open, the
/// kernel's log took 168 lines a minute of refused calls
/// (2026-11-20). Olo Doctor says the card's state (`gpu_stuck`).
pub fn failed(device: &Path) -> bool {
    read(device.join("power/runtime_status")).trim() == "error"
}

/// Whether the GPU can be asked now without harm: awake and well
/// (`runtime_status` exactly "active": not asleep, not failed, not on
/// its way either way, and not unknown, its status unreadable), and no
/// module of NVIDIA's on its way out (`unloading`). What every question
/// of NVIDIA's library is asked behind.
pub fn askable(device: &Path) -> bool {
    read(device.join("power/runtime_status")).trim() == "active" && !unloading(Path::new("/sys"))
}

/// Whether a kernel module of NVIDIA's is being unloaded, under `sys`
/// (a `/sys`; its `initstate` "going"): its driver is going away, or
/// stuck going (Olo Doctor's `gpu_stuck`), and isn't asked anything.
pub fn unloading(sys: &Path) -> bool {
    ["nvidia_drm", "nvidia_modeset", "nvidia_uvm", "nvidia_peermem", "nvidia"].iter().any(|m| read(sys.join("module").join(m).join("initstate")).trim() == "going")
}

/// How busy a GPU is, of how busy each of its engines is (%): as busy as
/// its busiest (they are separate hardware: a card encoding video with
/// its 3D engine idle is busy, and two at 60% aren't 120%). NaN where
/// none of them says.
pub fn busiest(engines: &[f64]) -> f64 {
    engines.iter().copied().filter(|v| v.is_finite()).fold(f64::NAN, f64::max)
}

/// An NVIDIA GPU's figures now: how busy its graphics and compute engine
/// is (%), and its video encoder and decoder, which its library counts
/// apart (a screen recording or a call encoding on the card read as an
/// idle GPU while only the first was asked: Ben, 2026-11-10); memory
/// used and in all, watts, °C, MHz. None if it's asleep or its library
/// can't say.
#[derive(Clone, Copy)]
pub struct NvidiaNow {
    pub busy: f64,
    pub encode: f64,
    pub decode: f64,
    pub memory_used: u64,
    pub memory_total: u64,
    pub watts: f64,
    pub celsius: f64,
    pub mhz: f64,
}

impl NvidiaNow {
    /// How busy the card is: its busiest engine ([`busiest`]).
    pub fn total(&self) -> f64 {
        busiest(&[self.busy, self.encode, self.decode])
    }
}

/// How long an idle NVIDIA GPU is left unasked: each question counts as
/// use, and one asked every second never sleeps (it slept about ten
/// seconds after the last). While it's busy it's asked every time.
const IDLE_ASK_EVERY: std::time::Duration = std::time::Duration::from_secs(20);
/// How long after it was last seen asleep it's asked every time.
const JUST_WOKEN: std::time::Duration = std::time::Duration::from_secs(8);

pub fn nvidia_now(device: &Path, bus: &str) -> Option<NvidiaNow> {
    nvidia_now_in(Path::new("/sys"), device, bus, ask_nvidia)
}

// Activity Monitor and Deskbar can let go of a failed driver. The
// tuning follower has its own, longer-lived reference to keep the clock.
type Driver = std::sync::Arc<nvml_wrapper::Nvml>;

// A replacement card can reuse both the PCI address and the sysfs path.
type DeviceId = (u64, u64);

fn device_id(device: &Path) -> Option<DeviceId> {
    use std::os::unix::fs::MetadataExt;
    let meta = std::fs::metadata(device).ok()?;
    Some((meta.dev(), meta.ino()))
}

/// Keep the monitors while a worker is sampling these cards. A failed
/// discovery in another panel says nothing about the cards still in use.
/// Drop this on the worker, since the last reader shuts down its driver.
#[derive(Default)]
#[must_use]
pub struct NvidiaReaders(Vec<String>);

impl NvidiaReaders {
    pub fn new(gpus: &[Probe]) -> Self {
        let mut readers = Self::default();
        for gpu in gpus {
            if let Kind::Nvidia { bus } = &gpu.kind {
                monitors().entry(bus.clone()).or_default().readers += 1;
                readers.0.push(bus.clone());
            }
        }
        readers
    }
}

impl Drop for NvidiaReaders {
    fn drop(&mut self) {
        for bus in &self.0 {
            let retired = {
                let mut cards = monitors();
                let Some(card) = cards.get_mut(bus) else { continue };
                card.readers -= 1;
                if card.readers != 0 {
                    continue;
                }
                // Invalidate outstanding process lookups, even when a
                // new reader starts immediately at the same address.
                let old = std::mem::take(card);
                card.revision = old.revision.wrapping_add(1);
                old
            };
            drop(retired);
        }
    }
}

#[derive(Default)]
struct Monitor {
    readers: usize,
    revision: u64,
    device: Option<DeviceId>,
    driver: Option<Driver>,
    last: Option<(Instant, NvidiaNow)>,
    slept: Option<Instant>,
}

impl Monitor {
    fn busy(&self) -> bool {
        self.last.is_some_and(|(_, sample)| sample.total() >= 1.0)
    }
}

fn monitors() -> std::sync::MutexGuard<'static, std::collections::HashMap<String, Monitor>> {
    use std::{
        collections::HashMap,
        sync::{LazyLock, Mutex},
    };
    static CARDS: LazyLock<Mutex<HashMap<String, Monitor>>> = LazyLock::new(Default::default);
    CARDS.lock().unwrap_or_else(|e| e.into_inner())
}

#[derive(PartialEq)]
enum State {
    Active,
    Asleep,
    Changing,
    Unavailable,
}

fn state(sys: &Path, device: &Path) -> State {
    match read(device.join("power/runtime_status")).trim() {
        "suspended" => State::Asleep,
        "suspending" | "resuming" => State::Changing,
        "active" if !unloading(sys) => State::Active,
        _ => State::Unavailable,
    }
}

/// A later sample can itself predate a power failure. Check the
/// cached reading against the card without querying the driver again.
fn after_overlap(sys: &Path, device: &Path, bus: &str, id: Option<DeviceId>) -> Option<NvidiaNow> {
    let checked = Instant::now();
    let status = if device_id(device) == id { state(sys, device) } else { State::Unavailable };
    let mut cards = monitors();
    let card = cards.get_mut(bus).filter(|card| card.device == id)?;
    let (sampled, sample) = card.last?;
    if status == State::Active {
        return Some(sample);
    }
    // Do not clear a newer reading published during the sysfs check.
    if sampled > checked {
        return None;
    }
    card.last = None;
    if status == State::Asleep {
        card.slept = Some(checked);
    }
    let retired = if status == State::Unavailable { card.driver.take() } else { None };
    drop(cards);
    drop(retired);
    None
}

fn nvidia_now_in(sys: &Path, device: &Path, bus: &str, ask: impl FnOnce(&str, &mut Option<Driver>) -> Option<Readings>) -> Option<NvidiaNow> {
    // Reserve the order before touching sysfs. A worker returning late
    // gets the newest reading for this card, including a missing sample.
    let revision = {
        let mut cards = monitors();
        let card = cards.entry(bus.to_owned()).or_default();
        card.revision = card.revision.wrapping_add(1);
        card.revision
    };
    let id = device_id(device);
    let status = if id.is_some() { state(sys, device) } else { State::Unavailable };
    let (mut driver, retired) = {
        let mut cards = monitors();
        let card = cards.get_mut(bus)?;
        if card.revision != revision {
            drop(cards);
            return after_overlap(sys, device, bus, id);
        }
        let mut retired = None;
        if card.device != id {
            retired = card.driver.take();
            *card = Monitor { readers: card.readers, device: id, revision, ..Default::default() };
        }
        // A newly awakened GPU may take a moment to show its activity.
        let just_woken = card.slept.is_some_and(|at| at.elapsed() < JUST_WOKEN);
        if status == State::Active
            && !just_woken
            && let Some((at, was)) = card.last
            // Repeated queries also keep a card with no engine counters awake.
            && !card.busy()
            && at.elapsed() < IDLE_ASK_EVERY
        {
            return Some(was);
        }
        (card.driver.clone(), retired)
    };
    // The last worker using a retired handle shuts down the library.
    // No driver call, including close, runs under the shared lock.
    drop(retired);
    let now = if status == State::Active { ask(bus, &mut driver).and_then(Readings::sample) } else { None };
    // A read can outlast a power transition or driver failure even
    // when the card at this address has not changed.
    let unchanged = status != State::Active || device_id(device) == id;
    let status = if unchanged && now.is_some() { state(sys, device) } else { status };
    let now = now.filter(|_| unchanged && status == State::Active);
    let old = {
        let mut cards = monitors();
        let card = cards.get_mut(bus)?;
        if card.revision != revision {
            drop(cards);
            return after_overlap(sys, device, bus, id);
        }
        card.last = now.map(|sample| (Instant::now(), sample));
        match status {
            State::Active if now.is_some() => std::mem::replace(&mut card.driver, driver),
            State::Unavailable | State::Active => card.driver.take(),
            State::Asleep => {
                card.slept = Some(Instant::now());
                None
            }
            State::Changing => None,
        }
    };
    drop(old);
    now
}

/// Whether the last sample found a busy card. Asking an idle GPU for
/// its list of processes can keep it awake.
pub fn nvidia_busy(bus: &str) -> bool {
    monitors().get(bus).is_some_and(Monitor::busy)
}

pub(crate) fn nvidia_clients<T>(device: &Path, bus: &str, read: impl FnOnce(&nvml_wrapper::Device<'_>) -> Result<T, nvml_wrapper::error::NvmlError>) -> Option<T> {
    let (revision, id, driver) = {
        let cards = monitors();
        let card = cards.get(bus).filter(|card| card.busy())?;
        (card.revision, card.device, card.driver.clone()?)
    };
    crate::gpu_tuning::check_nvml().ok()?;
    let status = if device_id(device) == id { state(Path::new("/sys"), device) } else { State::Unavailable };
    let result = if status == State::Active {
        driver.device_by_pci_bus_id(bus).and_then(|d| read(&d)).ok().filter(|_| device_id(device) == id && state(Path::new("/sys"), device) == State::Active)
    } else {
        None
    };
    let mut cards = monitors();
    let card = cards.get_mut(bus)?;
    if card.revision != revision {
        return None;
    }
    if result.is_none() {
        card.revision = card.revision.wrapping_add(1);
        card.last = None;
        if matches!(status, State::Active | State::Unavailable) {
            card.driver = None;
        }
    }
    // Keep our own reference until after unlocking, even on failure.
    drop(cards);
    drop(driver);
    result
}

/// A device handle can outlive the card's ability to answer individual queries.
#[derive(Default, PartialEq)]
struct Readings {
    busy: Option<f64>,
    encode: Option<f64>,
    decode: Option<f64>,
    memory: Option<(u64, u64)>,
    watts: Option<f64>,
    celsius: Option<f64>,
    mhz: Option<f64>,
}

impl Readings {
    fn sample(self) -> Option<NvidiaNow> {
        // A single real zero counts. Some drivers lack individual counters.
        if self == Self::default() {
            return None;
        }
        let (memory_used, memory_total) = self.memory.unwrap_or_default();
        Some(NvidiaNow {
            busy: self.busy.unwrap_or(f64::NAN),
            encode: self.encode.unwrap_or(f64::NAN),
            decode: self.decode.unwrap_or(f64::NAN),
            memory_used,
            memory_total,
            watts: self.watts.unwrap_or_default(),
            celsius: self.celsius.unwrap_or_default(),
            mhz: self.mhz.unwrap_or_default(),
        })
    }
}

/// A missing counter leaves the others usable. Losing the card or
/// driver invalidates the whole reading and ends the remaining queries.
pub(crate) fn nvml_counter<T>(result: Result<T, nvml_wrapper::error::NvmlError>) -> Result<Option<T>, nvml_wrapper::error::NvmlError> {
    use nvml_wrapper::error::NvmlError;
    match result {
        Err(e @ (NvmlError::GpuLost | NvmlError::ResetRequired | NvmlError::Uninitialized)) => Err(e),
        other => Ok(other.ok()),
    }
}

fn ask_nvidia(bus: &str, driver: &mut Option<Driver>) -> Option<Readings> {
    use nvml_wrapper::enum_wrappers::device::{Clock, TemperatureSensor};
    let driver = match driver {
        Some(existing) => {
            crate::gpu_tuning::check_nvml().ok()?;
            existing
        }
        slot @ None => slot.insert(Driver::new(crate::gpu_tuning::start_nvml().ok()?)),
    };
    let d = driver.device_by_pci_bus_id(bus).ok()?;
    let memory = nvml_counter(d.memory_info()).ok()?.map(|m| (m.used, m.total));
    Some(Readings {
        busy: nvml_counter(d.utilization_rates()).ok()?.map(|u| u.gpu as f64),
        encode: nvml_counter(d.encoder_utilization()).ok()?.map(|u| u.utilization as f64),
        decode: nvml_counter(d.decoder_utilization()).ok()?.map(|u| u.utilization as f64),
        memory,
        watts: nvml_counter(d.power_usage()).ok()?.map(|mw| mw as f64 / 1000.0),
        celsius: nvml_counter(d.temperature(TemperatureSensor::Gpu)).ok()?.map(|c| c as f64),
        mhz: nvml_counter(d.clock_info(Clock::Graphics)).ok()?.map(|c| c as f64),
    })
}

/// An xe GT's idle time so far (ms), and its clock now (MHz).
pub fn xe_idle_ms(gt: &Path) -> u64 {
    read(gt.join("gtidle/idle_residency_ms")).trim().parse().unwrap_or(0)
}

pub fn xe_mhz(gt: &Path) -> f64 {
    read(gt.join("freq0/act_freq")).trim().parse().unwrap_or(0.0)
}

/// What a GT does, by its name ("gt0-rc": render and compute; "gt1-mc":
/// media).
pub fn xe_gt_name(gt: &Path) -> &'static str {
    if read(gt.join("gtidle/name")).trim().ends_with("-mc") { "media" } else { "render" }
}

#[cfg(test)]
mod tests {
    #[test]
    fn the_preferred_gpu_keeps_the_first_meter() {
        let scratch = crate::test_dir::new("gpu-");
        let sys = scratch.path();
        let drm = sys.join("class/drm");
        for (name, pci, vendor, driver) in [("card0", "0000:01:00.0", "0x10de", "nvidia"), ("card1", "0000:02:00.0", "0x1002", "amdgpu")] {
            let card = drm.join(name);
            let device = sys.join("bus/pci/devices").join(pci);
            std::fs::create_dir_all(&card).unwrap();
            std::fs::create_dir_all(&device).unwrap();
            std::os::unix::fs::symlink(&device, card.join("device")).unwrap();
            std::os::unix::fs::symlink(sys.join("bus/pci/drivers").join(driver), device.join("driver")).unwrap();
            std::fs::write(device.join("class"), "0x030000").unwrap();
            std::fs::write(device.join("vendor"), vendor).unwrap();
            if driver == "nvidia" {
                std::fs::write(device.join("boot_vga"), "0").unwrap();
            } else {
                std::fs::write(device.join("gpu_busy_percent"), "0").unwrap();
            }
        }
        let probes = super::find_in(sys);
        assert_eq!(probes.iter().map(|p| (p.driver.as_str(), p.prefix.as_str())).collect::<Vec<_>>(), [("amdgpu", "gpu"), ("nvidia", "gpu1")]);
        std::fs::write(drm.join("card0/boot_display"), "1").unwrap();
        let probes = super::find_in(sys);
        assert_eq!(probes.iter().map(|p| (p.driver.as_str(), p.prefix.as_str())).collect::<Vec<_>>(), [("nvidia", "gpu"), ("amdgpu", "gpu1")]);
    }

    /// A GPU is as busy as its busiest engine: one encoding with its 3D
    /// engine idle is busy, and what an engine doesn't say isn't counted.
    #[test]
    fn as_busy_as_its_busiest_engine() {
        use super::{NvidiaNow, busiest};
        assert_eq!(busiest(&[3.0, 41.0, 0.0]), 41.0);
        assert_eq!(busiest(&[60.0, 60.0]), 60.0);
        assert_eq!(busiest(&[f64::NAN, 12.0]), 12.0);
        assert!(busiest(&[f64::NAN]).is_nan() && busiest(&[]).is_nan());
        let recording = NvidiaNow { busy: 2.0, encode: 38.0, decode: 0.0, memory_used: 0, memory_total: 0, watts: 0.0, celsius: 0.0, mhz: 0.0 };
        assert_eq!(recording.total(), 38.0);
    }

    #[test]
    fn a_disappearing_card_stays_busy_only_until_its_last_sampler_stops() {
        use super::{Kind, NvidiaReaders, Probe, Readings, find_in, nvidia_busy, nvidia_now_in};

        let sys = crate::test_dir::new("gpu-readers-");
        let bus = "00000000:fd:1c.1";
        let device = sys.path().join("card");
        std::fs::create_dir_all(device.join("power")).unwrap();
        std::fs::write(device.join("power/runtime_status"), "active").unwrap();
        let gpus = [Probe { device: device.clone(), kind: Kind::Nvidia { bus: bus.into() }, prefix: "gpu".into(), name: "Test".into(), driver: "nvidia".into() }];
        let first = NvidiaReaders::new(&gpus);
        let second = NvidiaReaders::new(&gpus);
        let sample = nvidia_now_in(sys.path(), &device, bus, |_, _| Some(Readings { busy: Some(81.0), ..Default::default() }));
        assert_eq!(sample.unwrap().total(), 81.0);
        // An unrelated discovery cannot read its directory this time.
        assert!(find_in(sys.path()).is_empty());
        drop(first);
        assert!(nvidia_busy(bus));
        std::fs::remove_dir_all(device).unwrap();
        drop(second);
        assert!(!nvidia_busy(bus));
    }

    #[test]
    fn an_earlier_driver_reply_cannot_replace_a_later_reading() {
        use super::{Readings, nvidia_busy, nvidia_now_in};
        use std::{sync::mpsc, time::Duration};

        let sys = crate::test_dir::new("gpu-overlap-");
        let device = sys.path().join("card");
        std::fs::create_dir_all(device.join("power")).unwrap();
        std::fs::write(device.join("power/runtime_status"), "active").unwrap();
        let bus = "00000000:fd:1e.1";
        let busy = || Some(Readings { encode: Some(78.0), ..Default::default() });
        for latest_ok in [false, true] {
            std::thread::scope(|scope| {
                let (started, entered) = mpsc::channel();
                let (resume, blocked) = mpsc::channel();
                let (root, gpu) = (sys.path(), &device);
                let earlier = scope.spawn(move || {
                    nvidia_now_in(root, gpu, bus, |_, _| {
                        started.send(()).unwrap();
                        let _ = blocked.recv_timeout(Duration::from_secs(3));
                        if latest_ok { None } else { busy() }
                    })
                });
                entered.recv_timeout(Duration::from_secs(3)).unwrap();
                let latest = nvidia_now_in(root, gpu, bus, |_, _| if latest_ok { busy() } else { None });
                let _ = resume.send(());
                assert_eq!(latest.is_some(), latest_ok);
                assert_eq!(earlier.join().unwrap().map(|n| n.total()), latest.map(|n| n.total()));
                assert_eq!(nvidia_busy(bus), latest_ok);
            });
        }
    }

    #[test]
    fn a_power_failure_after_an_overlapping_sample_invalidates_its_cached_zero() {
        use super::{Readings, nvidia_now_in};

        let sys = crate::test_dir::new("gpu-overlap-error-");
        let bus = "00000000:fd:1a.1";
        let device = sys.path().join("card");
        let power = device.join("power/runtime_status");
        std::fs::create_dir_all(device.join("power")).unwrap();
        std::fs::write(&power, "active").unwrap();
        let sample = |busy| nvidia_now_in(sys.path(), &device, bus, |_, _| Some(Readings { busy: Some(busy), ..Default::default() })).unwrap().total();
        let late = nvidia_now_in(sys.path(), &device, bus, |_, _| {
            // A second reader finishes first, while the card still answers.
            assert_eq!(sample(0.0), 0.0);
            std::fs::write(&power, "error").unwrap();
            Some(Readings { busy: Some(40.0), ..Default::default() })
        });
        assert!(late.is_none(), "the failed card appeared idle");
        std::fs::write(&power, "active").unwrap();
        assert_eq!(sample(81.0), 81.0, "the old zero survived recovery");
    }

    #[test]
    fn a_deskbar_sleep_reading_retires_the_idle_value_before_wake() {
        use super::{Kind, Probe, Readings, nvidia_now_in};
        let sys = crate::test_dir::new("gpu-widget-wake-");
        let bus = "00000000:fd:19.1";
        let device = sys.path().join("card");
        let power = device.join("power/runtime_status");
        std::fs::create_dir_all(device.join("power")).unwrap();
        let gpu = Probe { device: device.clone(), kind: Kind::Nvidia { bus: bus.into() }, prefix: "gpu".into(), name: "Card".into(), driver: "nvidia".into() };
        let mut meter = crate::meters::Reader::with_gpu(gpu);
        let sample = |busy| nvidia_now_in(sys.path(), &device, bus, |_, _| Some(Readings { busy: Some(busy), ..Default::default() })).unwrap().total();
        std::fs::write(&power, "active").unwrap();
        assert_eq!(sample(0.0), 0.0);
        std::fs::write(&power, "suspended").unwrap();
        let resting = meter.read(&olo_protocol::deskbar::Measure::Gpu { pci: None }).unwrap();
        assert_eq!(resting.note.as_deref(), Some("asleep"));
        std::fs::write(&power, "active").unwrap();
        assert_eq!(sample(64.0), 64.0, "Deskbar kept the idle reading from before sleep");
    }

    #[test]
    fn a_card_replaced_at_the_same_address_cannot_inherit_old_readings() {
        use super::{Readings, nvidia_busy, nvidia_now_in};
        let sys = crate::test_dir::new("gpu-replaced-");
        let device = sys.path().join("card");
        let add = || {
            std::fs::create_dir_all(device.join("power")).unwrap();
            std::fs::write(device.join("power/runtime_status"), "active").unwrap();
        };
        let bus = "00000000:fd:1d.1";
        let value = |n| Some(Readings { busy: Some(n), ..Default::default() });
        add();
        assert_eq!(nvidia_now_in(sys.path(), &device, bus, |_, _| value(0.0)).unwrap().total(), 0.0);
        std::fs::rename(&device, sys.path().join("first")).unwrap();
        add();
        assert_eq!(nvidia_now_in(sys.path(), &device, bus, |_, _| value(61.0)).unwrap().total(), 61.0);
        for (retired, replace) in [("second", true), ("third", false)] {
            let old = nvidia_now_in(sys.path(), &device, bus, |_, _| {
                std::fs::rename(&device, sys.path().join(retired)).unwrap();
                if replace {
                    add();
                }
                value(85.0)
            });
            assert!(old.is_none());
            assert!(!nvidia_busy(bus));
        }
    }

    #[test]
    fn failed_nvidia_queries_do_not_count_as_an_idle_card() {
        use super::{Readings, nvidia_busy, nvidia_now_in};

        let sys = crate::test_dir::new("gpu-readings-");
        let bus = "00000000:fe:1f.6";
        let device = sys.path().join(bus);
        std::fs::create_dir_all(device.join("power")).unwrap();
        std::fs::write(device.join("power/runtime_status"), "active\n").unwrap();
        let read = |values| nvidia_now_in(sys.path(), &device, bus, |_, _| Some(values));
        let encoding = read(Readings { encode: Some(54.0), ..Default::default() }).unwrap();
        assert_eq!(encoding.total(), 54.0);
        assert!(nvidia_busy(bus));
        assert!(read(Readings::default()).is_none(), "no driver query succeeded");
        assert!(!nvidia_busy(bus));
        let idle = read(Readings { busy: Some(0.0), ..Default::default() }).unwrap();
        assert_eq!(idle.total(), 0.0);
        assert_eq!(nvidia_now_in(sys.path(), &device, bus, |_, _| panic!("an idle card should be left alone")).unwrap().total(), 0.0);
        std::fs::write(device.join("power/runtime_status"), "error\n").unwrap();
        assert!(nvidia_now_in(sys.path(), &device, bus, |_, _| panic!("a failed card should be left alone")).is_none());
        std::fs::write(device.join("power/runtime_status"), "active\n").unwrap();
        let resumed = read(Readings { decode: Some(32.0), memory: Some((256, 1024)), ..Default::default() }).unwrap();
        assert_eq!((resumed.total(), resumed.memory_used, resumed.memory_total), (32.0, 256, 1024));
        assert!(nvidia_now_in(sys.path(), &device, bus, |_, _| None).is_none());
        assert!(!nvidia_busy(bus));

        // A driver can report memory without any engine counters.
        let partial = read(Readings { memory: Some((192, 1024)), ..Default::default() }).unwrap();
        assert_eq!((partial.memory_used, partial.memory_total), (192, 1024));
        assert!(partial.total().is_nan(), "memory alone was reported as 0% activity");
        let cached = nvidia_now_in(sys.path(), &device, bus, |_, _| panic!("kept an unmeasurable card awake")).unwrap();
        assert!(cached.total().is_nan());
    }

    #[test]
    fn a_card_lost_during_a_read_cannot_leave_a_cached_zero() {
        use super::{Readings, nvidia_busy, nvidia_now_in};

        let sys = crate::test_dir::new("gpu-lost-");
        let bus = "00000000:fd:1b.1";
        let device = sys.path().join(bus);
        let power = device.join("power/runtime_status");
        std::fs::create_dir_all(device.join("power")).unwrap();
        std::fs::write(&power, "active").unwrap();
        let stale = nvidia_now_in(sys.path(), &device, bus, |_, _| {
            // Memory was read just before the card failed.
            std::fs::write(&power, "error").unwrap();
            Some(Readings { memory: Some((256, 1024)), ..Default::default() })
        });
        std::fs::write(&power, "active").unwrap();
        let next = nvidia_now_in(sys.path(), &device, bus, |_, _| Some(Readings { encode: Some(74.0), ..Default::default() }));
        assert!(stale.is_none(), "showed a failed card as idle");
        assert_eq!(next.unwrap().total(), 74.0);
        assert!(nvidia_busy(bus));
    }

    /// A failed, sleeping or unloading driver must never receive a query.
    #[test]
    fn a_card_whose_power_management_failed_isnt_asked() {
        let scratch = crate::test_dir::new("gpu-failed-");
        let dir = scratch.path();
        std::fs::create_dir_all(dir.join("power")).unwrap();
        let status = dir.join("power/runtime_status");
        let sys = dir.join("sys");
        let no_query = || super::nvidia_now_in(&sys, dir, "00000000:ff:1f.7", |_, _| panic!("queried an unavailable driver"));
        for (said, asleep, failed) in [("active", false, false), ("suspended", true, false), ("error", false, true), ("suspending", false, false), ("resuming", false, false)] {
            std::fs::write(&status, format!("{said}\n")).unwrap();
            assert_eq!((super::asleep(dir), super::failed(dir)), (asleep, failed), "{said}");
            if said != "active" {
                assert!(no_query().is_none(), "{said}");
            }
        }
        // Its status unreadable: not asked.
        std::fs::remove_file(&status).unwrap();
        assert!(no_query().is_none());
        // A module of NVIDIA's on its way out, in a made-up /sys.
        std::fs::write(&status, "active\n").unwrap();
        std::fs::create_dir_all(sys.join("module/nvidia_uvm")).unwrap();
        std::fs::write(sys.join("module/nvidia_uvm/initstate"), "going\n").unwrap();
        assert!(no_query().is_none());
    }

    /// This computer's GPUs (`cargo test -- --ignored`).
    #[test]
    #[ignore]
    fn live() {
        for g in super::find() {
            eprintln!("{} {} ({}) {:?} asleep={}", g.prefix, g.name, g.driver, g.kind, super::asleep(&g.device));
        }
    }

    /// An NVIDIA GPU's engines, a line a second for `OLO_GPU_WATCH`
    /// seconds (10), while it's awake: run it beside something that
    /// encodes or decodes on the card (olo-video's ignored NVENC tests)
    /// to see the encoder's and decoder's figures move. It never wakes
    /// a sleeping card (`--ignored --nocapture`).
    #[test]
    #[ignore]
    fn watch_nvidia() {
        let seconds: u32 = std::env::var("OLO_GPU_WATCH").ok().and_then(|s| s.parse().ok()).unwrap_or(10);
        let Some((g, bus)) = super::find().into_iter().find_map(|g| match &g.kind {
            super::Kind::Nvidia { bus } => Some((g.clone(), bus.clone())),
            _ => None,
        }) else {
            return eprintln!("no NVIDIA GPU here");
        };
        let mut driver = None;
        for _ in 0..seconds {
            // (Asked every time, as `nvidia_now` asks a busy card: it
            // leaves an idle one alone for twenty seconds, which here
            // would be the whole watch.)
            match Some(()).filter(|()| super::askable(&g.device)).and_then(|()| super::ask_nvidia(&bus, &mut driver)?.sample()) {
                Some(n) => eprintln!("graphics {:3.0}%  encoder {:3.0}%  decoder {:3.0}%  as busy as {:3.0}%  ({:.0} W)", n.busy, n.encode, n.decode, n.total(), n.watts),
                None => eprintln!("asleep (or its library doesn't answer)"),
            }
            std::thread::sleep(std::time::Duration::from_secs(1));
        }
    }
}
