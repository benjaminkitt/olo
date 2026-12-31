//! Olo: what the compositor says of the dmabufs it takes (linux-dmabuf):
//! the layouts of each format, and the GPU it draws with.
//!
//! Version 4 says both in its feedback, a run of events that counts only
//! once `done` ends it, and sends none of version 3's. Version 3 sends
//! each layout as an event of its own and never names the GPU.

use std::{
    cell::RefCell,
    fs::File,
    os::{
        fd::{AsFd as _, OwnedFd},
        unix::fs::FileExt as _,
    },
    path::PathBuf,
    rc::Rc,
};

use anyhow::Context as _;
use rustc_hash::{FxHashMap, FxHashSet};
use wayland_client::{Connection, Dispatch, Proxy as _, QueueHandle, globals::GlobalList};
use wayland_protocols::wp::linux_dmabuf::zv1::client::{
    zwp_linux_buffer_params_v1::ZwpLinuxBufferParamsV1,
    zwp_linux_dmabuf_feedback_v1::{self, ZwpLinuxDmabufFeedbackV1},
    zwp_linux_dmabuf_v1::{self, ZwpLinuxDmabufV1},
};

use super::client::WaylandClientStatePtr;
use crate::{ExternalBuffer, ExternalLayouts, util::ResultExt as _};

/// An entry of the format table: a format, four unused bytes and a
/// modifier.
const ENTRY: usize = 16;
/// As many layouts as a tranche's 16-bit numbers can name.
const MAX_LAYOUTS: usize = 1 << 16;
/// As many GPUs as are kept apart until the feedback's `done`.
const MAX_GPUS: usize = 16;

/// linux-dmabuf, with what the compositor says of it.
#[derive(Clone)]
pub struct Dmabuf {
    pub(super) proxy: ZwpLinuxDmabufV1,
    pub(super) known: Rc<RefCell<Dmabufs>>,
}

impl Dmabuf {
    pub(super) fn gpu(&self) -> Option<u64> {
        self.known.borrow().gpu
    }

    /// Binds linux-dmabuf and, where the compositor has version 4, asks
    /// for its feedback. The answer is there after the next roundtrip.
    pub(super) fn bind(globals: &GlobalList, qh: &QueueHandle<WaylandClientStatePtr>) -> Option<Self> {
        let proxy: ZwpLinuxDmabufV1 = globals.bind(qh, 3..=4, ()).ok()?;
        if proxy.version() >= zwp_linux_dmabuf_v1::REQ_GET_DEFAULT_FEEDBACK_SINCE {
            // (Kept by the connection: the compositor sends it again when
            // what it says changes.)
            proxy.get_default_feedback(qh, ());
        }
        Some(Self::new(proxy))
    }

    pub(super) fn new(proxy: ZwpLinuxDmabufV1) -> Self {
        Dmabuf { proxy, known: Rc::new(RefCell::new(Dmabufs::new("/sys/dev/char"))) }
    }

    /// Hands the compositor `buffer`'s planes, to make a buffer of. None
    /// if it doesn't take the layout. It may have when the picture was
    /// made, before the desktop moved to another GPU, and asking for one
    /// it no longer takes can end the connection.
    pub(super) fn params<U: Send + Sync + 'static>(&self, buffer: &ExternalBuffer, qh: &QueueHandle<WaylandClientStatePtr>, data: U) -> Option<ZwpLinuxBufferParamsV1>
    where
        WaylandClientStatePtr: Dispatch<ZwpLinuxBufferParamsV1, U>,
    {
        if !self.known.borrow().layouts.known.contains(&(buffer.fourcc, buffer.modifier)) {
            return None;
        }
        let params = self.proxy.create_params(qh, data);
        for (i, plane) in buffer.planes.iter().enumerate() {
            params.add(plane.fd.as_fd(), i as u32, plane.offset, plane.stride, (buffer.modifier >> 32) as u32, buffer.modifier as u32);
        }
        Some(params)
    }
}

/// Each layout once: a format's modifiers in the order they came, which
/// is the compositor's order of preference.
#[derive(Default)]
struct Layouts {
    of: FxHashMap<u32, Vec<u64>>,
    known: FxHashSet<(u32, u64)>,
}

impl Layouts {
    fn add(&mut self, format: u32, modifier: u64) {
        if self.known.len() < MAX_LAYOUTS && self.known.insert((format, modifier)) {
            self.of.entry(format).or_default().push(modifier);
        }
    }

