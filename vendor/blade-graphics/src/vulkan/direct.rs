//! One Vulkan driver, handed to the loader directly (Olo's).
//!
//! The Vulkan loader finds its drivers by loading every one installed
//! and asking each what it has: on a desktop with Mesa a dozen
//! libraries, and NVIDIA's where its driver is installed, which wakes
//! its card to answer (2.3 s a start on a laptop whose card slept, and
//! the card kept awake for a GPU the program never draws with). Olo
//! first kept NVIDIA's out with the loader's own variable, set in the
//! program's environment while the context was made (2026-11-04). That
//! told a card of NVIDIA's by its DRM card: on 2026-11-20, with that
//! card's display module stuck unloading and its DRM card gone, every
//! program loaded NVIDIA's driver again, for a card that no longer
//! answered (a window 684 ms after its program started where it takes
//! 55, and a program crashed in NVIDIA's library as it exited). And a
//! variable set and taken back in a running program is seen by
//! whatever else reads the environment or starts a child meanwhile.
//!
//! So a program is given the one driver of the GPU it draws on: the one
//! the computer started on, where that driver is one of Mesa's
//! (`libraries_of`). The library is found from the loader's own
//! manifests (read as the loader reads them: `library_path`), loaded
//! here, asked for the loader's interface as the loader would
//! (version 7, which handing a driver over needs), and handed to the
//! loader with `VK_LUNARG_direct_driver_loading`, exclusively: the
//! loader then loads no other, whatever else is installed and whatever
//! state it is in. What the driver has is asked of the driver (the
//! loader can't say it before the instance exists, and asking the
//! loader is what loads every driver).
//!
//! Measured (release builds, a test desktop on the GPU, ten starts each
//! in turn against the loader's way with NVIDIA's left out): a window
//! is listed 23 and 30 ms after its program starts where it took 55 and
//! 58, and a program has 3 MB less of its own written to (the loader's
//! way leaves lavapipe and LLVM mapped beside the driver in use).
//!
//! What it doesn't do: Mesa's Intel driver itself opens every DRM
//! render node there is to see whose it is, NVIDIA's among them, before
//! it looks at the vendor (anv_physical_device_try_create: the loader's
//! way did the same). Whether that open wakes a sleeping card isn't
//! known.
//!
//! Where it steps aside (`find` says None), the loader does as it
//! always did: the person or the compositor chose a device or drivers
//! themselves (`CHOSEN`, `__NV_PRIME_RENDER_OFFLOAD`: a test's
//! lavapipe, PRIME offload, or `ANVIL_DRM_DEVICE`); the
//! program runs with privilege, or in a Flatpak, or the loader has a
//! settings file (it is the loader's to decide then); a loader too old
//! to take a driver this way (`loader_takes_drivers`: an old one would
//! load every driver while refusing); no one GPU the computer started
//! on; a kernel driver not in the table (NVIDIA's own among them,
//! untried on a computer that draws with it); no manifest for it; a
//! library that won't load or doesn't speak the interface.
//! (`OLO_VULKAN_SOFTWARE=1` has one program drawn by Mesa's software
//! driver, handed over the same way: to tell a fault of the GPU's
//! driver from one of Olo's.)
//!
//! An explicit `OLO_RENDER_NODE` with a known Mesa driver selects that
//! driver and the physical device with the same DRM number. If that
//! fails, report the failure without trying another driver.
//!
//! For the boot GPU, where the instance couldn't be made or has no
//! device that will do: on a computer with a card of NVIDIA's beside
//! the GPU it started on (`needs_scoped_retry`), Mesa's software driver
//! is handed over the same way (`software`: slow, and it draws), since
//! the loader's own search there is what loads NVIDIA's driver; on any
//! other, the loader's own search, as before.

use ash::vk;
use std::{
    ffi, fs,
    path::{Path, PathBuf},
};

