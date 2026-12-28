//! Tests of the GPU's memory that need a program of their own: they read
//! what it says on stderr as it ends, hold its GPU or have it refused
//! memory and threads.

use blade_graphics as gpu;
use std::{
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering::SeqCst},
    },
    time::Duration,
};

/// Set for that program, to the id of the one that started it.
const ASKED_BY: &str = "OLO_TEST_GPU_ALONE";
const NO_GPU: &str = "no GPU here: nothing to try";
const ENDED: &str = "the GPU is let go";
const KEPT: &str = "the GPU is kept";
/// What the GPU's allocator says of each piece of memory never given back.
const LEFT: &str = "Memory block wasn't deallocated";

/// Has `test` try the GPU in a program of its own, which runs this one test
/// again (`name`, its path in the crate). The program must get to its end
/// and leave none of the GPU's memory taken, or end by `end_kept`. What it
/// said is on stderr: the GPU it tried, or that there is none here.
pub(super) fn alone(name: &str, test: impl FnOnce(&Arc<gpu::Context>)) {
    // (Any other value, one left in the environment, is no way past the checks.)
    if std::env::var(ASKED_BY).is_ok_and(|by| by == std::os::unix::process::parent_id().to_string()) {
        // SAFETY: only sets a timer. Its signal ends a program that hangs.
        unsafe { libc::alarm(75) };
        // SAFETY: the context outlives all that's made with it.
        let Ok(gpu) = (unsafe { gpu::Context::init(gpu::ContextDesc { presentation: true, ..Default::default() }) }) else {
            eprintln!("{NO_GPU}");
            return;
        };
        let gpu = Arc::new(gpu);
        eprintln!("trying {}", gpu.device_information().device_name);
        test(&gpu);
        only_one(&gpu);
        drop(gpu);
        eprintln!("{ENDED}");
        return;
    }
    let ran = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", name, "--include-ignored", "--nocapture", "--test-threads=1"])
        .env(ASKED_BY, std::process::id().to_string())
        .output()
        .unwrap();
    let said = String::from_utf8_lossy(&ran.stderr);
    eprint!("{said}");
    assert!(ran.status.success(), "{}: {}", ran.status, String::from_utf8_lossy(&ran.stdout));
    let said = |line| said.lines().filter(|l| *l == line).count();
    assert_eq!(said(NO_GPU) + said(ENDED) + said(KEPT), 1, "it neither ran to its end nor said there is no GPU");
    assert_eq!(said(LEFT), 0, "pieces of the GPU's memory never given back");
}

/// Ends the program with its GPU kept, as `keep` leaves it.
pub(super) fn end_kept(gpu: &Arc<gpu::Context>) -> ! {
    assert_eq!(Arc::strong_count(gpu), 2, "what has the GPU: the test, and what is kept");
    eprintln!("{KEPT}");
    std::process::exit(0)
}

/// Waits until nothing else has `gpu`: a thread may still be giving memory back.
pub(super) fn only_one(gpu: &Arc<gpu::Context>) {
    while Arc::strong_count(gpu) > 1 {
        std::thread::sleep(Duration::from_millis(1));
    }
}

/// How many textures and buffers were made and destroyed since `count`,
/// from what the GPU layer logs of each.
static MADE: AtomicUsize = AtomicUsize::new(0);
static DESTROYED: AtomicUsize = AtomicUsize::new(0);
static BUFFERS_DESTROYED: AtomicUsize = AtomicUsize::new(0);

pub(super) fn made() -> usize {
    MADE.load(SeqCst)
}

pub(super) fn destroyed() -> usize {
    DESTROYED.load(SeqCst)
}

pub(super) fn buffers_destroyed() -> usize {
    BUFFERS_DESTROYED.load(SeqCst)
}

pub(super) fn count() {
    struct Count;
    impl log::Log for Count {
        fn enabled(&self, _: &log::Metadata) -> bool {
            true
        }
        fn log(&self, record: &log::Record) {
            let said = record.args().to_string();
            let is = |did: &str| said.strip_prefix(did).is_some_and(|what| what.starts_with(" texture ") || what.starts_with(" buffer "));
            MADE.fetch_add(is("Creating").into(), SeqCst);
            DESTROYED.fetch_add(is("Destroying").into(), SeqCst);
            BUFFERS_DESTROYED.fetch_add(said.starts_with("Destroying buffer ").into(), SeqCst);
        }
        fn flush(&self) {}
    }
    log::set_logger(&Count).unwrap();
    log::set_max_level(log::LevelFilter::Debug);
}

/// `f` with this program refused any thread it asks for (unless it's root's).
pub(super) fn with_no_more_threads<T>(f: impl FnOnce() -> T) -> T {
    let mut was = libc::rlimit { rlim_cur: 0, rlim_max: 0 };
    // SAFETY: both only read or write the limits given, which are valid.
    let set = |limit: &libc::rlimit| assert_eq!(unsafe { libc::setrlimit(libc::RLIMIT_NPROC, limit) }, 0);
    assert_eq!(unsafe { libc::getrlimit(libc::RLIMIT_NPROC, &mut was) }, 0);
    set(&libc::rlimit { rlim_cur: 0, ..was });
    let got = f();
    set(&was);
    got
}