    fn extend(&mut self, more: &Layouts) {
        for (&format, modifiers) in &more.of {
            modifiers.iter().for_each(|&modifier| self.add(format, modifier));
        }
    }
}

/// The hardware behind a device number. A GPU's card and its render node
/// have a number each, and the compositor can use both.
#[derive(Clone, PartialEq, Eq)]
enum Gpu {
    /// The device in the kernel's tree.
    Listed(PathBuf),
    /// The number itself, where the kernel doesn't list it.
    Unlisted(u64),
}

/// Layouts that suit one device.
#[derive(Default)]
struct Tranche {
    device: Option<u64>,
    layouts: Layouts,
}

/// Feedback on its way, until its `done`.
#[derive(Default)]
struct Feedback {
    main: Option<(u64, Gpu)>,
    tranche: Tranche,
    /// The layouts of every tranche that has ended.
    all: Layouts,
    /// The same for each GPU, whichever of its numbers a tranche had. A
    /// GPU in here has all of its layouts so far.
    gpus: Vec<(Gpu, Layouts)>,
    /// A GPU was left out.
    left_out: bool,
    /// Layouts of the main GPU may have been left out.
    unsure: bool,
}

pub(super) struct Dmabufs {
    /// Where the kernel lists devices by their number.
    devices: PathBuf,
    layouts: Layouts,
    /// The GPU the layouts are for, by its DRM device number.
    gpu: Option<u64>,
    /// The last format table, which the tranches' numbers are of.
    table: Vec<(u32, u64)>,
    coming: Feedback,
}

impl Dmabufs {
    pub(super) fn new(devices: impl Into<PathBuf>) -> Self {
        Dmabufs { devices: devices.into(), layouts: Layouts::default(), gpu: None, table: Vec::new(), coming: Feedback::default() }
    }

    pub(super) fn layouts(&self, fourcc: u32) -> ExternalLayouts {
        // A valid main tranche still identifies the desktop when the
        // requested format is missing. Never substitute another GPU's layouts.
        let gpu = self.gpu.filter(|_| !self.layouts.known.is_empty());
        ExternalLayouts { modifiers: self.layouts.of.get(&fourcc).cloned().unwrap_or_default(), gpu, bitmap_only: false }
    }

    /// A layout as version 3 says it.
    pub(super) fn add(&mut self, format: u32, modifier: u64) {
        self.layouts.add(format, modifier);
    }

    fn feedback(&mut self, event: zwp_linux_dmabuf_feedback_v1::Event) {
        use zwp_linux_dmabuf_feedback_v1::Event;
        match event {
            Event::FormatTable { fd, size } => self.table = read_table(fd, size).log_err().unwrap_or_default(),
            Event::MainDevice { device } => {
                self.coming.main = device_number(&device).map(|number| (number, self.hardware(number)));
                let coming = &mut self.coming;
                let kept = |main: &Gpu| coming.gpus.iter().any(|(gpu, _)| gpu == main);
                coming.unsure = coming.left_out && !coming.main.as_ref().is_some_and(|(_, main)| kept(main));
            }
            Event::TrancheTargetDevice { device } => self.coming.tranche.device = device_number(&device),
            Event::TrancheFormats { indices } => {
                let numbers = indices.as_chunks().0.iter().map(|n| usize::from(u16::from_ne_bytes(*n)));
                numbers.filter_map(|n| self.table.get(n)).for_each(|&(format, modifier)| self.coming.tranche.layouts.add(format, modifier));
            }
            Event::TrancheDone => self.tranche_done(),
            Event::Done => self.settle(),
            // (A tranche's flags say whether its buffers may go straight
            // to a display. The compositor takes them either way.)
            _ => {}
        }
    }

    fn tranche_done(&mut self) {
        let Tranche { device, layouts } = std::mem::take(&mut self.coming.tranche);
        let gpu = device.map(|number| self.hardware(number));
        let coming = &mut self.coming;
        coming.all.extend(&layouts);
        let Some(gpu) = gpu else { return };
        if let Some((_, same)) = coming.gpus.iter_mut().find(|(its, _)| *its == gpu) {
            same.extend(&layouts);
        } else if coming.gpus.len() < MAX_GPUS {
            coming.gpus.push((gpu, layouts));
        } else {
            coming.left_out = true;
            // The main GPU takes another's place, unless some of its own
            // layouts may be gone already.
            if !coming.unsure && coming.main.as_ref().is_some_and(|(_, main)| *main == gpu) {
                coming.gpus[MAX_GPUS - 1] = (gpu, layouts);
            }
        }
    }