/// The loader's variables that choose drivers, which an exclusive list
/// would make of no effect; and NVIDIA's own, by which a person asks
/// for a program to be drawn on its card (PRIME render offload).
const CHOSEN: &[&str] = &[
    "VK_DRIVER_FILES",
    "VK_ICD_FILENAMES",
    "VK_ADD_DRIVER_FILES",
    "VK_LOADER_DRIVERS_SELECT",
    "VK_LOADER_DRIVERS_DISABLE",
    "DRI_PRIME",
    "MESA_VK_DEVICE_SELECT",
    "MESA_VK_DEVICE_SELECT_FORCE_DEFAULT_DEVICE",
    "VK_LOADER_DEVICE_SELECT",
    "VK_LOADER_DISABLE_SELECT",
    "NODEVICE_SELECT",
    "ANVIL_DRM_DEVICE",
];

fn requested_node() -> Option<ffi::OsString> {
    std::env::var_os("OLO_RENDER_NODE").filter(|v| !v.is_empty())
}

fn device_chosen() -> bool {
    requested_node().is_some() || loader_chosen()
}

fn loader_chosen() -> bool {
    CHOSEN
        .iter()
        .any(|name| std::env::var_os(name).is_some_and(|v| !v.is_empty()))
        || std::env::var_os("__NV_PRIME_RENDER_OFFLOAD").is_some_and(|v| v == "1")
}

/// Several adapters can share one Mesa driver. Match the character device
/// app_server opened, including when the session named a by-path symlink.
#[derive(Clone, Copy)]
pub(super) struct RenderNode {
    major: u32,
    minor: u32,
}

impl RenderNode {
    fn resolve(sys: &Path, path: &Path) -> Option<(Self, String)> {
        use std::os::unix::fs::{FileTypeExt, MetadataExt};
        let meta = path.metadata().ok()?;
        if !meta.file_type().is_char_device() {
            return None;
        }
        let (major, minor) = (libc::major(meta.rdev()), libc::minor(meta.rdev()));
        let node = sys
            .join(format!("dev/char/{major}:{minor}"))
            .canonicalize()
            .ok()?;
        let number = node.file_name()?.to_str()?.strip_prefix("renderD")?;
        if number.is_empty() || !number.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        let driver = fs::read_link(node.join("device/driver")).ok()?;
        Some((
            Self { major, minor },
            driver.file_name()?.to_str()?.to_owned(),
        ))
    }

    pub fn matches(self, drm: &vk::PhysicalDeviceDrmPropertiesEXT<'_>) -> bool {
        drm.has_render == vk::TRUE
            && drm.render_major == i64::from(self.major)
            && drm.render_minor == i64::from(self.minor)
    }
}

type GetInstanceProcAddr =
    unsafe extern "system" fn(vk::Instance, *const ffi::c_char) -> vk::PFN_vkVoidFunction;
type EnumerateInstanceExtensions = unsafe extern "system" fn(
    *const ffi::c_char,
    *mut u32,
    *mut vk::ExtensionProperties,
) -> vk::Result;

/// The drivers to hand the loader, loaded: for the program's life (an
/// instance made of them may outlive anything here, one that failed
/// part way too, and unloading a driver under an instance is what must
/// never happen; a driver is one library, mapped once).
pub(super) struct Drivers {
    infos: Vec<vk::DirectDriverLoadingInfoLUNARG<'static>>,
    /// The instance extensions they have, as they say.
    extensions: Vec<ffi::CString>,
    /// Their files' names, for the log.
    pub names: Vec<String>,
    pub node: Option<RenderNode>,
}

impl Drivers {
    /// What goes on the instance's chain.
    pub fn list(&self) -> vk::DirectDriverLoadingListLUNARG<'_> {
        vk::DirectDriverLoadingListLUNARG::default()
            .mode(vk::DirectDriverLoadingModeLUNARG::EXCLUSIVE)
            .drivers(&self.infos)
    }

    pub fn extensions(&self) -> Vec<&ffi::CStr> {
        self.extensions.iter().map(|e| e.as_c_str()).collect()
    }
}

