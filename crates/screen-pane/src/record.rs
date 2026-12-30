//! The frames a screen drew, kept beside its history of actions
//! (`history`): `olo-screen record NAME` runs with each screen (in its
//! process group, so it ends with it), looks at the screen when it has
//! drawn something new (its app_server says so, `EventKind::Painted`:
//! at most eight times a second for a few seconds after each action and
//! once a second otherwise), and keeps only what changed: the 64-pixel
//! tiles that differ from the frame before, zstd-compressed, with a
//! whole frame where the last one is 30 s old (a keyframe, to start
//! playing from). A screen that draws nothing is not looked at, and
//! nothing is written for it: it used to be asked for its whole picture
//! every second whatever it did, and written whole every 30 s (eleven
//! idle screens: eleven pictures a second read back from the GPU the
//! person's desktop draws on, and compared). Frames go in segments of
//! five minutes, `frames-START.olof` in the history's folder, the oldest
//! dropped past the limits in Preferences ▸ AI (`history::limits`).
//!
//! A segment is `MAGIC`, then records: a little-endian u32 length and
//! that many bytes: when (u64 ms), the frame's width and height (u32),
//! whether it is a keyframe (u8), its tile count (u32), and each tile's
//! x, y, width, height (u16) and compressed length (u32) before its bytes.

use std::{
    net::Shutdown,
    os::unix::net::UnixStream,
    path::Path,
    sync::{Arc, Condvar, Mutex},
    time::{Duration, Instant},
};

use olo_protocol::{Client, ClientError, Event, EventKind, ImageFormat, Reply, Request};

pub use olo_screen_codec::olof::{Entry, Frame, Player, Segment, Writer, frame_at, index_dir, last_size, prune};

use crate::{
    history,
    screens::{self, LaunchIdentity, RecorderBinding, RecorderLock, SessionPresence},
};

/// How often the screen is looked at at the most, after an action and
/// otherwise (and how often it is looked at whatever it drew, where its
/// app_server doesn't say when it draws: one from before it did).
const BUSY: Duration = Duration::from_millis(125);
const IDLE: Duration = Duration::from_secs(1);
/// With nothing drawn, how often the recorder still wakes: to see that
/// its screen is there and whether an upgrade asks it to become its new
/// version (the session stops, 90 s on, a program still the old one).
const WAKE: Duration = Duration::from_secs(30);
const VERIFY_RETRY: Duration = Duration::from_millis(500);
const SUBSCRIBE_TIMEOUT: Duration = Duration::from_secs(2);
const PICTURE_TIMEOUT: Duration = Duration::from_secs(5);
const LOCK_WAIT: Duration = Duration::from_secs(WAKE.as_secs() + PICTURE_TIMEOUT.as_secs() + 2);
pub(crate) const LAUNCH_ENV: &str = "OLO_RECORDER_LAUNCH";
pub(crate) const WAIT_ENV: &str = "OLO_RECORDER_WAIT";
/// How long after an action it is looked at often.
const BUSY_FOR: Duration = Duration::from_secs(5);

// Only the recorder in the history test's private process uses this clock.
// The fixture advances it to the late paint, then lets the recorder spend
// the remaining wait without sleeping.
#[cfg(test)]
pub(crate) struct LimitsClock {
    pub now: Instant,
    pub advance_on_wait: bool,
}

#[cfg(test)]
pub(crate) static LIMITS_CLOCK: std::sync::OnceLock<Mutex<LimitsClock>> = std::sync::OnceLock::new();

fn limits_now() -> Instant {
    #[cfg(test)]
    if let Some(clock) = LIMITS_CLOCK.get() {
        return clock.lock().unwrap().now;
    }
    Instant::now()
}

/// Screen `name`'s frames, segment by segment, oldest first (read from
/// the records' heads: their pixels are left on disk).
pub fn index(name: &str) -> Vec<Segment> {
    history::dir_checked(name).map(|d| index_dir(&d)).unwrap_or_default()
}

