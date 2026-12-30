//! High-order contiguous memory prevention and emergency reclaim for hardware
//! resets (`btintel_pcie` and other PCIe drivers).
//!
//! Intel's PCIe Bluetooth driver (`btintel_pcie`) allocates multi-megabyte
//! physically contiguous DMA buffers (`dmam_alloc_coherent`, order 10 = 4 MiB
//! on 4 KiB pages) during probe. Over days of uptime with heavy file and build
//! workloads, reclaimable slab objects (dentries/inodes) and page cache can
//! fragment physical memory until `/proc/buddyinfo` reaches 0 order-10 blocks
//! in `Normal` and `DMA32` even while tens of gigabytes stay available and
//! order-9 (2 MiB) blocks remain plentiful. Because Linux's built-in
//! `kcompactd` proactive compaction targets `HPAGE_PMD_ORDER` (2 MiB) and does
//! not shrink reclaimable slab, it never restores order-10 blocks on its own,
//! causing driver `bind` / probe to fail with `-ENOMEM` (`-12`) and leave
//! Bluetooth unbound (2026-12-02).
//!
//! Two layers work together:
//! - **Prevention** ([`Compactor`], [`watch`]): wakes on memory pressure
//!   (`/proc/pressure/memory` `POLLPRI`), before/after suspend, at startup, and
//!   on an infrequent 30-minute fallback (covering slow slab fragmentation on
//!   large-RAM machines that never stall on memory). When contiguous 4 MiB
//!   blocks across `Normal` + `DMA32` fall below [`LOW_HIGH_ORDER`], it runs
//!   pure memory compaction first (zero cache evicted), and only if 4 MiB
//!   blocks remain at 0 reclaims unused slab dentries/inodes (`drop_caches=2`)
//!   and compacts, rate-limited so it never thrashes. It never evicts clean
//!   file page cache proactively.
//! - **Self-healing** ([`bind_with_reclaim`]): when a driver `bind` fails with
//!   `ENOMEM`, retries through a progressive ladder (pure compaction → slab
//!   reclaim + compaction → `sync` + drop clean caches + compaction), stopping
//!   the moment `bind` succeeds.

use std::{
    ffi::CString,
    io,
    os::unix::ffi::OsStrExt as _,
    path::Path,
    sync::mpsc,
    time::{Duration, Instant},
};

use crate::Ev;

/// Contiguous DMA allocation size to keep available: 4 MiB (order 10 on
/// 4 KiB pages, order 8 on 16 KiB pages).
const TARGET_BLOCK_BYTES: usize = 4 << 20;

/// Keep at least this many contiguous 4 MiB blocks free across `Normal` and
/// `DMA32` zones so a driver reset, resume, or hot-plug never hits `-ENOMEM`.
pub const LOW_HIGH_ORDER: u64 = 4;

/// Minimum interval between proactive pure-compaction runs.
pub const COMPACT_COOLDOWN: Duration = Duration::from_secs(30 * 60);

/// Minimum interval between proactive slab-reclaim (`drop_caches=2`) +
/// compaction runs when pure compaction leaves 0 high-order blocks.
pub const SLAB_COOLDOWN: Duration = Duration::from_secs(2 * 60 * 60);

/// PSI trigger on `/proc/pressure/memory`: 10 ms of memory stall within 1 s.
const PSI_TRIGGER: &[u8] = b"some 10000 1000000\0";

/// Minimum gap between PSI-triggered checks (avoids busy-waking under sustained
/// pressure while still catching fragmentation quickly).
const PSI_SETTLE: Duration = Duration::from_secs(60);

/// Infrequent fallback check (30 min) for large-RAM machines where slab
/// dentries slowly fragment 4 MiB blocks without triggering PSI stalls.
const POLL_FALLBACK_MS: i32 = 30 * 60 * 1000;

/// How hard memory had to be reclaimed to free contiguous blocks.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReclaimLevel {
    /// Succeeded without any extra compaction or cache reclaim.
    None,
    /// Pure in-place memory compaction (`compact_memory=1`, zero cache dropped).
    Compacted,
    /// Reclaimed unused slab dentries/inodes (`drop_caches=2`) + compaction.
    SlabAndCompacted,
    /// Emergency: synced dirty data, dropped clean page cache & slab (`drop_caches=3`) + compaction.
    CachesAndCompacted,
}