    /// The feedback that came takes the place of the last.
    fn settle(&mut self) {
        let Feedback { main, all, gpus, unsure, .. } = std::mem::take(&mut self.coming);
        let ours = main.and_then(|(number, main)| Some((number, gpus.into_iter().find(|(gpu, _)| *gpu == main)?.1)));
        (self.gpu, self.layouts) = match ours {
            // Another GPU's tranche has layouts the desktop's can't read.
            Some((number, layouts)) => (Some(number), layouts),
            // Whose layouts these are isn't known, so no GPU is named with
            // them. None are taken if the main one may have been left out,
            // since all of these could be other GPUs'.
            None => (None, if unsure { Layouts::default() } else { all }),
        };
    }

    fn hardware(&self, number: u64) -> Gpu {
        let listed = self.devices.join(format!("{}:{}/device", libc::major(number), libc::minor(number))).canonicalize();
        listed.map_or(Gpu::Unlisted(number), Gpu::Listed)
    }
}

/// A `dev_t` as it came. Anything of another length is none, as is 0,
/// which no device has.
fn device_number(bytes: &[u8]) -> Option<u64> {
    bytes.try_into().ok().map(u64::from_ne_bytes).filter(|device| *device != 0)
}

/// Read, never mapped: a file cut short under a mapping ends the program.
fn read_table(fd: OwnedFd, size: u32) -> anyhow::Result<Vec<(u32, u64)>> {
    let size = size as usize;
    anyhow::ensure!((ENTRY..=ENTRY * MAX_LAYOUTS).contains(&size) && size.is_multiple_of(ENTRY), "linux-dmabuf: a format table of {size} bytes");
    let mut table = vec![0; size];
    File::from(fd).read_exact_at(&mut table, 0).with_context(|| format!("linux-dmabuf: reading the {size} bytes of the format table"))?;
    let entry = |e: &[u8; ENTRY]| (u32::from_ne_bytes([e[0], e[1], e[2], e[3]]), u64::from_ne_bytes([e[8], e[9], e[10], e[11], e[12], e[13], e[14], e[15]]));
    Ok(table.as_chunks().0.iter().map(entry).collect())
}

/// Tells what the client knows of linux-dmabuf something more.
fn learn(this: &WaylandClientStatePtr, more: impl FnOnce(&mut Dmabufs)) {
    if let Some(dmabuf) = &this.get_client().borrow().globals.linux_dmabuf {
        more(&mut dmabuf.known.borrow_mut());
    }
}