/// On a hybrid with a non-NVIDIA boot renderer, ordinary enumeration can
/// enter the proprietary driver. Use a software candidate on the retry.
pub(super) fn needs_scoped_retry(boot: impl FnOnce() -> Option<String>) -> bool {
    let sys = Path::new("/sys");
    !device_chosen() && boot().as_deref() != Some("nvidia") && nvidia_beside_another(sys)
}

/// Whether there is a card of NVIDIA's under `sys` (a `/sys`; a PCI
/// display device of its) and another GPU to draw with (a DRM card
/// whose driver isn't NVIDIA's).
pub(super) fn nvidia_beside_another(sys: &Path) -> bool {
    let read = |p: PathBuf| fs::read_to_string(p).unwrap_or_default().trim().to_owned();
    let nvidia = fs::read_dir(sys.join("bus/pci/devices"))
        .into_iter()
        .flatten()
        .flatten()
        .any(|e| {
            read(e.path().join("vendor")) == "0x10de"
                && read(e.path().join("class")).starts_with("0x03")
        });
    let another = fs::read_dir(sys.join("class/drm"))
        .into_iter()
        .flatten()
        .flatten()
        .any(|e| {
            let name = e.file_name();
            let name = name.to_string_lossy();
            name.strip_prefix("card")
                .is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
                && fs::read_link(e.path().join("device/driver"))
                    .is_ok_and(|d| d.file_name().is_some_and(|n| n != "nvidia"))
        });
    nvidia && another
}

/// Whether the Vulkan loader here takes a driver handed to it: its
/// version (what `vkEnumerateInstanceVersion` says is the loader's own)
/// from 1.3.240, a few releases after the extension came. One from
/// before looks for every driver installed as an instance is made, and
/// only then says it doesn't know the extension: trying would be what
/// loads them all.
pub(super) fn loader_takes_drivers(loader_version: u32) -> bool {
    loader_version >= vk::make_api_version(0, 1, 3, 240)
}

/// Only a known Mesa render node can narrow the loader's search.
/// A deliberate loader, PRIME or software selection still wins.
pub(super) fn explicit() -> Result<Option<Drivers>, crate::NotSupportedError> {
    let Some(path) = requested_node() else {
        return Ok(None);
    };
    if loader_chosen() || std::env::var_os("OLO_HEADLESS_RENDERER").is_some_and(|v| v == "software")
    {
        return Ok(None);
    }
    if std::env::var_os("OLO_VULKAN_SOFTWARE").is_some_and(|v| v == "1") {
        return Ok(software());
    }
    let Some(dirs) = direct_dirs() else {
        return Ok(None);
    };
    let Some((node, driver)) = RenderNode::resolve(Path::new("/sys"), Path::new(&path)) else {
        log::warn!("Vulkan: cannot identify OLO_RENDER_NODE {path:?}, using the loader");
        return Ok(None);
    };
    let wanted = libraries_of(&driver);
    if wanted.is_empty() {
        return Ok(None);
    }
    let mut drivers = load(wanted, &driver, &dirs).ok_or_else(|| {
        log::error!("Vulkan: cannot load the {driver} driver for OLO_RENDER_NODE {path:?}");
        crate::NotSupportedError::NoSupportedDeviceFound
    })?;
    drivers.node = Some(node);
    Ok(Some(drivers))
}

/// The drivers of the GPU the computer started on, if this is the way
/// to go here (the module's words).
pub(super) fn find(boot: impl FnOnce() -> Option<String>) -> Option<Drivers> {
    if device_chosen() {
        return None;
    }
    // (Asked for by the person, to tell a fault of the GPU's driver from
    // one of Olo's: this program drawn by Mesa's software driver.)
    if std::env::var_os("OLO_VULKAN_SOFTWARE").is_some_and(|v| v == "1") {
        return software();
    }
    let driver = boot()?;
    let wanted = libraries_of(&driver);
    if wanted.is_empty() {
        log::info!("Vulkan: no driver known here for the kernel's {driver}: every driver asked");
        return None;
    }
    for_libraries(wanted, &driver)
}