impl ReclaimLevel {
    pub fn describe(self) -> &'static str {
        match self {
            ReclaimLevel::None => "without extra reclaim",
            ReclaimLevel::Compacted => "after compacting memory",
            ReclaimLevel::SlabAndCompacted => "after reclaiming slab caches and compacting memory",
            ReclaimLevel::CachesAndCompacted => "after dropping clean caches and compacting memory",
        }
    }
}

/// System page size in bytes.
pub fn page_size() -> usize {
    // SAFETY: sysconf(_SC_PAGESIZE) has no preconditions.
    let sz = unsafe { libc::sysconf(libc::_SC_PAGESIZE) };
    if sz > 0 { sz as usize } else { 4096 }
}

/// Buddy allocator order corresponding to [`TARGET_BLOCK_BYTES`] (4 MiB) for
/// `page_size` bytes per page (10 for 4 KiB pages, 8 for 16 KiB pages).
pub fn target_order(page_size: usize) -> usize {
    let page = page_size.max(4096);
    if page >= TARGET_BLOCK_BYTES { 0 } else { (TARGET_BLOCK_BYTES / page).trailing_zeros() as usize }
}

/// Parse `/proc/buddyinfo` text and return the free block count at `order`
/// across DMA-capable zones (`Normal` and `DMA32`).
///
/// The ISA `DMA` zone (<16 MiB) is excluded: 64-bit PCIe DMA allocations fail
/// with `-ENOMEM` when `Normal` and `DMA32` both have 0 order-10 blocks even
/// while `DMA` still reports 2 blocks. If a kernel exposes neither `Normal` nor
/// `DMA32`, sums all non-`DMA` zones instead.
pub fn parse_buddyinfo(text: &str, order: usize) -> Option<u64> {
    let mut preferred = 0u64;
    let mut saw_preferred = false;
    let mut fallback = 0u64;
    let mut saw_fallback = false;
    for line in text.lines() {
        let Some((_, after_zone)) = line.split_once("zone") else { continue };
        let mut tokens = after_zone.split_whitespace();
        let Some(zone) = tokens.next() else { continue };
        let counts: Vec<u64> = tokens.filter_map(|t| t.parse::<u64>().ok()).collect();
        if counts.is_empty() {
            continue;
        }
        let idx = order.min(counts.len() - 1);
        let n = counts[idx];
        match zone {
            "Normal" | "DMA32" => {
                preferred = preferred.saturating_add(n);
                saw_preferred = true;
            }
            "DMA" => {}
            _ => {
                fallback = fallback.saturating_add(n);
                saw_fallback = true;
            }
        }
    }
    if saw_preferred {
        Some(preferred)
    } else if saw_fallback {
        Some(fallback)
    } else {
        None
    }
}

/// Free contiguous 4 MiB blocks across `Normal` + `DMA32` under `proc_root`.
pub fn high_order_free_in(proc_root: &Path, order: usize) -> Option<u64> {
    let text = std::fs::read_to_string(proc_root.join("buddyinfo")).ok()?;
    parse_buddyinfo(&text, order)
}

fn is_oom(e: &io::Error) -> bool {
    e.raw_os_error() == Some(libc::ENOMEM) || e.kind() == io::ErrorKind::OutOfMemory
}

fn write_vm(proc_root: &Path, name: &str, val: &str) -> io::Result<()> {
    std::fs::write(proc_root.join("sys/vm").join(name), val)
}

/// Bind a device via `bind_path` (e.g. `/sys/bus/pci/drivers/btintel_pcie/bind`),
/// progressively compacting/reclaiming memory and retrying if the kernel
/// returns `ENOMEM`. Non-`ENOMEM` errors fail immediately without touching VM
/// caches.
pub fn bind_with_reclaim(bind_path: &Path, id: &str) -> Result<ReclaimLevel, io::Error> {
    bind_with_reclaim_in(
        Path::new("/proc"),
        || {
            // SAFETY: sync() flushes dirty pages to disk so clean page cache
            // can be reclaimed cleanly; it has no memory-safety preconditions.
            unsafe { libc::sync() };
        },
        || std::fs::write(bind_path, id),
    )
}

