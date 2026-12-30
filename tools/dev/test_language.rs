//! A real catalog and time zone for one test. Neither setting can
//! change under other tests sharing the same process.

#[cfg(target_os = "linux")]
#[path = "test_child.rs"]
mod test_child;
#[path = "test_invocation.rs"]
mod test_invocation;

pub fn in_language(lang: &str, run: impl FnOnce()) {
    in_zone(lang, "UTC", run);
}

pub fn in_zone(lang: &str, zone: &str, run: impl FnOnce()) {
    in_locale(lang, zone, &[], run);
}

pub fn in_locale(lang: &str, zone: &str, locale: &[(&str, &str)], run: impl FnOnce()) {
    let thread = std::thread::current();
    let name = thread.name().unwrap();
    let invocation = test_invocation::Invocation { marker: "OLO_TEST_LANGUAGE_CHILD", test: name, args: &["--exact", name, "--nocapture"] };
    if invocation.is_child() {
        olo_kit::words::set(lang);
        run();
        return;
    }
    let mut child = invocation
        .prepare(&mut std::process::Command::new(std::env::current_exe().unwrap()))
        .env("OLO_LANGUAGE", lang)
        .env("LC_ALL", "en_US.UTF-8")
        .env("TZ", zone)
        .envs(locale.iter().copied())
        .stdout(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    // With --nocapture, a full pipe can block the child before it prints the test result.
    let mut stdout = child.stdout.take().unwrap();
    const HANG_GUARD: std::time::Duration = std::time::Duration::from_secs(75);
    let deadline = std::time::Instant::now() + HANG_GUARD;
    let (done, output) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        use std::io::Read;
        let mut bytes = Vec::new();
        let result = stdout.read_to_end(&mut bytes).map(|_| bytes);
        let _ = done.send(result);
    });
    #[cfg(target_os = "linux")]
    let status = test_child::wait(&mut child, deadline);
    #[cfg(not(target_os = "linux"))]
    let status = loop {
        if let Some(status) = child.try_wait().unwrap() {
            break status;
        }
        if std::time::Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            panic!("{name} did not finish within {HANG_GUARD:?}");
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    };
    // A descendant can keep the pipe open after the test has exited.
    let left = deadline.saturating_duration_since(std::time::Instant::now());
    let bytes = output.recv_timeout(left).unwrap_or_else(|e| panic!("{name} stdout: {e}")).unwrap();
    let report = String::from_utf8_lossy(&bytes);
    assert!(status.success() && report.contains("1 passed"), "{name} ({status})\n{report}");
}