impl Dispatch<ZwpLinuxDmabufV1, ()> for WaylandClientStatePtr {
    fn event(this: &mut Self, _: &ZwpLinuxDmabufV1, event: zwp_linux_dmabuf_v1::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {
        if let zwp_linux_dmabuf_v1::Event::Modifier { format, modifier_hi, modifier_lo } = event {
            learn(this, |known| known.add(format, (u64::from(modifier_hi) << 32) | u64::from(modifier_lo)));
        }
    }
}

impl Dispatch<ZwpLinuxDmabufFeedbackV1, ()> for WaylandClientStatePtr {
    fn event(this: &mut Self, _: &ZwpLinuxDmabufFeedbackV1, event: zwp_linux_dmabuf_feedback_v1::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {
        learn(this, |known| known.feedback(event));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{io::Write as _, os::unix::fs::symlink};
    use zwp_linux_dmabuf_feedback_v1::Event;

    const XR24: u32 = u32::from_le_bytes(*b"XR24");
    const NV12: u32 = u32::from_le_bytes(*b"NV12");
    /// Two GPUs' render nodes, and their cards.
    const INTEL: u64 = libc::makedev(226, 128);
    const NVIDIA: u64 = libc::makedev(226, 129);
    const INTEL_CARD: u64 = libc::makedev(226, 1);
    const NVIDIA_CARD: u64 = libc::makedev(226, 0);

    /// A laptop with both, as the kernel lists it.
    fn laptop() -> tempfile::TempDir {
        let sys = tempfile::tempdir().unwrap();
        for (gpu, nodes) in [("0000:00:02.0", [INTEL_CARD, INTEL]), ("0000:01:00.0", [NVIDIA_CARD, NVIDIA])] {
            std::fs::create_dir(sys.path().join(gpu)).unwrap();
            for node in nodes {
                let entry = sys.path().join(format!("{}:{}", libc::major(node), libc::minor(node)));
                std::fs::create_dir(&entry).unwrap();
                symlink(format!("../{gpu}"), entry.join("device")).unwrap();
            }
        }
        sys
    }

    fn table(entries: &[(u32, u64)]) -> Event {
        let bytes: Vec<u8> = entries.iter().flat_map(|(format, modifier)| [&format.to_ne_bytes()[..], &[0xff; 4], &modifier.to_ne_bytes()].concat()).collect();
        file(&bytes, bytes.len() as u32)
    }

    fn file(bytes: &[u8], size: u32) -> Event {
        let mut file = tempfile::tempfile().unwrap();
        file.write_all(bytes).unwrap();
        Event::FormatTable { fd: file.into(), size }
    }

    fn tranche(device: &[u8], indices: &[u8]) -> [Event; 3] {
        [Event::TrancheTargetDevice { device: device.into() }, Event::TrancheFormats { indices: indices.into() }, Event::TrancheDone]
    }

    fn numbers(indices: &[u16]) -> Vec<u8> {
        indices.iter().flat_map(|i| i.to_ne_bytes()).collect()
    }

    fn tell(dmabufs: &mut Dmabufs, events: impl IntoIterator<Item = Event>) {
        events.into_iter().for_each(|event| dmabufs.feedback(event));
    }

    fn main(device: u64) -> Event {
        Event::MainDevice { device: device.to_ne_bytes().into() }
    }

    fn known(modifiers: &[u64], gpu: Option<u64>) -> ExternalLayouts {
        ExternalLayouts { modifiers: modifiers.into(), gpu, bitmap_only: false }
    }

    /// A picture is made for one GPU, in a layout that GPU reads. So the
    /// GPU and the layouts are the main device's, and they change together
    /// once the compositor has said it all.
    #[test]
    fn the_desktops_gpu_comes_with_its_own_layouts_and_both_change_at_done() {
        let sys = laptop();
        let mut dmabufs = Dmabufs::new(sys.path());
        tell(&mut dmabufs, [table(&[(XR24, 1), (XR24, 2), (NV12, 3), (XR24, 0x0300_0000_0060_6010)]), main(INTEL)]);
        tell(&mut dmabufs, tranche(&NVIDIA.to_ne_bytes(), &numbers(&[3])));
        tell(&mut dmabufs, tranche(&INTEL.to_ne_bytes(), &numbers(&[0, 2])));
        tell(&mut dmabufs, tranche(&INTEL.to_ne_bytes(), &numbers(&[1, 0])));
        assert_eq!(dmabufs.layouts(XR24), known(&[], None), "nothing counts before done");
        tell(&mut dmabufs, [Event::Done]);
        assert_eq!(dmabufs.layouts(XR24), known(&[1, 2], Some(INTEL)));
        assert_eq!(dmabufs.layouts(NV12), known(&[3], Some(INTEL)));

        // The desktop moves to the other GPU.
        tell(&mut dmabufs, [table(&[(XR24, 9)]), main(NVIDIA)]);
        tell(&mut dmabufs, tranche(&NVIDIA.to_ne_bytes(), &numbers(&[0])));
        assert_eq!(dmabufs.layouts(XR24), known(&[1, 2], Some(INTEL)), "as it was until done");
        tell(&mut dmabufs, [Event::Done]);
        assert_eq!(dmabufs.layouts(XR24), known(&[9], Some(NVIDIA)));
        assert_eq!(dmabufs.layouts(NV12), known(&[], Some(NVIDIA)), "the new device no longer takes this format");

        // And back, with no new table: the last one still counts.
        tell(&mut dmabufs, [main(INTEL)]);
        tell(&mut dmabufs, tranche(&INTEL.to_ne_bytes(), &numbers(&[0])));
        tell(&mut dmabufs, [Event::Done]);
        assert_eq!(dmabufs.layouts(XR24), known(&[9], Some(INTEL)));
    }

    /// A GPU has a number for its card and one for its render node, and a
    /// compositor can name it by either in each place.
    #[test]
    fn a_gpus_card_and_its_render_node_are_the_same_gpu() {
        let sys = laptop();
        for (device, other) in [(INTEL_CARD, INTEL), (INTEL, INTEL_CARD)] {
            for targets in [&[other][..], &[device, other]] {
                let mut dmabufs = Dmabufs::new(sys.path());
                tell(&mut dmabufs, [table(&[(XR24, 9), (XR24, 1), (XR24, 2)]), main(device)]);
                tell(&mut dmabufs, tranche(&NVIDIA.to_ne_bytes(), &numbers(&[0])));
                for (target, number) in targets.iter().zip(1..) {
                    tell(&mut dmabufs, tranche(&target.to_ne_bytes(), &numbers(&[number])));
                }
                tell(&mut dmabufs, tranche(&NVIDIA_CARD.to_ne_bytes(), &numbers(&[0])));
                tell(&mut dmabufs, [Event::Done]);
                assert_eq!(dmabufs.layouts(XR24), known(&[1, 2][..targets.len()], Some(device)), "main device {device:#x}, tranches for {targets:x?}");
            }
        }
    }

    /// Browser gives its engine the first 256 layouts, so the order in
    /// which the compositor prefers them decides which are left out.
    #[test]
    fn a_gpus_layouts_keep_their_order_whichever_of_its_numbers_each_came_with() {
        let sys = laptop();
        let ordered = |main_device, devices: [u64; 3]| {
            let mut dmabufs = Dmabufs::new(sys.path());
            tell(&mut dmabufs, [table(&[(XR24, 1), (XR24, 2), (XR24, 3)]), main(main_device)]);
            for (device, number) in devices.iter().zip(0..) {
                tell(&mut dmabufs, tranche(&device.to_ne_bytes(), &numbers(&[number])));
            }
            tell(&mut dmabufs, [Event::Done]);
            dmabufs.layouts(XR24)
        };
        for device in [INTEL, INTEL_CARD] {
            assert_eq!(ordered(device, [INTEL_CARD, INTEL, INTEL_CARD]), known(&[1, 2, 3], Some(device)));
            assert_eq!(ordered(device, [INTEL, INTEL_CARD, INTEL]), known(&[1, 2, 3], Some(device)));
        }
        // None is for the main device, and so all of them count.
        assert_eq!(ordered(libc::makedev(226, 7), [INTEL, NVIDIA, INTEL]), known(&[1, 2, 3], None));
    }

    /// However many other GPUs come first, the desktop's own is found. If
    /// it may have been left out, no layout is taken for one of its own.
    #[test]
    fn the_desktops_gpu_is_never_lost_among_many() {
        let sys = laptop();
        let others = |count| (0..count).flat_map(|n| tranche(&libc::makedev(300, n).to_ne_bytes(), &numbers(&[0])));
        let table = || table(&[(XR24, 9), (XR24, 1), (XR24, 2)]);
        // A card and its render node are one GPU of the many.
        let ours = || tranche(&INTEL_CARD.to_ne_bytes(), &numbers(&[1])).into_iter().chain(tranche(&INTEL.to_ne_bytes(), &numbers(&[2])));
        let said = |events: Vec<Event>| {
            let mut dmabufs = Dmabufs::new(sys.path());
            tell(&mut dmabufs, events);
            tell(&mut dmabufs, [Event::Done]);
            dmabufs.layouts(XR24)
        };
        let told_first = [table(), main(INTEL)].into_iter().chain(others(MAX_GPUS as u32 + 4)).chain(ours());
        assert_eq!(said(told_first.collect()), known(&[1, 2], Some(INTEL)));
        let told_last = |count| [table()].into_iter().chain(others(count)).chain(ours()).chain([main(INTEL)]);
        assert_eq!(said(told_last(MAX_GPUS as u32 - 1).collect()), known(&[1, 2], Some(INTEL)));
        assert_eq!(said(told_last(MAX_GPUS as u32).collect()), known(&[], None));
        // The card's layout is gone by the time the main device is named.
        // The render node's alone would hide that.
        let [card, render_node] = [(INTEL_CARD, 1), (INTEL, 2)].map(|(device, n)| tranche(&device.to_ne_bytes(), &numbers(&[n])));
        let told_between = [table()].into_iter().chain(others(MAX_GPUS as u32)).chain(card).chain([main(INTEL)]).chain(render_node);
        assert_eq!(said(told_between.collect()), known(&[], None));
    }

    /// A compositor can name one main device after another before `done`.
    /// None of them adds to the GPUs that are kept.
    #[test]
    fn a_main_device_named_again_and_again_makes_no_more_room() {
        let mut dmabufs = Dmabufs::new(laptop().path());
        tell(&mut dmabufs, [table(&[(XR24, 1)])]);
        for device in (0..100).map(|n| libc::makedev(300, n)) {
            tell(&mut dmabufs, [main(device)]);
            tell(&mut dmabufs, tranche(&device.to_ne_bytes(), &numbers(&[0])));
        }
        assert_eq!(dmabufs.coming.gpus.len(), MAX_GPUS);
        tell(&mut dmabufs, [Event::Done]);
        assert_eq!(dmabufs.layouts(XR24), known(&[], None), "the last one may have been left out before");
    }

    /// A compositor can say the same again and again before `done`. What
    /// waits for it stays as small as what was said.
    #[test]
    fn layouts_said_again_before_done_are_kept_once_in_their_order() {
        let sys = laptop();
        let mut dmabufs = Dmabufs::new(sys.path());
        tell(&mut dmabufs, [table(&[(XR24, 1), (XR24, 2)]), main(INTEL)]);
        for _ in 0..1000 {
            tell(&mut dmabufs, tranche(&INTEL.to_ne_bytes(), &numbers(&[1, 0, 1])));
        }
        tell(&mut dmabufs, [Event::TrancheFormats { indices: numbers(&[0; 1000]) }]);
        let Feedback { all, gpus, tranche, .. } = &dmabufs.coming;
        let waiting = gpus.iter().map(|(_, layouts)| layouts).chain([all, &tranche.layouts]).flat_map(|layouts| layouts.of.values()).map(Vec::len).sum::<usize>();
        assert_eq!(waiting, 5, "two in all, the same two for the GPU, and one of a tranche not done");
        tell(&mut dmabufs, [Event::Done]);
        assert_eq!(dmabufs.layouts(XR24), known(&[2, 1], Some(INTEL)));
    }

    /// What can't be read is left out: never a panic, nor a GPU or a
    /// layout nobody named.
    #[test]
    fn feedback_that_makes_no_sense_names_nothing() {
        let good = (XR24, 7);
        let intel = INTEL.to_ne_bytes();
        let entry = [&XR24.to_ne_bytes()[..], &[0; 4], &7u64.to_ne_bytes()].concat();
        let said = |main: &[u8], table: Event, tranche: [Event; 3]| {
            let mut dmabufs = Dmabufs::new("/nonexistent");
            tell(&mut dmabufs, [table, Event::MainDevice { device: main.into() }]);
            tell(&mut dmabufs, tranche);
            tell(&mut dmabufs, [Event::Done]);
            dmabufs.layouts(XR24)
        };
        let zero = &numbers(&[0]);
        assert_eq!(said(&intel, table(&[good]), tranche(&intel, zero)), known(&[7], Some(INTEL)), "what the rest differ from");

        // A device number that is none.
        for main in [&[][..], &intel[..4], &[intel, intel].concat(), &[0; 8]] {
            assert_eq!(said(main, table(&[good]), tranche(&intel, zero)), known(&[7], None), "main device {main:?}");
            assert_eq!(said(&intel, table(&[good]), tranche(main, zero)), known(&[7], None), "target device {main:?}");
        }
        // A table that is empty, cut mid-entry, longer than its file or
        // longer than any number reaches.
        let long = vec![0; ENTRY * MAX_LAYOUTS + ENTRY];
        for (bytes, size) in [(&entry[..], 0), (&entry, 15), (&[], 16), (&entry, 32), (&entry, u32::MAX), (&long, long.len() as u32)] {
            assert_eq!(said(&intel, file(bytes, size), tranche(&intel, zero)), known(&[], None), "a table of {size} bytes");
        }
        // Numbers past the table's end, and half a number.
        assert_eq!(said(&intel, table(&[good]), tranche(&intel, &[numbers(&[1, u16::MAX, 0]), vec![0]].concat())), known(&[7], Some(INTEL)));
        // Formats before any table.
        assert_eq!(said(&intel, Event::TrancheDone, tranche(&intel, zero)), known(&[], None));
    }
}
