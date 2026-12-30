use super::*;
use crate::Looper;
use std::{
    io,
    process::Command,
    sync::{
        atomic::{AtomicUsize, Ordering},
        mpsc,
    },
    thread,
};

#[path = "../../../../tools/dev/test_invocation.rs"]
mod test_invocation;

// Only the private child refuses worker threads. The looper can still
// receive messages while its operating system has no more threads.
static REFUSED: AtomicUsize = AtomicUsize::new(0);

pub(super) fn allow_worker() -> io::Result<()> {
    if REFUSED.load(Ordering::Relaxed) == 0 {
        return Ok(());
    }
    assert!(REFUSED.fetch_add(1, Ordering::Relaxed) < 100, "worker starts spun while the looper needed a turn");
    Err(io::Error::from_raw_os_error(libc::EAGAIN))
}

/// A detached save must reach its worker even if its window closes
/// during a thread shortage and nobody submits another job.
#[test]
fn a_cold_pool_retries_the_only_save_after_its_window_closes() {
    let name = "pool::tests::a_cold_pool_retries_the_only_save_after_its_window_closes";
    let call = test_invocation::Invocation { marker: "OLO_APP_TEST_NO_WORKERS", test: name, args: &[name, "--exact", "--nocapture", "--test-threads", "1"] };
    if !call.is_child() {
        let output = call.prepare(&mut Command::new(std::env::current_exe().unwrap())).output().unwrap();
        assert!(output.status.success() && String::from_utf8_lossy(&output.stdout).contains("1 passed"), "{}", String::from_utf8_lossy(&output.stderr));
        return;
    }

    let (saved, result) = mpsc::channel();
    let mut app = Looper::new("app");
    let done = app.handle();
    let mut window = Looper::new("pin files");
    REFUSED.store(1, Ordering::Relaxed);
    window.handle().post(move |window| {
        run(move || {
            saved.send(thread::current().id()).unwrap();
            done.quit();
        })
        .detach();
        window.quit();
    });
    window.run();
    drop(window);
    app.after(Duration::from_millis(100), |_| REFUSED.store(0, Ordering::Relaxed));
    app.after(Duration::from_secs(5), Looper::quit);
    app.run();
    let worker = result.try_recv().expect("the save stayed queued after worker threads became available");
    assert_ne!(worker, thread::current().id(), "the looper ran the save");
}