pub(super) fn software() -> Option<Drivers> {
    for_libraries(&["libvulkan_lvp.so"], "lavapipe")
}

fn for_libraries(wanted: &[&str], driver: &str) -> Option<Drivers> {
    load(wanted, driver, &direct_dirs()?)
}

fn direct_dirs() -> Option<Vec<PathBuf>> {
    if unsafe { libc::getauxval(libc::AT_SECURE) != 0 || libc::geteuid() == 0 }
        || Path::new("/.flatpak-info").exists()
    {
        return None;
    }
    let dirs = manifest_dirs();
    if dirs.iter().filter_map(|d| d.parent()).any(|vulkan| {
        vulkan
            .join("loader_settings.d/vk_loader_settings.json")
            .exists()
    }) {
        return None;
    }
    Some(dirs)
}

fn load(wanted: &[&str], driver: &str, dirs: &[PathBuf]) -> Option<Drivers> {
    let found = installed(wanted, dirs);
    let mut drivers = Drivers {
        infos: Vec::new(),
        extensions: Vec::new(),
        names: Vec::new(),
        node: None,
    };
    for path in found {
        let name = path.file_name()?.to_str()?;
        if drivers.names.iter().any(|loaded| loaded == name) {
            continue;
        }
        // SAFETY: a Vulkan driver the loader would load itself.
        let Ok(library) = (unsafe { libloading::Library::new(&path) }) else {
            continue;
        };
        // SAFETY: the driver interface's entry, of this type.
        let entry =
            match unsafe { library.get::<GetInstanceProcAddr>(b"vk_icdGetInstanceProcAddr\0") } {
                Ok(entry) => *entry,
                Err(_) => continue,
            };
        type Negotiate = unsafe extern "system" fn(*mut u32) -> vk::Result;
        let Some(negotiate) = (unsafe {
            entry(
                vk::Instance::null(),
                c"vk_icdNegotiateLoaderICDInterfaceVersion".as_ptr(),
            )
        }) else {
            continue;
        };
        let negotiate: Negotiate = unsafe { std::mem::transmute(negotiate) };
        let mut version = 7;
        if unsafe { negotiate(&mut version) } != vk::Result::SUCCESS || version < 7 {
            continue;
        }
        // (Loaded for good: the struct's words.)
        std::mem::forget(library);
        // SAFETY: the entry asked for a global function by name.
        for name in unsafe { extensions_of(entry) } {
            if !drivers.extensions.contains(&name) {
                drivers.extensions.push(name);
            }
        }
        drivers.infos.push(
            vk::DirectDriverLoadingInfoLUNARG::default().pfn_get_instance_proc_addr(Some(entry)),
        );
        drivers.names.push(path.file_name().map_or_else(
            || path.display().to_string(),
            |n| n.to_string_lossy().into_owned(),
        ));
    }
    if drivers.infos.is_empty() {
        log::info!("Vulkan: no working direct driver for the kernel's {driver}");
        return None;
    }
    Some(drivers)
}

/// The instance extensions a driver has, asked of the driver.
unsafe fn extensions_of(entry: GetInstanceProcAddr) -> Vec<ffi::CString> {
    let Some(function) = entry(
        vk::Instance::null(),
        b"vkEnumerateInstanceExtensionProperties\0".as_ptr().cast(),
    ) else {
        return Vec::new();
    };
    let enumerate: EnumerateInstanceExtensions = std::mem::transmute(function);
    for _ in 0..3 {
        let mut count = 0;
        if enumerate(std::ptr::null(), &mut count, std::ptr::null_mut()) != vk::Result::SUCCESS
            || count > 16_384
        {
            break;
        }
        let mut properties = vec![vk::ExtensionProperties::default(); count as usize];
        match enumerate(std::ptr::null(), &mut count, properties.as_mut_ptr()) {
            vk::Result::INCOMPLETE => continue,
            vk::Result::SUCCESS if count as usize <= properties.len() => {
                return properties[..count as usize]
                    .iter()
                    .map(|p| p.extension_name_as_c_str().map(|s| s.to_owned()))
                    .collect::<Result<Vec<_>, _>>()
                    .unwrap_or_default();
            }
            _ => break,
        }
    }
    Vec::new()
}

