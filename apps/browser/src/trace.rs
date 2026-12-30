//! Local diagnostics for scroll-check and playback-check. Each ticket
//! identifies one use of a backing store. The numbered film check also
//! records the test clip's picture numbers. Neither check saves pixels.

use olo_kit::FramePresentation;
use rustix::time::{ClockId, clock_gettime};
use std::{
    fs::OpenOptions,
    io::{BufWriter, Write},
    os::unix::fs::OpenOptionsExt,
    sync::{
        OnceLock,
        atomic::{AtomicU64, Ordering},
        mpsc::{self, SyncSender},
    },
    time::Duration,
};

enum Event {
    Record { time: u64, phase: &'static str, buffer: u64, ticket: u64 },
    Finish(mpsc::Sender<()>),
}

static WRITER: OnceLock<Option<SyncSender<Event>>> = OnceLock::new();
static LOST: AtomicU64 = AtomicU64::new(0);

#[derive(Clone, Copy)]
pub struct Trace {
    writer: Option<&'static SyncSender<Event>>,
    film: bool,
}

impl Trace {
    pub fn open(private: bool, agent: bool) -> Self {
        if private || agent {
            return Self { writer: None, film: false };
        }
        Self::open_at(&WRITER, || std::env::var_os("OLO_BROWSER_FRAME_TRACE"))
    }

    fn open_at(writer: &'static OnceLock<Option<SyncSender<Event>>>, path: impl FnOnce() -> Option<std::ffi::OsString>) -> Self {
        let tx = writer.get_or_init(|| {
            let path = path()?;
            if !std::path::Path::new(&path).is_absolute() {
                return None;
            }
            let (tx, rx) = mpsc::sync_channel::<Event>(16384);
            std::thread::Builder::new()
                .name("Browser trace".into())
                .spawn(move || {
                    let Ok(file) = OpenOptions::new().write(true).create_new(true).mode(0o600).open(path) else { return };
                    let mut file = BufWriter::new(file);
                    for _ in 0..1_000_000 {
                        // Flush a short burst once, then sleep until the next event.
                        let event = if file.buffer().is_empty() {
                            rx.recv()
                        } else {
                            match rx.recv_timeout(Duration::from_millis(40)) {
                                Ok(event) => Ok(event),
                                Err(mpsc::RecvTimeoutError::Disconnected) => break,
                                Err(mpsc::RecvTimeoutError::Timeout) => {
                                    if file.flush().is_err() {
                                        break;
                                    }
                                    rx.recv()
                                }
                            }
                        };
                        let (time, phase, buffer, ticket) = match event {
                            Ok(Event::Record { time, phase, buffer, ticket }) => (time, phase, buffer, ticket),
                            Ok(Event::Finish(done)) => {
                                if file.flush().is_ok() {
                                    let _ = done.send(());
                                }
                                return;
                            }
                            Err(_) => break,
                        };
                        let lost = LOST.load(Ordering::Relaxed);
                        if writeln!(file, "{time},{phase},{buffer},{ticket},{lost}").is_err() {
                            break;
                        }
                    }
                })
                .ok()?;
            Some(tx)
        });
        Self { writer: tx.as_ref(), film: std::env::var_os("OLO_BROWSER_NUMBERED_FILM").as_deref() == Some(std::ffi::OsStr::new("1")) }
    }

    pub fn frame(self, buffer: u64, frame: &olo_browser_engine::Frame) -> Option<Ticket> {
        let tx = self.writer?;
        let ticket = Ticket { tx, buffer, number: crate::next_id() };
        ticket.mark("received");
        ticket.mark(if frame.fourcc.is_some() { "dmabuf" } else { "bitmap" });
        if self.film
            && let Some(number) = film_number(frame)
        {
            Ticket { buffer: number, ..ticket }.mark("film");
        }
        Some(ticket)
    }

    pub fn scroll(self) {
        if let Some(tx) = self.writer {
            Ticket { tx, buffer: 0, number: 0 }.mark("scroll");
        }
    }
}

// The display thread can return the last frame as its connection closes.
// Only wait after the kit has joined it. A stalled trace must not hold Browser open.
pub fn finish() {
    if let Some(Some(tx)) = WRITER.get()
        && !finish_writer(tx)
    {
        eprintln!("Browser could not finish the frame trace");
    }
}

fn finish_writer(tx: &SyncSender<Event>) -> bool {
    let (done, written) = mpsc::channel();
    tx.try_send(Event::Finish(done)).is_ok() && written.recv_timeout(Duration::from_secs(2)).is_ok()
}

// Each picture in tools/browser/video-fixture.cpp has eleven light or dark
// squares. Check the gaps and the two sides of every square before accepting
// a number. Only the bitmap receiver reads this row, before returning credit.
fn film_number(frame: &olo_browser_engine::Frame) -> Option<u64> {
    if frame.fourcc.is_some() || (frame.width, frame.height) != (1920, 1080) {
        return None;
    }
    let plane = frame.planes.first()?;
    let offset = u64::from(plane.offset) + 886 * u64::from(plane.stride);
    let mut row = [0u8; 1920 * 4];
    if plane.stride < row.len() as u32 || rustix::io::pread(frame.files.first()?, &mut row[..], offset).ok()? != row.len() {
        return None;
    }
    let blue = |x: usize| row[x * 4];
    let mut number = 0u64;
    let mut gaps = 0;
    for bit in 0..11 {
        let x = 154 + 150 * bit;
        let level = blue(x);
        if level.abs_diff(blue(x - 32)) > 32 || level.abs_diff(blue(x + 32)) > 32 {
            return None;
        }
        match level {
            0..=32 => (),
            200..=255 => number |= 1 << bit,
            _ => return None,
        }
        if (112..=202).contains(&blue(x + 75)) {
            gaps += 1;
        }
    }
    (gaps >= 9 && number < 1800).then_some(number)
}

#[derive(Clone, Copy)]
pub struct Ticket {
    tx: &'static SyncSender<Event>,
    buffer: u64,
    number: u64,
}

impl Ticket {
    pub fn presentation(self, outcome: FramePresentation) {
        match outcome {
            FramePresentation::Presented { at, hardware } => self.record(if hardware { "hardware" } else { "presented" }, at.as_nanos() as u64),
            FramePresentation::Discarded => self.mark("discarded"),
            FramePresentation::UnsupportedClock => self.mark("unknown-clock"),
            FramePresentation::Unavailable => self.mark("no-feedback"),
        }
    }

    pub fn mark(self, phase: &'static str) {
        let now = clock_gettime(ClockId::Monotonic);
        let time = now.tv_sec as u64 * 1_000_000_000 + now.tv_nsec as u64;
        self.record(phase, time);
    }

    fn record(self, phase: &'static str, time: u64) {
        if self.tx.try_send(Event::Record { time, phase, buffer: self.buffer, ticket: self.number }).is_err() {
            LOST.fetch_add(1, Ordering::Relaxed);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn closing_browser_writes_the_last_release() {
        static STREAM: OnceLock<Option<SyncSender<Event>>> = OnceLock::new();
        let folder = tempfile::tempdir().unwrap();
        let path = folder.path().join("frames.csv");
        let trace = Trace::open_at(&STREAM, || Some(path.clone().into_os_string()));
        let tx = trace.writer.unwrap();
        let ticket = Ticket { tx, buffer: 7, number: 11 };
        ticket.record("presented", 23);
        ticket.record("released", 29);
        assert!(finish_writer(tx));
        assert_eq!(std::fs::read_to_string(path).unwrap(), "23,presented,7,11,0\n29,released,7,11,0\n");
    }
}