/// Read an RGBA capture written by `app_server` safely: opens with
/// `O_NONBLOCK | O_NOFOLLOW`, validates `S_ISREG`, reads the 8-byte `(w, h)`
/// header first, checks `checked_local_frame_bytes(w, h)` and exact file
/// length `8 + pixel_bytes` *before* allocating the pixel buffer.
pub(crate) fn read_rgba_frame_bounded(path: &std::path::Path) -> Result<Frame, String> {
    use std::io::Read as _;
    use std::os::unix::fs::OpenOptionsExt as _;
    let mut f = std::fs::OpenOptions::new().read(true).custom_flags(libc::O_NONBLOCK | libc::O_NOFOLLOW | libc::O_CLOEXEC).open(path).map_err(|e| format!("open capture {}: {e}", path.display()))?;
    let meta = f.metadata().map_err(|e| e.to_string())?;
    if !meta.file_type().is_file() {
        return Err(format!("capture {} is not a regular file", path.display()));
    }
    let file_len = meta.len();
    if file_len < 8 {
        return Err(format!("capture {} truncated ({file_len} bytes)", path.display()));
    }
    let mut head = [0u8; 8];
    f.read_exact(&mut head).map_err(|e| e.to_string())?;
    let width = u32::from_le_bytes(head[0..4].try_into().unwrap()) as usize;
    let height = u32::from_le_bytes(head[4..8].try_into().unwrap()) as usize;
    let pixel_bytes = olo_screen_codec::checked_local_frame_bytes(width, height)?;
    let expected = 8u64.checked_add(pixel_bytes as u64).ok_or_else(|| "capture byte length overflow".to_owned())?;
    if file_len != expected {
        return Err(format!("capture {} size {file_len} != expected {expected} ({width}×{height})", path.display()));
    }
    let mut rgba = vec![0u8; pixel_bytes];
    f.read_exact(&mut rgba).map_err(|e| e.to_string())?;
    Ok(Frame { width, height, rgba })
}

/// Frames written to `dir` as the recorder writes them: each (picture,
/// when, whether a keyframe though 30 s haven't passed).
#[cfg(test)]
pub(crate) fn write_for_test(dir: &std::path::Path, frames: Vec<(Frame, u64, bool)>) {
    Writer::write_frames(dir, frames).unwrap();
}

/// Whether a byte waits in `signals` (`restore::upgrade_signal`): the
/// program's file was replaced. Never waits.
fn asked(signals: &std::fs::File) -> bool {
    use std::os::fd::AsRawFd as _;
    let mut fd = libc::pollfd { fd: signals.as_raw_fd(), events: libc::POLLIN, revents: 0 };
    // SAFETY: one descriptor of ours, no waiting.
    unsafe { libc::poll(&mut fd, 1, 0) > 0 && fd.revents & libc::POLLIN != 0 }
}

/// What the screen's app_server has said since it was last looked at.
#[derive(Default)]
struct Said {
    /// It drew something new.
    painted: bool,
    /// It is gone (its events ended).
    gone: bool,
}

enum PaintSubscription {
    Listening(UnixStream),
    Legacy,
    RetryAt(Instant),
}

impl Drop for PaintSubscription {
    fn drop(&mut self) {
        if let Self::Listening(socket) = self {
            let _ = socket.shutdown(Shutdown::Both);
        }
    }
}

/// Listen for Paint events while the recorder owns the subscription.
fn follow_paints(screen: &screens::Screen, said: &Arc<(Mutex<Said>, Condvar)>) -> Result<PaintSubscription, ClientError> {
    let timeout = SUBSCRIBE_TIMEOUT;
    #[cfg(test)]
    let timeout = if LIMITS_CLOCK.get().is_some() { crate::test_wait::HANG_GUARD } else { timeout };
    let deadline = Instant::now() + timeout;
    let stream = crate::rex_sock::connect_compositor_verified(&screen.olo_socket, deadline)?;
    let mut client = Client::from_connected_until(stream, deadline)?;
    match client.request(&Request::SubscribeTo { events: vec![EventKind::Painted] }) {
        Ok(Reply::Ok) => {}
        // Older compositors can send pictures but don't report paints.
        Ok(_) | Err(ClientError::Server(_)) => return Ok(PaintSubscription::Legacy),
        Err(error) => return Err(error),
    }
    client.clear_deadline()?;
    let closer = client.closer()?;
    let said = said.clone();
    let tell = move |f: &dyn Fn(&mut Said)| {
        f(&mut said.0.lock().unwrap_or_else(|e| e.into_inner()));
        said.1.notify_all();
    };
    std::thread::Builder::new().name("screen-events".into()).spawn(move || {
        while let Ok(reply) = client.read() {
            if let Reply::Event { event: Event::Painted { .. } } = reply {
                tell(&|s| s.painted = true);
            }
        }
        tell(&|s| s.gone = true);
    })?;
    Ok(PaintSubscription::Listening(closer))
}