/// The driver suggested by the kernel's boot marker or the DRM
/// topology. No driver is suggested where the evidence conflicts.
pub(super) fn boot_driver(sys: &Path) -> Option<String> {
    olo_boot_gpu::started_on(sys)?.gpu.driver
}

/// The Vulkan drivers' libraries for a kernel driver, by their files'
/// names: Mesa's. Two for i915: which of them takes the GPU is the
/// GPU's generation, which each driver knows of itself. Not NVIDIA's
/// own driver (the kernel's `nvidia`): whether its library can be
/// handed over this way hasn't been tried on a computer that draws
/// with it, so there the loader does as it always did.
pub(super) fn libraries_of(kernel_driver: &str) -> &'static [&'static str] {
    match kernel_driver {
        "xe" => &["libvulkan_intel.so"],
        "i915" => &["libvulkan_intel.so", "libvulkan_intel_hasvk.so"],
        // (RADV is amdgpu's: the older `radeon` kernel driver has no
        // Vulkan driver.)
        "amdgpu" => &["libvulkan_radeon.so"],
        "nouveau" => &["libvulkan_nouveau.so"],
        "asahi" => &["libvulkan_asahi.so"],
        // (The drivers that render, not the display-only ones that go
        // with them: vc4, msm_dpu.)
        "virtio_gpu" => &["libvulkan_virtio.so"],
        "msm" => &["libvulkan_freedreno.so"],
        "panfrost" | "panthor" => &["libvulkan_panfrost.so"],
        "v3d" => &["libvulkan_broadcom.so"],
        "powervr" => &["libvulkan_powervr_mesa.so"],
        _ => &[],
    }
}

/// Where the loader looks for drivers' manifests on Linux, in its
/// order: the configuration folders, then the data folders.
fn manifest_dirs() -> Vec<PathBuf> {
    let var = |name: &str| std::env::var_os(name).filter(|v| !v.is_empty());
    let home = var("HOME").map(PathBuf::from);
    let mut dirs: Vec<PathBuf> = Vec::new();
    dirs.extend(
        var("XDG_CONFIG_HOME")
            .map(PathBuf::from)
            .or_else(|| home.as_ref().map(|h| h.join(".config"))),
    );
    match var("XDG_CONFIG_DIRS") {
        Some(list) => dirs.extend(std::env::split_paths(&list)),
        None => dirs.push("/etc/xdg".into()),
    }
    dirs.push("/etc".into());
    dirs.extend(
        var("XDG_DATA_HOME")
            .map(PathBuf::from)
            .or_else(|| home.as_ref().map(|h| h.join(".local/share"))),
    );
    match var("XDG_DATA_DIRS") {
        Some(list) => dirs.extend(std::env::split_paths(&list)),
        None => dirs.extend(["/usr/local/share".into(), "/usr/share".into()]),
    }
    dirs.into_iter()
        .filter(|d| d.is_absolute())
        .map(|d| d.join("vulkan/icd.d"))
        .collect()
}