pub fn bind_with_reclaim_in<S, B>(proc_root: &Path, mut sync_fn: S, mut try_bind: B) -> Result<ReclaimLevel, io::Error>
where
    S: FnMut(),
    B: FnMut() -> io::Result<()>,
{
    match try_bind() {
        Ok(()) => return Ok(ReclaimLevel::None),
        Err(e) if !is_oom(&e) => return Err(e),
        Err(_) => {}
    }
    // Step 1: pure compaction (zero cache evicted).
    let _ = write_vm(proc_root, "compact_memory", "1\n");
    match try_bind() {
        Ok(()) => return Ok(ReclaimLevel::Compacted),
        Err(e) if !is_oom(&e) => return Err(e),
        Err(_) => {}
    }
    // Step 2: reclaim unused slab objects (dentries/inodes) + compact, keeping file page cache.
    let _ = write_vm(proc_root, "drop_caches", "2\n");
    let _ = write_vm(proc_root, "compact_memory", "1\n");
    match try_bind() {
        Ok(()) => return Ok(ReclaimLevel::SlabAndCompacted),
        Err(e) if !is_oom(&e) => return Err(e),
        Err(_) => {}
    }
    // Step 3: emergency last resort — flush dirty pages, drop clean caches & slab, compact.
    sync_fn();
    let _ = write_vm(proc_root, "drop_caches", "3\n");
    let _ = write_vm(proc_root, "compact_memory", "1\n");
    try_bind().map(|()| ReclaimLevel::CachesAndCompacted)
}

/// Outcome of one proactive compaction check.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CompactionRun {
    pub before: u64,
    pub after: u64,
    pub level: ReclaimLevel,
}

/// Proactive high-order memory fragmentation guard with rate-limiting.
#[derive(Default)]
pub struct Compactor {
    last_compact: Option<Instant>,
    last_slab: Option<Instant>,
}

impl Compactor {
    /// Check `/proc/buddyinfo` and compact if contiguous 4 MiB blocks are low.
    pub fn check_and_compact(&mut self) -> Option<CompactionRun> {
        self.check_and_compact_in(Path::new("/proc"), target_order(page_size()), Instant::now())
    }

    pub fn check_and_compact_in(&mut self, proc_root: &Path, order: usize, now: Instant) -> Option<CompactionRun> {
        let before = high_order_free_in(proc_root, order)?;
        if before >= LOW_HIGH_ORDER {
            return None;
        }
        if self.last_compact.is_some_and(|t| now.saturating_duration_since(t) < COMPACT_COOLDOWN) {
            return None;
        }
        if write_vm(proc_root, "compact_memory", "1\n").is_err() {
            return None;
        }
        self.last_compact = Some(now);
        let mut after = high_order_free_in(proc_root, order).unwrap_or(before);
        let mut level = ReclaimLevel::Compacted;
        // Only if pure compaction still left literally zero 4 MiB blocks
        // (slab dentries/inodes pinning every 4 MiB block), reclaim unused
        // slab caches (keeping hot file page cache intact) and compact again.
        if after == 0 && self.last_slab.is_none_or(|t| now.saturating_duration_since(t) >= SLAB_COOLDOWN) {
            let _ = write_vm(proc_root, "drop_caches", "2\n");
            let _ = write_vm(proc_root, "compact_memory", "1\n");
            self.last_slab = Some(now);
            after = high_order_free_in(proc_root, order).unwrap_or(after);
            level = ReclaimLevel::SlabAndCompacted;
        }
        Some(CompactionRun { before, after, level })
    }
}

/// Open `/proc/pressure/memory` and arm a PSI trigger (`POLLPRI`), returning
/// the raw fd on success.
fn open_psi_trigger(path: &Path) -> io::Result<i32> {
    let cpath = CString::new(path.as_os_str().as_bytes()).map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "NUL in path"))?;
    // SAFETY: valid NUL-terminated path and standard open flags.
    let fd = unsafe { libc::open(cpath.as_ptr(), libc::O_RDWR | libc::O_NONBLOCK | libc::O_CLOEXEC) };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: writing static PSI_TRIGGER bytes to the just-opened fd.
    let n = unsafe { libc::write(fd, PSI_TRIGGER.as_ptr().cast(), PSI_TRIGGER.len()) };
    if n < 0 {
        let err = io::Error::last_os_error();
        // SAFETY: closing our own fd on failure.
        unsafe { libc::close(fd) };
        return Err(err);
    }
    Ok(fd)
}

