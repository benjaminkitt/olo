//! Tasks yield at a wait or file operation. Only a committed turn can start an
//! operation. The worker resumes each suspended machine at most once.

use otalk_lang::library::library;
use serde_json::Value as J;
use std::{collections::BTreeMap, sync::Arc, time::Instant};

use crate::{
    DesktopRequest, Runtime, Tone,
    runtime::Task,
    source::FILES,
    value::Value,
    vm::{Flow, LONGEST, Machine, Res, Vm, stop, too_much},
};

fn desktop_request(vm: &mut Vm, key: &str, args: &[Value]) -> Res<Option<DesktopRequest>> {
    let mut text = |i: usize| {
        let s = args[i].as_str();
        if s.len() > DesktopRequest::MAX_HANDLE {
            return too_much("The desktop argument is too long.");
        }
        vm.charge(s.len())?;
        Ok(s.to_owned())
    };
    let request = match key {
        "browse_folder" => DesktopRequest::Browse(text(0)?),
        "folder_usage" => DesktopRequest::Usage(text(0)?),
        "file_action" => DesktopRequest::FileAction(text(0)?, text(1)?),
        "activity_snapshot" => DesktopRequest::Activity,
        "capture_screen" => DesktopRequest::Capture { window: args[0].as_bool(), border: args[1].as_bool(), pointer: args[2].as_bool(), delay: args[3].as_int() },
        _ => return Ok(None),
    };
    request.validate().or_else(stop)?;
    Ok(Some(request))
}

/// Wall time inside the interpreter, grouped by the fingerprint of the
/// declared task name. A task starts a new slice whenever it resumes.
#[derive(Default, Debug, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TaskTiming {
    pub slices: u32,
    pub active_ns: u64,
}

pub type TaskTimings = BTreeMap<u64, TaskTiming>;

impl Runtime {
    pub fn next_wake(&self) -> Option<i64> {
        self.tasks.iter().map(|t| t.at).chain(self.timers.iter().map(|t| t.at)).chain(self.wake).chain(self.vm.choose_files.then_some(self.vm.now)).min()
    }

    pub fn cancel_tasks(&mut self) {
        self.vm.tones.clear();
        self.tasks.clear();
        self.vm.choose_files = false;
    }

    /// Advance by elapsed milliseconds. The host sleeps until next_wake and
    /// renders only after a wake or an incoming event.
    pub fn advance(&mut self, millis: i64) -> Res<()> {
        self.advance_with(millis, None, None)
    }

    /// Measure only the task slices executed by this call. Suspended time,
    /// file panels and the host's transaction checks are outside the timer.
    pub fn advance_timed(&mut self, millis: i64) -> Res<TaskTimings> {
        let mut tasks = TaskTimings::new();
        self.advance_with(millis, None, Some(&mut tasks))?;
        Ok(tasks)
    }

    fn advance_clock(&mut self, at: i64) {
        // Simulated input drains due tasks before each check step. Avoid
        // a round trip to the host when the clock still reads the same.
        if !self.checking || self.vm.now != at {
            self.vm.now = at;
            self.vm.host.clock(at);
        }
    }

    /// A late desktop wake still runs one deadline at a time. The task and
    /// the following input can read the observed time until the next advance.
    pub fn advance_with(&mut self, millis: i64, wake_time: Option<i64>, times: Option<&mut TaskTimings>) -> Res<()> {
        self.vm.tones.clear();
        if self.startup.pending() {
            return stop("Finish opening the window before starting tasks.");
        }
        if millis < 0 {
            return stop("A time interval cannot be negative.");
        }
        self.vm.wake_time = wake_time;
        self.advance_due(millis, times).inspect_err(|_| self.vm.tones.clear())
    }

    fn advance_due(&mut self, millis: i64, mut times: Option<&mut TaskTimings>) -> Res<()> {
        let mut end = self.vm.now.saturating_add(millis);
        let mut remaining = self.vm.limits.jobs.saturating_mul(16).max(1);
        let mut voices = Vec::new();
        loop {
            self.vm.interrupt()?;
            Tone::merge(&mut voices, &mut self.vm.tones);
            let Some(at) = self.next_wake().filter(|at| *at <= end) else { break };
            if remaining == 0 {
                return too_much("Too many tasks woke in one turn.");
            }
            remaining -= 1;
            self.advance_clock(self.vm.now.max(at));
            if self.wake == Some(at) {
                self.wake = None;
            }
            if std::mem::take(&mut self.vm.choose_files) {
                let paths = if self.checking {
                    std::mem::take(&mut self.sandbox.selected)
                } else {
                    let Some(files) = self.files.as_mut() else { return stop("File selection is unavailable.") };
                    files.choose_files().or_else(stop)?
                };
                self.vm.items(paths.len())?;
                // A cancelled panel still completes the app's request.
                self.event("drop", &[J::from(paths)])?;
                continue;
            }
            if let Some(i) = self.tasks.iter().position(|t| t.at == at) {
                let task = self.tasks.remove(i);
                if task.revision == self.revision {
                    self.resume(task, times.as_deref_mut(), &mut end)?;
                }
                continue;
            }
            if let Some(i) = self.timers.iter().position(|t| t.at == at) {
                let t = self.timers[i];
                if let Some(at) = t.at.checked_add(t.every) {
                    self.timers[i].at = at;
                } else {
                    self.timers.remove(i);
                }
                self.turn("every", |vm| {
                    let on = vm.program.ons[t.index].clone();
                    if let Some(f) = on.when
                        && !vm.call_func(&mut Machine::default(), f, [])?.as_bool()
                    {
                        return Ok(());
                    }
                    vm.call_func(&mut Machine::default(), on.body, [])?;
                    Ok(())
                })?;
            }
        }
        self.advance_clock(end);
        self.vm.tones = voices;
        Ok(())
    }