/// Of the drivers the manifests in `dirs` name, those whose library's
/// file is one of `wanted`, in `wanted`'s order, each once: its path as
/// the loader would load it (a manifest's own, one beside the manifest,
/// or a bare name for the system to find).
pub(super) fn installed(wanted: &[&str], dirs: &[PathBuf]) -> Vec<PathBuf> {
    let mut named: Vec<PathBuf> = Vec::new();
    for dir in dirs {
        let Ok(entries) = fs::read_dir(dir) else {
            continue;
        };
        let mut files: Vec<PathBuf> = entries
            .flatten()
            .map(|e| e.path())
            .filter(|p| p.extension().is_some_and(|x| x == "json"))
            .collect();
        files.sort();
        for file in files {
            let Some(library) = fs::read_to_string(&file)
                .ok()
                .and_then(|text| library_path(&text))
            else {
                continue;
            };
            let library = PathBuf::from(library);
            named.push(
                if library.is_absolute() || library.components().count() == 1 {
                    library
                } else {
                    dir.join(library)
                },
            );
        }
    }
    let mut found = Vec::new();
    for name in wanted {
        for path in named
            .iter()
            .filter(|p| p.file_name().is_some_and(|n| n == *name))
        {
            if !found.contains(path) {
                found.push(path.clone());
            }
        }
    }
    found
}

