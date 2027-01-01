//! Workers take independent cases from a shared suite. Each case gets a
//! fresh VM and store. Evidence returns in source order regardless of which
//! worker finished first.

use std::cmp::Reverse;
use std::collections::VecDeque;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::{
    Arc, Mutex, OnceLock,
    atomic::{AtomicUsize, Ordering},
    mpsc,
};
use std::thread;
use std::time::Instant;

use otalk_lang::{Program, emit::Op};
use otalk_sandbox::Runtime;
use serde::Serialize;

use crate::{Evidence, Fixture, Inputs, Options, Report, Status, StopFlag, host};

const MAX_CHECKS: usize = 4096;
const MAX_BYTES: usize = 8 << 20;

// Cache only complete, successful runs inside the process that checked them.
// A draft and its baseline can both survive until the person chooses Apply.
#[derive(Default)]
struct Cache(VecDeque<(usize, Arc<Report>)>);

impl Cache {
    fn find(&mut self, inputs: &Inputs, force: bool) -> Option<Arc<Report>> {
        let i = self.0.iter().position(|(_, r)| &r.inputs == inputs)?;
        let (size, saved) = self.0.remove(i)?;
        if force {
            return None;
        }
        self.0.push_front((size, saved.clone()));
        Some(saved)
    }

    fn remember(&mut self, report: &Report, bytes: usize) {
        if bytes > MAX_BYTES {
            return;
        }
        self.0.retain(|(_, r)| r.inputs != report.inputs);
        while self.0.len() >= 4 || self.0.iter().map(|(n, _)| n).sum::<usize>() + bytes > MAX_BYTES {
            self.0.pop_back();
        }
        self.0.push_front((bytes, Arc::new(report.clone())));
    }
}

#[derive(Clone, Debug, Serialize)]
pub struct Progress {
    pub rule: String,
    pub name: String,
    pub done: usize,
    pub total: usize,
    pub status: Option<Status>,
}

pub struct Job {
    pub progress: mpsc::Receiver<Progress>,
    cancel: StopFlag,
    result: mpsc::Receiver<(Report, Instant)>,
    finished: bool,
}

impl Job {
    pub fn cancel(&self) {
        self.cancel.store(true, Ordering::Relaxed);
    }
    pub fn wait(self) -> Report {
        self.wait_with_completion().0
    }

    /// The worker may finish while the publisher is still saving source.
    /// Return its completion time so a slow save cannot inflate check time.
    pub fn wait_with_completion(mut self) -> (Report, Instant) {
        let result = self.result.recv().expect("the worker sends one report");
        self.finished = true;
        result
    }
}

impl Drop for Job {
    fn drop(&mut self) {
        if !self.finished {
            self.cancel();
        }
    }
}

struct Suite {
    report: Report,
    // (evidence slot in source order, program check index) in dispatch order.
    selected: Vec<(usize, usize)>,
    proofs: Vec<Option<Evidence>>,
    next: usize,
    done: usize,
    bytes: usize,
    stopped: bool,
}

// Count each direct helper call, including repeated setup actions. Bound
// the scan of each check and never follow calls inside a helper.
fn cost(program: &Program, index: usize) -> usize {
    let code = |body: u32| program.funcs.get(body as usize).map_or(&[][..], |f| f.ops.as_slice());
    let ops = code(program.checks[index].body);
    ops.iter().take(1024).fold(ops.len(), |cost, op| match op {
        Op::Call(body) => cost.saturating_add(code(*body).len()),
        _ => cost,
    })
}

struct Work {
    program: Arc<Program>,
    options: Options,
    deadline: Instant,
    progress: mpsc::SyncSender<Progress>,
    result: mpsc::SyncSender<(Report, Instant)>,
    cache: Arc<Mutex<Cache>>,
    fixture: OnceLock<Fixture>,
    suite: Mutex<Option<Suite>>,
}

impl Work {
    fn report(&self, issue: Option<String>) -> Report {
        Report { inputs: Inputs::new(&self.program, &self.options), evidence: vec![], issue, cached: false }
    }