/// Record screen `name` until it is gone.
pub fn run(name: &str) -> Result<(), String> {
    let launch = std::env::var_os(LAUNCH_ENV).map(|stored| serde_json::from_str(stored.to_str().unwrap_or_default())).transpose().map_err(|error| error.to_string())?;
    run_for_launch(name, launch, std::env::var_os(WAIT_ENV).is_some_and(|wait| wait == "1"))
}

pub(crate) fn run_for_launch(name: &str, launch: Option<LaunchIdentity>, wait: bool) -> Result<(), String> {
    let binding = RecorderBinding::open(name)?;
    let screen = binding.screen();
    if launch.is_some_and(|expected| screen.launch_identity() != expected) {
        return Ok(());
    }
    let Some(_lock) = wait_for_recorder_lock(name, &binding, wait && launch.is_some())? else { return Ok(()) };
    // After an upgrade, re-exec between frames so the new recorder starts
    // its own segment. Keep checking when the session is hard to verify.
    let mut upgrade = olo_kit::restore::upgrade_signal();
    let mut check_upgrade = || {
        if upgrade.as_ref().is_some_and(asked) {
            let e = olo_kit::restore::exec_new_version();
            tracing::warn!("recording {name}: couldn't become the new version ({e}); going on as this one");
            upgrade = None;
        }
    };
    if !wait_for_verified_session(&binding, &mut check_upgrade) {
        return Ok(());
    }
    let views = screens::dir().join("views");
    std::fs::create_dir_all(&views).map_err(|error| error.to_string())?;
    let actions = history::dir(name).join("actions.jsonl");
    // The limits in Preferences, and what is past them already gone.
    let mut limits = history::limits(Some(screen));
    if !wait_for_verified_session(&binding, &mut check_upgrade) {
        return Ok(());
    }
    if let Some((_, max_age)) = limits {
        history::prune(max_age, name, None);
    }
    let mut w = Writer::new(history::dir(name), limits.map_or(u64::MAX, |(max_bytes, _)| max_bytes));
    let mut limits_due = limits_now() + WAKE;
    let mut failures = 0;
    // What it has drawn since the last look (the first look is due at
    // once: what the screen shows as recording begins).
    let said = Arc::new((Mutex::new(Said { painted: true, gone: false }), Condvar::new()));
    let subscribe = || follow_paints(screen, &said).unwrap_or_else(|_| PaintSubscription::RetryAt(Instant::now() + IDLE));
    let mut subscription = subscribe();
    let mut looked: Option<Instant> = None;
    loop {
        if !wait_for_verified_session(&binding, &mut check_upgrade) {
            break;
        }
        if limits.is_none() && limits_now() >= limits_due {
            limits = history::limits(Some(screen));
            limits_due = limits_now() + WAKE;
            if !wait_for_verified_session(&binding, &mut check_upgrade) {
                break;
            }
            if let Some((max_bytes, max_age)) = limits {
                history::prune(max_age, name, Some(&w));
                w.set_max_bytes(max_bytes);
            }
        }
        if matches!(subscription, PaintSubscription::Listening(_)) {
            // Until it draws something new; and now and then all the
            // same, for the two things looked at above.
            let mut s = said.0.lock().unwrap_or_else(|e| e.into_inner());
            if !s.painted && !s.gone {
                let wait = if limits.is_none() { WAKE.min(limits_due.saturating_duration_since(limits_now())) } else { WAKE };
                #[cfg(test)]
                if limits.is_none() && let Some(clock) = LIMITS_CLOCK.get() {
                    let mut clock = clock.lock().unwrap();
                    if std::mem::take(&mut clock.advance_on_wait) {
                        clock.now += wait;
                        continue;
                    }
                }
                s = said.1.wait_timeout(s, wait).unwrap_or_else(|e| e.into_inner()).0;
            }
            if s.gone {
                // A compositor can restart while its screen stays open. Check
                // the launch again and pace retries even if each connection
                // closes as soon as it subscribes.
                drop(s);
                subscription = PaintSubscription::RetryAt(looked.map_or_else(Instant::now, |last| last + IDLE));
                continue;
            }
            if !std::mem::take(&mut s.painted) {
                continue;
            }
        }
        // Often for a while after an action, seldom otherwise: never
        // sooner after the last look than that. (What it draws
        // meanwhile is told again, and looked at then: the last thing
        // drawn is always kept.)
        let acted = std::fs::metadata(&actions).and_then(|m| m.modified()).ok().and_then(|t| t.elapsed().ok());
        let period = if acted.is_some_and(|a| a < BUSY_FOR) { BUSY } else { IDLE };
        if let Some(last) = looked {
            std::thread::sleep(period.saturating_sub(last.elapsed()));
        }
        if !wait_for_verified_session(&binding, &mut check_upgrade) {
            break;
        }
        // Retry a lost handshake at the next idle interval, even during
        // a burst of actions. This picture covers the time without events.
        if matches!(subscription, PaintSubscription::RetryAt(at) if Instant::now() >= at) {
            *said.0.lock().unwrap_or_else(|e| e.into_inner()) = Said::default();
            subscription = subscribe();
            if !wait_for_verified_session(&binding, &mut check_upgrade) {
                break;
            }
        }
        looked = Some(Instant::now());
        let frame = picture(screen, &views);
        match binding.presence() {
            SessionPresence::Running => {}
            SessionPresence::Gone => break,
            SessionPresence::Unverified => {
                said.0.lock().unwrap_or_else(|e| e.into_inner()).painted = true;
                continue;
            }
        }
        match frame {
            Ok(frame) => {
                failures = 0;
                if let Err(e) = w.add(frame, history::now_ms()) {
                    tracing::warn!("recording {name}: {e}");
                }
            }
            Err(e) => {
                failures += 1;
                tracing::warn!("recording {name}: {e}");
                if failures > 20 {
                    return Err(e);
                }
                // (What it drew is still to be kept: looked at again,
                // no sooner than the next look is due.)
                said.0.lock().unwrap_or_else(|e| e.into_inner()).painted = true;
            }
        }
    }
    Ok(())
}

