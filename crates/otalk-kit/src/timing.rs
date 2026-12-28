//! One sight mark for the first frame of a revision. Presentation comes
//! from app_server. An obscured window can flush without being seen.

use std::path::PathBuf;

use olo_kit::{Cx, SightEvent, SightWatch, store};
use rustix::time::{ClockId, clock_gettime};
use serde::Serialize;

use crate::bridge::{Message, Window};

pub(crate) fn monotonic_us() -> u64 {
    let now = clock_gettime(ClockId::Monotonic);
    now.tv_sec as u64 * 1_000_000 + now.tv_nsec as u64 / 1_000
}

#[derive(Default, Serialize)]
pub(crate) struct Staging {
    pub(crate) ready_us: u64,
    pub(crate) safe_wait_us: u64,
    pub(crate) published_us: Option<u64>,
    pub(crate) build_started_us: Option<u64>,
    pub(crate) build_done_us: Option<u64>,
    pub(crate) prepared_us: Option<u64>,
    pub(crate) used_pending: bool,
    pub(crate) voted_us: Option<u64>,
}

#[derive(Serialize)]
struct Timing {
    version: u32,
    window: u64,
    revision: String,
    serial: u64,
    #[serde(flatten)]
    staging: Staging,
    activated_us: u64,
    layout_paint_us: Option<u64>,
    submitted_us: Option<u64>,
    presented_us: Option<u64>,
    local: Option<bool>,
    status: &'static str,
}

pub(crate) struct Capture {
    path: PathBuf,
    watch: Option<SightWatch>,
    timing: Timing,
    layout: Option<u64>,
}

impl Capture {
    pub(crate) fn mark(path: PathBuf, window: u64, revision: String, serial: u64, staging: Option<Staging>, build: Option<(u64, u64)>, cx: &mut Cx<Window>) -> Self {
        let activated_us = monotonic_us();
        let mut staging = staging.unwrap_or(Staging { ready_us: activated_us, ..Staging::default() });
        if let Some((start, end)) = build {
            staging.build_started_us = Some(start);
            staging.build_done_us = Some(end);
        }
        let to = cx.messenger();
        let watch = cx.watch_sight(move |event| {
            to.send(Message::Sight(serial, event));
        });
        cx.mark_sight(&watch);
        cx.after_flush(move |cx| {
            let at = monotonic_us();
            cx.update_main_view(move |view: &mut Window, _| view.submitted(serial, at));
        });
        let timing = Timing { version: 1, window, revision, serial, staging, activated_us, layout_paint_us: None, submitted_us: None, presented_us: None, local: None, status: "submitted" };
        Self { path, watch: Some(watch), timing, layout: None }
    }

    pub(crate) fn body(&mut self) {
        if self.layout.is_none() {
            self.layout = Some(monotonic_us());
        }
    }

    pub(crate) fn submitted(&mut self, serial: u64, at: u64) {
        if self.timing.serial == serial {
            self.timing.submitted_us = Some(at);
            self.timing.layout_paint_us = self.layout.map(|start| at.saturating_sub(start));
            store::save(&self.path, &self.timing);
        }
    }

    pub(crate) fn sight(&mut self, serial: u64, event: SightEvent) {
        if self.timing.serial != serial || self.watch.is_none() {
            return;
        }
        match event {
            SightEvent::Shown { local, at } => {
                self.timing.presented_us = Some(at.as_micros() as u64);
                self.timing.local = Some(local);
                self.timing.status = "presented";
                self.watch = None;
            }
            SightEvent::Hidden(_) => self.timing.status = "hidden",
            SightEvent::Ended(_) => {
                self.timing.status = "unavailable";
                self.watch = None;
            }
            _ => return,
        }
        store::save(&self.path, &self.timing);
    }
}

// The trace records host timings, task fingerprints and fixed operation names. The
// receiver sleeps between turns. A full channel drops samples instead
// of delaying the window or worker. A new window starts a new file.
type Sender = std::sync::mpsc::SyncSender<Job>;

pub(crate) struct Jobs {
    to: Sender,
    window: u64,
    sequence: u64,
}

#[derive(Default, Serialize)]
struct Job {
    version: u32,
    window: u64,
    sequence: u64,
    serial: u64,
    kind: &'static str,
    dispatched_us: u64,
    started_us: u64,
    advance_us: Option<u64>,
    tasks: Option<otalk_runtime::TaskTimings>,
    operation_us: Option<u64>,
    render_us: Option<u64>,
    bridge_us: Option<u64>,
    total_us: u64,
    success: bool,
}

pub(crate) struct Probe {
    to: Sender,
    job: Job,
    last: u64,
}

impl Jobs {
    pub(crate) fn start(dir: PathBuf, window: u64) -> Option<Self> {
        let (to, from) = std::sync::mpsc::sync_channel::<Job>(256);
        std::thread::Builder::new()
            .name("otalk timings".into())
            .spawn(move || {
                use std::{io::Write, os::unix::fs::DirBuilderExt as _};
                if std::fs::DirBuilder::new().recursive(true).mode(0o700).create(&dir).is_err() {
                    return;
                }
                let Ok(file) = tempfile::NamedTempFile::new_in(&dir) else { return };
                let Ok(mut out) = file.persist(dir.join(format!("jobs-{window}.jsonl"))) else { return };
                for job in from.into_iter().take(100_000) {
                    let Ok(mut line) = serde_json::to_vec(&job) else { break };
                    line.push(b'\n');
                    if out.write_all(&line).is_err() {
                        break;
                    }
                }
            })
            .ok()?;
        Some(Self { to, window, sequence: 0 })
    }

    pub(crate) fn dispatch(&mut self, serial: u64, kind: &'static str) -> Probe {
        self.sequence += 1;
        let job = Job { version: 1, window: self.window, sequence: self.sequence, serial, kind, dispatched_us: monotonic_us(), ..Job::default() };
        Probe { to: self.to.clone(), job, last: 0 }
    }
}

impl Probe {
    pub(crate) fn start(&mut self) {
        self.last = monotonic_us();
        self.job.started_us = self.last;
    }

    fn elapsed(&mut self) -> u64 {
        let now = monotonic_us();
        now.saturating_sub(std::mem::replace(&mut self.last, now))
    }

    // advance includes any task continuations (for example, indexing)
    // and their host calls. The operation excludes that interval.
    pub(crate) fn advanced(&mut self, tasks: Option<otalk_runtime::TaskTimings>) {
        self.job.advance_us = Some(self.elapsed());
        // Bound the space retained by the trace channel for any worker response.
        self.job.tasks = tasks.filter(|t| t.len() <= 1024);
    }
    pub(crate) fn operated(&mut self) {
        self.job.operation_us = Some(self.elapsed());
    }
    // render includes the child process round trip and state encoding.
    pub(crate) fn rendered(&mut self) {
        self.job.render_us = Some(self.elapsed());
    }
    // The bridge translates captions, publishes inspection metadata and
    // copies the window state. Olo's frames query times native layout.
    pub(crate) fn finish(mut self, success: bool) {
        if self.job.render_us.is_some() {
            self.job.bridge_us = Some(self.elapsed());
        }
        self.job.total_us = monotonic_us().saturating_sub(self.job.started_us);
        self.job.success = success;
        let _ = self.to.try_send(self.job);
    }
}