    fn status(&self) -> Option<Status> {
        if self.options.cancel.load(Ordering::Relaxed) {
            Some(Status::Cancelled)
        } else if Instant::now() >= self.deadline {
            Some(Status::TimedOut)
        } else {
            None
        }
    }

    fn check(&self, index: usize, child: &mut Option<Runtime>) -> Evidence {
        let p = &self.program;
        let c = &p.checks[index];
        let mut proof = Evidence {
            rule: c.line.to_string(),
            name: c.how.to_string(),
            check: c.at.of(&p.source).to_owned(),
            starts_at: c.at.start,
            status: Status::Inconclusive,
            trace: vec![],
            effects: vec![],
            assertion: None,
            actual: None,
            span: None,
        };
        if let Some(status) = self.status() {
            proof.status = status;
            return proof;
        }
        let options = &self.options;
        let fixture = self.fixture.get_or_init(|| Fixture { clock: options.clock, seed: options.seed, timezone: options.timezone.clone(), settings: options.settings.clone(), ..Default::default() });
        match host::build(p.clone(), fixture, &options.dependencies, options.cancel.clone(), Some(self.deadline), child.take()) {
            Err(error) => proof.actual = Some(error.to_string()),
            Ok((mut app, recording)) => {
                match app.run_check(index) {
                    Ok(()) => proof.status = Status::Passed,
                    Err(stop) => {
                        proof.actual = Some(stop.say);
                        proof.span = Some([stop.at.start, stop.at.end]);
                        if stop.expected {
                            proof.status = Status::Failed;
                            proof.assertion = Some(stop.at.of(&p.source).to_owned());
                        }
                    }
                }
                proof.trace = app.take_trace();
                if proof.status == Status::Passed && !proof.trace.iter().any(|s| s.starts_with("expect at bytes ")) {
                    proof.status = Status::Inconclusive;
                    proof.actual = Some("No assertion ran.".into());
                }
                proof.effects = recording.take();
                if proof.status == Status::Passed && app.can_reset_check() {
                    *child = Some(app);
                }
            }
        }
        if let Some(status) = self.status() {
            proof.status = status;
        }
        proof
    }

    fn prepare(&self) -> Suite {
        let mut report = self.report(None);
        let p = &self.program;
        let rules = &self.options.rules;
        let mut selected = Vec::new();
        if p.checks.len() > MAX_CHECKS {
            report.issue = Some(format!("A suite can run at most {MAX_CHECKS} checks."));
        } else if let Some(rule) = rules.iter().find(|s| !p.checks.iter().any(|c| c.line.as_ref() == s.as_str())) {
            report.issue = Some(format!("No check covers “{rule}”."));
        } else if p.checks.is_empty() {
            report.issue = Some("This app has no checks.".into());
        } else {
            if self.status().is_none() && (rules.is_empty() || self.options.rerun) {
                let cached = self.cache.lock().unwrap().find(&report.inputs, self.options.rerun);
                if rules.is_empty()
                    && let Some(last) = cached
                {
                    report = (*last).clone();
                    report.cached = true;
                }
            }
            if !report.cached {
                selected = p.checks.iter().enumerate().filter(|(_, c)| rules.is_empty() || rules.iter().any(|s| s == c.line.as_ref())).map(|(i, _)| i).enumerate().collect();
                if self.status().is_none() {
                    selected.sort_by_cached_key(|&(_, index)| Reverse(cost(p, index)));
                }
            }
        }
        let bytes = serde_json::to_vec(&report.inputs).map_or(MAX_BYTES, |b| b.len());
        Suite { report, proofs: vec![None; selected.len()], selected, next: 0, done: 0, bytes, stopped: false }
    }