fn wait_for_recorder_lock(name: &str, binding: &RecorderBinding, retry: bool) -> Result<Option<std::os::fd::OwnedFd>, String> {
    let until = Instant::now() + LOCK_WAIT;
    loop {
        if binding.presence() == SessionPresence::Gone {
            return Ok(None);
        }
        match screens::recorder_lock_status(name)? {
            RecorderLock::Acquired(fd) => return Ok(Some(fd)),
            RecorderLock::Absent => return Ok(None),
            RecorderLock::Busy if retry && Instant::now() < until => std::thread::sleep(VERIFY_RETRY.min(until.saturating_duration_since(Instant::now()))),
            RecorderLock::Busy => return Ok(None),
        }
    }
}

/// Each request owns the directory for the picture and its temporary file.
pub(crate) fn private_picture(views: &Path, prefix: &str) -> std::io::Result<(tempfile::TempDir, std::path::PathBuf)> {
    use std::os::unix::fs::PermissionsExt as _;
    let folder = tempfile::Builder::new().prefix(prefix).rand_bytes(6).permissions(std::fs::Permissions::from_mode(0o700)).tempdir_in(views)?;
    // Keep the runtime path relative if the caller passed a relative path.
    let name = folder.path().file_name().ok_or(std::io::ErrorKind::InvalidInput)?;
    let picture = views.join(name).join("picture.rgba");
    Ok((folder, picture))
}

fn picture(screen: &screens::Screen, views: &Path) -> Result<Frame, String> {
    let (_folder, path) = private_picture(views, &format!("record-{}.", screen.name)).map_err(|error| error.to_string())?;
    let request = screens::picture_request(&path, None, true, ImageFormat::Rgba);
    match screen.request_timeout(&request, PICTURE_TIMEOUT)? {
        Reply::Ok => read_rgba_frame_bounded(&path),
        _ => Err(format!("unexpected picture reply for screen {}", screen.name)),
    }
}

fn wait_for_verified_session(binding: &RecorderBinding, check_upgrade: &mut impl FnMut()) -> bool {
    loop {
        let presence = binding.presence();
        if presence != SessionPresence::Gone {
            check_upgrade();
        }
        match presence {
            SessionPresence::Running => return true,
            SessionPresence::Gone => return false,
            SessionPresence::Unverified => std::thread::sleep(VERIFY_RETRY),
        }
    }
}