/// A manifest's `library_path` (its text is JSON; this reads the one
/// string, with its escapes).
pub(super) fn library_path(manifest: &str) -> Option<String> {
    let manifest: serde_json::Value = serde_json::from_str(manifest).ok()?;
    match manifest.get("file_format_version")?.as_str()? {
        "1.0.0" | "1.0.1" => {}
        _ => return None,
    }
    let icd = manifest.get("ICD")?;
    let api = icd.get("api_version")?.as_str()?;
    if api.split('.').next()? != "1"
        || icd.get("is_portability_driver").and_then(|v| v.as_bool()) == Some(true)
    {
        return None;
    }
    if let Some(arch) = icd.get("library_arch") {
        let bits = arch.as_str()?.parse::<u32>().ok()?;
        if bits != usize::BITS {
            return None;
        }
    }
    let path = icd.get("library_path")?.as_str()?;
    (!path.is_empty() && !path.as_bytes().contains(&0)).then(|| path.to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("blade-direct-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn card(sys: &Path, name: &str, driver: &str, boot: Option<&str>) {
        let device = sys.join("devices").join(name);
        fs::create_dir_all(&device).unwrap();
        fs::create_dir_all(sys.join("drivers").join(driver)).unwrap();
        std::os::unix::fs::symlink(sys.join("drivers").join(driver), device.join("driver"))
            .unwrap();
        if let Some(boot) = boot {
            fs::write(device.join("boot_vga"), format!("{boot}\n")).unwrap();
        }
        fs::create_dir_all(sys.join("class/drm").join(name)).unwrap();
        std::os::unix::fs::symlink(&device, sys.join("class/drm").join(name).join("device"))
            .unwrap();
    }

    #[test]
    fn the_gpu_the_computer_started_on() {
        let scratch = tempfile::tempdir().unwrap();
        let sys = scratch.path();
        assert_eq!(boot_driver(sys), None);
        card(sys, "card0", "nvidia", Some("0"));
        card(sys, "card1", "amdgpu", None);
        // A connector is not a card.
        fs::create_dir_all(sys.join("class/drm/card1-eDP-1")).unwrap();
        assert_eq!(boot_driver(sys).as_deref(), Some("amdgpu"));
        fs::write(sys.join("class/drm/card0/boot_display"), "1").unwrap();
        assert_eq!(boot_driver(sys).as_deref(), Some("nvidia"));
        fs::write(sys.join("class/drm/card1/boot_display"), "1").unwrap();
        assert_eq!(boot_driver(sys), None);
    }

    #[test]
    fn the_named_render_node_selects_one_driver_and_one_adapter() {
        use std::os::unix::fs::{symlink, MetadataExt};
        let scratch = tempfile::tempdir().unwrap();
        let sys = scratch.path();
        card(sys, "card0", "nvidia", Some("1"));
        card(sys, "renderD128", "xe", None);
        // A harmless character device stands in for the chosen node.
        let alias = sys.join("render");
        symlink("/dev/null", &alias).unwrap();
        let id = alias.metadata().unwrap().rdev();
        let (major, minor) = (libc::major(id), libc::minor(id));
        let link = sys.join(format!("dev/char/{major}:{minor}"));
        fs::create_dir_all(link.parent().unwrap()).unwrap();
        symlink(sys.join("class/drm/renderD128"), &link).unwrap();
        let (node, driver) = RenderNode::resolve(sys, &alias).unwrap();
        assert_eq!(libraries_of(&driver), ["libvulkan_intel.so"]);
        let drm = vk::PhysicalDeviceDrmPropertiesEXT::default()
            .has_render(true)
            .render_major(major.into())
            .render_minor(minor.into());
        assert!(node.matches(&drm));
        assert!(!node.matches(&drm.render_minor(i64::from(minor) + 1)));
        assert!(!node.matches(&drm.has_render(false)));
        fs::remove_file(&link).unwrap();
        symlink(sys.join("class/drm/card0"), &link).unwrap();
        assert!(RenderNode::resolve(sys, &alias).is_none());
    }

    #[test]
    fn a_loader_that_takes_a_driver_handed_to_it() {
        assert!(!loader_takes_drivers(vk::make_api_version(0, 1, 2, 198)));
        assert!(!loader_takes_drivers(vk::make_api_version(0, 1, 3, 239)));
        assert!(loader_takes_drivers(vk::make_api_version(0, 1, 3, 240)));
        assert!(loader_takes_drivers(vk::make_api_version(0, 1, 4, 350)));
    }

    /// NVIDIA's card is known by the PCI bus: with its DRM card gone
    /// (its display module unloaded, or stuck unloading) it is still
    /// beside the GPU that draws.
    #[test]
    fn nvidias_card_beside_another_gpu() {
        let sys = scratch("aside");
        let pci = |address: &str, vendor: &str, class: &str| {
            let dir = sys.join("bus/pci/devices").join(address);
            fs::create_dir_all(&dir).unwrap();
            fs::write(dir.join("vendor"), format!("{vendor}\n")).unwrap();
            fs::write(dir.join("class"), format!("{class}\n")).unwrap();
        };
        assert!(!nvidia_beside_another(&sys));
        card(&sys, "card0", "xe", Some("1"));
        pci("0000:00:02.0", "0x8086", "0x030000");
        assert!(!nvidia_beside_another(&sys), "no card of NVIDIA's");
        // (Its sound function isn't a card.)
        pci("0000:01:00.1", "0x10de", "0x040300");
        assert!(!nvidia_beside_another(&sys));
        pci("0000:01:00.0", "0x10de", "0x030000");
        assert!(
            nvidia_beside_another(&sys),
            "known with no DRM card of its own"
        );
        card(&sys, "card1", "nvidia", Some("0"));
        assert!(nvidia_beside_another(&sys));
        // Only NVIDIA's to draw with: never left out.
        let sys = scratch("aside-only");
        let dir = sys.join("bus/pci/devices/0000:01:00.0");
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("vendor"), "0x10de\n").unwrap();
        fs::write(dir.join("class"), "0x030000\n").unwrap();
        card(&sys, "card0", "nvidia", Some("1"));
        assert!(!nvidia_beside_another(&sys));
    }

    #[test]
    fn a_manifests_library() {
        let intel = "{\n    \"ICD\": {\n        \"api_version\": \"1.4.335\",\n        \"library_arch\": \"64\",\n        \"library_path\": \"/usr/lib64/libvulkan_intel.so\"\n    },\n    \"file_format_version\": \"1.0.1\"\n}";
        assert_eq!(
            library_path(intel).as_deref(),
            Some("/usr/lib64/libvulkan_intel.so")
        );
        assert_eq!(
            library_path(r#"{"file_format_version":"1.0.0","ICD":{"api_version":"1.4.0","library_path":"libGLX_nvidia.so.0"}}"#).as_deref(),
            Some("libGLX_nvidia.so.0")
        );
        assert_eq!(
            library_path(r#"{"file_format_version":"1.0.1","ICD": {"api_version":"1.4.0","library_path" : "C:\\drivers\\a\/b\u0041.dll"}}"#).as_deref(),
            Some("C:\\drivers\\a/bA.dll")
        );
        assert_eq!(library_path("{\"ICD\": {}}"), None);
        assert_eq!(library_path("{\"library_path\": \"unfinished"), None);
    }

    /// The drivers installed for a kernel driver, from manifests as the
    /// loader reads them: an absolute path, one beside its manifest, a
    /// bare name; the first folder's wins; what isn't wanted isn't taken.
    #[test]
    fn the_drivers_installed_for_a_kernel_driver() {
        let root = scratch("manifests");
        let (etc, share) = (
            root.join("etc/vulkan/icd.d"),
            root.join("share/vulkan/icd.d"),
        );
        fs::create_dir_all(&etc).unwrap();
        fs::create_dir_all(&share).unwrap();
        let manifest = |dir: &Path, name: &str, library: &str| {
            fs::write(
                dir.join(name),
                format!(
                    "{{\"file_format_version\":\"1.0.1\",\"ICD\": {{\"library_path\": \"{library}\", \"api_version\": \"1.4.0\"}}}}"
                ),
            )
            .unwrap()
        };
        manifest(
            &share,
            "intel_icd.x86_64.json",
            "/usr/lib64/libvulkan_intel.so",
        );
        manifest(
            &share,
            "intel_hasvk_icd.x86_64.json",
            "/usr/lib64/libvulkan_intel_hasvk.so",
        );
        manifest(&share, "lvp_icd.x86_64.json", "/usr/lib64/libvulkan_lvp.so");
        manifest(&share, "nvidia_icd.x86_64.json", "libGLX_nvidia.so.0");
        manifest(
            &share,
            "radeon_icd.x86_64.json",
            "../../../lib64/libvulkan_radeon.so",
        );
        fs::write(
            share.join("notes.txt"),
            "\"library_path\": \"/usr/lib64/libvulkan_intel.so\"",
        )
        .unwrap();
        let dirs = [etc.clone(), share.clone(), root.join("nowhere")];
        assert_eq!(
            installed(libraries_of("xe"), &dirs),
            [PathBuf::from("/usr/lib64/libvulkan_intel.so")]
        );
        assert_eq!(
            installed(libraries_of("i915"), &dirs),
            [
                PathBuf::from("/usr/lib64/libvulkan_intel.so"),
                PathBuf::from("/usr/lib64/libvulkan_intel_hasvk.so")
            ]
        );
        // (A bare name, for the system to find: as a manifest may say.)
        assert_eq!(
            installed(&["libGLX_nvidia.so.0"], &dirs),
            [PathBuf::from("libGLX_nvidia.so.0")]
        );
        // NVIDIA's own driver isn't handed over: the loader's way there.
        assert!(libraries_of("nvidia").is_empty());
        assert_eq!(
            installed(libraries_of("amdgpu"), &dirs),
            [share.join("../../../lib64/libvulkan_radeon.so")]
        );
        assert!(installed(libraries_of("nouveau"), &dirs).is_empty());
        assert!(installed(libraries_of("simpledrm"), &dirs).is_empty());
        // An administrator's manifest for the same driver comes first.
        manifest(
            &etc,
            "intel_icd.x86_64.json",
            "/opt/mesa/lib64/libvulkan_intel.so",
        );
        assert_eq!(
            installed(libraries_of("xe"), &dirs),
            [
                PathBuf::from("/opt/mesa/lib64/libvulkan_intel.so"),
                PathBuf::from("/usr/lib64/libvulkan_intel.so")
            ]
        );
    }
}