    fn next(&self) -> Option<(usize, usize, Progress)> {
        let mut suite = self.suite.lock().unwrap();
        let state = suite.get_or_insert_with(|| self.prepare());
        if state.stopped {
            return None;
        }
        let &(slot, index) = state.selected.get(state.next)?;
        state.next += 1;
        let c = &self.program.checks[index];
        let progress = Progress { rule: c.line.to_string(), name: c.how.to_string(), done: state.done, total: state.selected.len(), status: None };
        let _ = self.progress.try_send(progress.clone());
        Some((slot, index, progress))
    }

    fn work(&self) {
        let mut child = None;
        while let Some((slot, index, progress)) = self.next() {
            let proof = self.check(index, &mut child);
            let size = serde_json::to_vec(&proof).map_or(MAX_BYTES + 1, |b| b.len());
            let mut suite = self.suite.lock().unwrap();
            let state = suite.as_mut().expect("a case needs its suite");
            state.done += 1;
            let _ = self.progress.try_send(Progress { done: state.done, status: Some(proof.status), ..progress });
            state.bytes = state.bytes.saturating_add(size);
            if state.bytes > MAX_BYTES {
                state.report.issue = Some("The suite produced over 8 MiB of evidence.".into());
                state.stopped = true;
                return;
            }
            state.stopped |= matches!(proof.status, Status::TimedOut | Status::Cancelled);
            state.proofs[slot] = Some(proof);
        }
    }

    fn fail(&self, message: &str) {
        let mut suite = self.suite.lock().unwrap_or_else(|err| err.into_inner());
        if let Some(state) = suite.as_mut() {
            state.report.issue = Some(message.into());
            state.stopped = true;
        } else {
            *suite = Some(Suite { report: self.report(Some(message.into())), selected: vec![], proofs: vec![], next: 0, done: 0, bytes: 0, stopped: true });
        }
    }
}

impl Drop for Work {
    fn drop(&mut self) {
        // All workers have dropped their isolated processes by this point.
        let Some(mut state) = self.suite.get_mut().unwrap_or_else(|err| err.into_inner()).take() else { return };
        if !state.report.cached {
            state.report.evidence = state.proofs.into_iter().flatten().collect();
            if self.options.rules.is_empty() && state.done == state.selected.len() && state.report.passed() && self.status().is_none() {
                self.cache.lock().unwrap_or_else(|err| err.into_inner()).remember(&state.report, state.bytes);
            }
        }
        let _ = self.result.send((state.report, Instant::now()));
    }
}

#[derive(Clone)]
pub struct Runner {
    queue: mpsc::SyncSender<Arc<Work>>,
    assigned: Arc<AtomicUsize>,
    cache: Arc<Mutex<Cache>>,
    workers: usize,
}

impl Default for Runner {
    fn default() -> Self {
        static RUNNER: OnceLock<Runner> = OnceLock::new();
        RUNNER.get_or_init(|| Self::new(thread::available_parallelism().map_or(2, usize::from).min(4))).clone()
    }
}

impl Runner {
    /// The workers sleep on the channel. Closing the last sender retires them.
    pub fn new(workers: usize) -> Self {
        let workers = workers.clamp(1, 8);
        let (queue, receiver) = mpsc::sync_channel::<Arc<Work>>(32 + workers);
        let assigned = Arc::new(AtomicUsize::new(0));
        let receiver = Arc::new(Mutex::new(receiver));
        let mut count = 0;
        for i in 0..workers {
            let receiver = receiver.clone();
            let assigned = assigned.clone();
            let worker = thread::Builder::new().name(format!("otalk check {i}")).stack_size(8 << 20);
            if worker
                .spawn(move || {
                    loop {
                        let work = receiver.lock().unwrap().recv();
                        let Ok(work) = work else { break };
                        if catch_unwind(AssertUnwindSafe(|| work.work())).is_err() {
                            work.fail("The check worker stopped unexpectedly.");
                        }
                        assigned.fetch_sub(1, Ordering::Relaxed);
                    }
                })
                .is_err()
            {
                break;
            }
            count += 1;
        }
        Self { queue, assigned, cache: Arc::default(), workers: count.max(1) }
    }