/// Watch memory pressure via PSI (`poll(POLLPRI)` on `/proc/pressure/memory`)
/// with a 30-minute fallback for slow slab fragmentation, sending
/// `Ev::MemoryCheck` to the healer loop. Zero CPU while idle.
pub fn watch(tx: mpsc::Sender<Ev>) {
    std::thread::Builder::new()
        .name("memory-psi".into())
        .spawn(move || {
            // Check once at startup in case memory is already fragmented.
            if tx.send(Ev::MemoryCheck { why: "startup" }).is_err() {
                return;
            }
            let fd = match open_psi_trigger(Path::new("/proc/pressure/memory")) {
                Ok(fd) => Some(fd),
                Err(e) => {
                    crate::log(format!("memory: PSI watch unavailable ({e}); using 30-minute fragmentation check"));
                    None
                }
            };
            let Some(fd) = fd else {
                loop {
                    std::thread::sleep(Duration::from_millis(POLL_FALLBACK_MS as u64));
                    if tx.send(Ev::MemoryCheck { why: "periodic check" }).is_err() {
                        return;
                    }
                }
            };
            let mut pfd = libc::pollfd { fd, events: libc::POLLPRI, revents: 0 };
            loop {
                pfd.revents = 0;
                // SAFETY: pfd is a valid pollfd referencing our open PSI fd.
                let rc = unsafe { libc::poll(&mut pfd, 1, POLL_FALLBACK_MS) };
                if rc < 0 {
                    let err = io::Error::last_os_error();
                    if err.raw_os_error() == Some(libc::EINTR) {
                        continue;
                    }
                    crate::log(format!("memory: PSI poll failed ({err})"));
                    break;
                }
                if rc == 0 {
                    if tx.send(Ev::MemoryCheck { why: "periodic check" }).is_err() {
                        break;
                    }
                    continue;
                }
                if (pfd.revents & (libc::POLLERR | libc::POLLHUP | libc::POLLNVAL)) != 0 {
                    crate::log("memory: PSI fd closed or errored");
                    break;
                }
                if (pfd.revents & libc::POLLPRI) != 0 {
                    if tx.send(Ev::MemoryCheck { why: "memory pressure" }).is_err() {
                        break;
                    }
                    // Settle briefly so continuous build pressure doesn't spin
                    // wakeups every second while cooldowns handle compaction.
                    std::thread::sleep(PSI_SETTLE);
                }
            }
            // SAFETY: closing our owned PSI fd on exit.
            unsafe { libc::close(fd) };
        })
        .expect("spawn");
}

#[cfg(test)]
mod tests {
    use super::*;

    fn proc_tree(tag: &str) -> tempfile::TempDir {
        let scratch = crate::test_dir::new(&format!("olo-wifi-heal-{tag}-"));
        std::fs::create_dir_all(scratch.path().join("sys/vm")).unwrap();
        scratch
    }

    /// Real `/proc/buddyinfo` captured right before `btintel_pcie` failed with
    /// `-ENOMEM`: `DMA` still had 2 order-10 blocks while `DMA32` and `Normal`
    /// both had 0, which must report 0 (not 2).
    #[test]
    fn buddyinfo_ignores_isa_dma_zone_and_sums_normal_and_dma32() {
        let fragmented = "\
Node 0, zone      DMA      1      1      0      1      0      1      1      1      0      1      2 \n\
Node 0, zone    DMA32   3672   4659   3731   2807   1582   1040    701    430    194      5      0 \n\
Node 0, zone   Normal  46522  45549  36810  49677  29256  16966  10672   5312    891    169      0 \n";
        assert_eq!(parse_buddyinfo(fragmented, target_order(4096)), Some(0));
        // Order 9 (2 MiB) was plentiful (5 + 169 = 174), which is why kcompactd didn't help.
        assert_eq!(parse_buddyinfo(fragmented, 9), Some(174));

        let healthy = "\
Node 0, zone      DMA      1      1      0      1      0      1      1      1      0      1      2 \n\
Node 0, zone    DMA32   1354   1693   2041   1913   1444   1006    665    442    264    114     40 \n\
Node 0, zone   Normal 1230859 940119 445590 158188  49308  21088  13285   8552   4292   1173    172 \n";
        assert_eq!(parse_buddyinfo(healthy, target_order(4096)), Some(212));
        // 16 KiB pages (Apple Silicon): 4 MiB is order 8.
        assert_eq!(target_order(16384), 8);
    }