    fn resume(&mut self, mut task: Task, times: Option<&mut TaskTimings>, end: &mut i64) -> Res<()> {
        let queued = self.tasks.len();
        let isolated = self.checking || self.vm.host.isolated();
        let mut desktop = None;
        let (flow, mut weight) = self.counting("task", true, |vm, weight| {
            vm.origin = task.origin.clone();
            let probe = times.map(|times| (times.entry(task.machine.task_id(&vm.program)).or_default(), Instant::now()));
            let flow = vm.run(&mut task.machine, 0)?;
            if let Some((timing, start)) = probe {
                timing.active_ns += start.elapsed().as_nanos() as u64;
                timing.slices += 1;
            }
            if let Flow::Wait(id, args) = &flow {
                if queued + vm.starts.len() + usize::from(vm.choose_files) >= vm.limits.jobs {
                    return too_much("Too many tasks are waiting.");
                }
                desktop = desktop_request(vm, &library().entries[*id as usize].key, args)?;
                if desktop.is_none() || !isolated {
                    vm.source(&task.machine)?;
                }
                for v in &task.machine.stack {
                    vm.charge_value(v, 0)?;
                }
                task.machine.weigh(weight);
            }
            Ok(flow)
        })?;
        let Flow::Wait(id, args) = flow else { return Ok(()) };
        let entry = &library().entries[id as usize];
        let handle = |v: &Value| match v {
            Value::File(_, s) if !s.is_empty() => Ok(s.as_str().to_owned()),
            _ => stop("This file handle is no longer valid."),
        };
        let response = match entry.key.as_str() {
            "wait" => {
                task.at = self.vm.now.saturating_add(args[0].as_int().max(1));
                None
            }
            "choose_place" => {
                let selected = if self.checking {
                    std::mem::take(&mut self.sandbox.selected).into_iter().next()
                } else {
                    let Some(files) = self.files.as_mut() else { return stop("File selection is unavailable.") };
                    files.choose_place(args[0].as_str()).or_else(stop)?
                };
                if selected.as_ref().is_some_and(|s| s.len() > 4096) {
                    return too_much("The file handle is too long.");
                }
                Some(selected.map_or(Value::None, |s| Value::File(self.vm.sources.named(FILES), Arc::new(s))))
            }
            "read_text" => {
                let file = handle(&args[0])?;
                let text = if self.checking {
                    self.sandbox.files.get(&file).cloned()
                } else {
                    let Some(files) = self.files.as_mut() else { return stop("File reading is unavailable.") };
                    files.read_text(&file).or_else(stop)?
                };
                if text.as_ref().is_some_and(|s| s.len() > LONGEST) {
                    return too_much("The file is too large.");
                }
                Some(text.map_or(Value::None, |s| Value::Text(self.vm.sources.named(FILES), Arc::new(s))))
            }
            "save_text" => {
                let file = handle(&args[1])?;
                let answer = if self.checking {
                    self.vm.charge(args[0].as_str().len())?;
                    self.sandbox.files.insert(file, args[0].as_str().into());
                    None
                } else {
                    let Some(files) = self.files.as_mut() else { return stop("File saving is unavailable.") };
                    files.save_text(args[0].as_str(), &file).or_else(stop)?
                };
                Some(answer.map_or(Value::None, Value::text))
            }
            _ => {
                let Some(request) = desktop else { return stop("The host does not support this task operation.") };
                self.vm.interrupt()?;
                let text = if isolated {
                    "{}".to_owned()
                } else {
                    let Some(files) = self.files.as_mut() else { return stop("Desktop access is unavailable.") };
                    let text = files.desktop(request).or_else(stop)?;
                    if let Some(completed) = files.desktop_clock() {
                        // Time spent in a permission panel belongs before
                        // the next sample and its wait. Move other pending
                        // deadlines with the clock so none fire in a burst.
                        *end = (*end).max(completed);
                        self.set_clock(*end);
                        task.at = *end;
                    }
                    text
                };
                Some(Value::Text(self.vm.sources.named(FILES), Arc::new(text)))
            }
        };
        self.vm.interrupt()?;
        if let Some(value) = response {
            self.vm.native_result(&value)?;
            weight.add(&value);
            if weight.bytes.saturating_add(size_of::<Value>()) > self.vm.limits.bytes {
                return too_much("The file reply exceeds the remaining memory limit.");
            }
            task.machine.stack.push(value);
        }
        self.tasks.push(task);
        Ok(())
    }
}