    /// A full queue yields an explicit failure without blocking the caller.
    pub fn submit(&self, program: Arc<Program>, options: Options) -> Job {
        let (tx, result) = mpsc::sync_channel(1);
        let (updates, progress) = mpsc::sync_channel(2 * program.checks.len().min(MAX_CHECKS));
        let cancel = options.cancel.clone();
        let now = Instant::now();
        let deadline = now.checked_add(options.timeout).unwrap_or(now);
        let workers = self.workers.min(program.checks.len().max(1));
        let work = Arc::new(Work { program, options, deadline, progress: updates, result: tx, cache: self.cache.clone(), fixture: OnceLock::new(), suite: Mutex::new(None) });
        for i in 0..workers {
            // Every suite gets one place in the queue. A second worker
            // can share it only when there is spare capacity. Otherwise
            // copies of the same suite can crowd out unrelated edits.
            if self.assigned.try_update(Ordering::Relaxed, Ordering::Relaxed, |n| (i == 0 || n < self.workers).then_some(n + 1)).is_err() {
                break;
            }
            if self.queue.try_send(work.clone()).is_err() {
                self.assigned.fetch_sub(1, Ordering::Relaxed);
                // Any accepted worker can finish the entire suite.
                if i == 0 {
                    work.fail("No check worker is available. Try again.");
                }
                break;
            }
        }
        Job { progress, cancel, result, finished: false }
    }

    pub fn run(&self, program: Arc<Program>, options: &Options) -> Report {
        self.submit(program, options.clone()).wait()
    }
}

pub fn run(program: Arc<Program>) -> Report {
    Runner::default().run(program, &Options::default())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn several_windows_can_check_their_before_and_after_versions_at_once() {
        let app = r#"app Count { view { Text("3", name: "count") } }"#;
        let checks = (0..4).map(|n| format!("check count \"Read {n}\" {{ expect screen.number(\"count\") == 3 }}\n")).collect::<String>();
        let program = Arc::new(otalk_lang::compile(otalk_lang::Inputs { app, checks: &checks, ..Default::default() }).unwrap());
        let runner = Runner::new(4);
        let jobs: Vec<_> = (0..32).map(|n| runner.submit(program.clone(), Options { revision: n.to_string(), ..Default::default() })).collect();
        for job in jobs {
            let report = job.wait();
            assert!(report.passed(), "{:?}", report.issue);
            assert_eq!(report.evidence.len(), 4);
        }
    }

    #[test]
    fn repeated_helpers_start_first_but_filtered_evidence_keeps_source_order() {
        let app = r#"app Tally {
            state n = 0
            view {
                Text("{n}", name: "total")
                Button("Add", press: () => n += 1)
            }
        }"#;
        let checks = r#"fn twice() { click("Add"); click("Add") }
            check tally "First" { expect screen.number("total") == 0 }
            check other "Excluded" { twice(); twice(); twice(); expect screen.number("total") == 7 }
            check tally "Direct" { click("Add"); click("Add"); expect screen.number("total") == 3 }
            check tally "Helpers" { twice(); twice(); expect screen.number("total") == 4 }
            check tally "Last" { expect screen.number("total") == 0 }
        "#;
        let program = Arc::new(otalk_lang::compile(otalk_lang::Inputs { app, checks, ..Default::default() }).unwrap());
        let options = Options { rules: vec!["tally".into()], ..Default::default() };
        for workers in [1, 3] {
            let job = Runner::new(workers).submit(program.clone(), options.clone());
            let starts: Vec<_> = job.progress.iter().filter(|p| p.status.is_none()).map(|p| p.name).collect();
            assert_eq!(starts, ["Helpers", "Direct", "First", "Last"]);
            let report = job.wait();
            let evidence: Vec<_> = report.evidence.iter().map(|e| (e.name.as_str(), e.status)).collect();
            assert_eq!(evidence, [("First", Status::Passed), ("Direct", Status::Failed), ("Helpers", Status::Passed), ("Last", Status::Passed)]);
            assert!(!report.passed() && !report.cached);
        }
    }
}