    /// Progressive `bind_with_reclaim`: stops as soon as bind succeeds, escalates
    /// compact -> slab+compact -> sync+drop_caches(3)+compact on ENOMEM, and
    /// bails out immediately on non-ENOMEM without touching `/proc/sys/vm/*`.
    #[test]
    fn bind_reclaim_escalates_only_on_oom_and_stops_when_recovered() {
        let scratch = proc_tree("reclaim");
        let root = scratch.path();

        // Non-ENOMEM fails immediately with zero VM writes.
        let mut synced = false;
        let err = bind_with_reclaim_in(root, || synced = true, || Err(io::Error::from_raw_os_error(libc::ENODEV))).unwrap_err();
        assert_eq!(err.raw_os_error(), Some(libc::ENODEV));
        assert!(!synced);
        assert!(!root.join("sys/vm/compact_memory").exists());
        assert!(!root.join("sys/vm/drop_caches").exists());

        // ENOMEM recovered at step 2 (slab reclaim + compaction): never calls sync() or drop_caches=3.
        let mut tries = 0usize;
        let level = bind_with_reclaim_in(
            root,
            || synced = true,
            || {
                tries += 1;
                if tries < 3 { Err(io::Error::from_raw_os_error(libc::ENOMEM)) } else { Ok(()) }
            },
        )
        .unwrap();
        assert_eq!(level, ReclaimLevel::SlabAndCompacted);
        assert!(!synced);
        assert_eq!(std::fs::read_to_string(root.join("sys/vm/drop_caches")).unwrap(), "2\n");
        assert_eq!(std::fs::read_to_string(root.join("sys/vm/compact_memory")).unwrap(), "1\n");

        // ENOMEM needing step 3 (last resort): calls sync(), drops caches=3, compacts, succeeds.
        let mut tries = 0usize;
        let level = bind_with_reclaim_in(
            root,
            || synced = true,
            || {
                tries += 1;
                if tries < 4 { Err(io::Error::from_raw_os_error(libc::ENOMEM)) } else { Ok(()) }
            },
        )
        .unwrap();
        assert_eq!(level, ReclaimLevel::CachesAndCompacted);
        assert!(synced);
        assert_eq!(std::fs::read_to_string(root.join("sys/vm/drop_caches")).unwrap(), "3\n");
    }

    /// Proactive compactor skips healthy memory, never writes `drop_caches=3`,
    /// escalates to `drop_caches=2` only when pure compaction leaves 0 blocks,
    /// and obeys cooldowns.
    #[test]
    fn proactive_compactor_respects_thresholds_and_cooldowns() {
        let scratch = proc_tree("proactive");
        let root = scratch.path();
        let write_buddy = |n: u64| {
            std::fs::write(root.join("buddyinfo"), format!("Node 0, zone Normal 0 0 0 0 0 0 0 0 0 100 {n}\n")).unwrap();
        };
        let mut c = Compactor::default();
        let t0 = Instant::now();

        // Healthy (>= 4 blocks): no action.
        write_buddy(12);
        assert_eq!(c.check_and_compact_in(root, 10, t0), None);
        assert!(!root.join("sys/vm/compact_memory").exists());

        // Low but non-zero (2 blocks): pure compaction only, never drops slab.
        write_buddy(2);
        let run = c.check_and_compact_in(root, 10, t0).expect("compacted");
        assert_eq!(run.level, ReclaimLevel::Compacted);
        assert!(!root.join("sys/vm/drop_caches").exists());

        // Within 30-min cooldown: skipped even at 0 blocks.
        write_buddy(0);
        assert_eq!(c.check_and_compact_in(root, 10, t0 + Duration::from_secs(60)), None);

        // Past 30-min cooldown and still 0 after pure compaction: reclaims slab (2, never 3).
        let run = c.check_and_compact_in(root, 10, t0 + COMPACT_COOLDOWN).expect("slab+compact");
        assert_eq!(run.level, ReclaimLevel::SlabAndCompacted);
        assert_eq!(std::fs::read_to_string(root.join("sys/vm/drop_caches")).unwrap(), "2\n");

        // Next 30 min later (still within 2-hour slab cooldown): compacts only, no slab drop.
        let _ = std::fs::remove_file(root.join("sys/vm/drop_caches"));
        let run = c.check_and_compact_in(root, 10, t0 + COMPACT_COOLDOWN * 2).expect("compact only");
        assert_eq!(run.level, ReclaimLevel::Compacted);
        assert!(!root.join("sys/vm/drop_caches").exists());
    }
}
