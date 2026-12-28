//! The worker can request typed host operations only through its socket.

use anyhow::{Result, ensure};
use otalk_lang::{Inputs, Span};
use otalk_runtime::{Cause, DesktopRequest, Edit, Effect, Files, Host, Query, Runtime, Stop, Thing, Tone};
use serde_json::Value as J;
use std::{
    fs::File,
    os::fd::FromRawFd,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use crate::{
    restrict,
    wire::{self, Answer, Command, Initialize, Message, Operation, Output, Preparation, Reply, Request, Response, Start, WindowSource},
};

#[derive(Clone)]
struct Bridge {
    socket: Arc<Mutex<File>>,
    isolated: bool,
    defer_empty_checks: bool,
    desktop_tasks: bool,
    completed: Option<i64>,
    origins: Vec<(Span, String)>,
    display: Option<otalk_runtime::WindowDisplay>,
}
impl Bridge {
    fn call(&self, request: Request) -> Reply {
        let mut socket = self.socket.lock().expect("worker owns the socket");
        wire::send(&mut *socket, &Message::Call(request)).map_err(|_| "Cannot send the request to Olo.".to_owned())?;
        wire::receive(&mut *socket).map_err(|_| "Cannot read the reply from Olo.".to_owned())?
    }
    fn done(&self, request: Request) -> Result<(), String> {
        match self.call(request)? {
            Response::Ok => Ok(()),
            _ => Err("Expected acknowledgement from Olo.".into()),
        }
    }
    fn optional(&self, request: Request) -> Result<Option<String>, String> {
        match self.call(request)? {
            Response::Optional(s) => Ok(s),
            _ => Err("Expected a file response from Olo.".into()),
        }
    }
}

impl Host for Bridge {
    fn take_initial_display(&mut self) -> Option<otalk_runtime::WindowDisplay> {
        self.display.take()
    }
    fn origins(&self) -> Vec<(Span, String)> {
        self.origins.clone()
    }
    fn clock(&mut self, millis: i64) {
        if self.isolated {
            let _ = self.done(Request::Clock(millis));
        }
    }
    fn isolated(&self) -> bool {
        self.isolated
    }
    fn defer_empty_checks(&self) -> bool {
        self.defer_empty_checks
    }
    fn begin(&mut self, id: u64) -> Result<(), String> {
        self.done(Request::Begin(id))
    }
    fn commit(&mut self) -> Result<(), String> {
        self.done(Request::Commit)
    }
    fn rollback(&mut self) {
        let _ = self.done(Request::Rollback);
    }
    fn source(&mut self, stack: &[Span]) -> Result<(), String> {
        self.done(Request::Source(stack.to_vec()))
    }
    fn query(&mut self, q: &Query) -> Result<Vec<Thing>, String> {
        match self.call(Request::Query(q.clone()))? {
            Response::Records(rows) => Ok(rows),
            _ => Err("Expected records from Olo.".into()),
        }
    }
    fn edit(&mut self, e: Edit, by: &Cause) -> Result<String, String> {
        match self.call(Request::Edit(e, by.clone()))? {
            Response::Text(s) => Ok(s),
            _ => Err("Expected a record ID from Olo.".into()),
        }
    }
    fn effect(&mut self, e: Effect, by: &Cause) -> Result<(), String> {
        self.done(Request::Effect(e, by.clone()))
    }
    fn ask(&mut self, app: &str, offer: &str, args: &[J]) -> Result<J, String> {
        match self.call(Request::Ask(app.into(), offer.into(), args.to_vec()))? {
            Response::Json(j) => Ok(j),
            _ => Err("Expected a result from the other app.".into()),
        }
    }
    fn offer(&mut self, app: &str, offer: &str, args: &[J], by: &Cause) -> Result<(), String> {
        self.done(Request::Offer(app.into(), offer.into(), args.to_vec(), by.clone()))
    }
    fn give(&mut self, kind: &str, body: J) -> Result<(), String> {
        self.done(Request::Give(kind.into(), body))
    }
    fn kept(&mut self, name: &str, shape: &str) -> Result<Option<J>, String> {
        match self.call(Request::Kept(name.into(), shape.into()))? {
            Response::Saved(v) => Ok(v),
            _ => Err("Expected a saved value from Olo.".into()),
        }
    }
    fn keep(&mut self, name: &str, shape: &str, value: J) -> Result<(), String> {
        self.done(Request::Keep(name.into(), shape.into(), value))
    }
}

impl Files for Bridge {
    fn choose_files(&mut self) -> Result<Vec<String>, String> {
        match self.call(Request::Select)? {
            Response::Selection(files) => Ok(files),
            _ => Err("Expected a file selection from Olo.".into()),
        }
    }
    fn choose_place(&mut self, name: &str) -> Result<Option<String>, String> {
        self.optional(Request::Choose(name.into()))
    }
    fn read_text(&mut self, file: &str) -> Result<Option<String>, String> {
        self.optional(Request::Read(file.into()))
    }
    fn save_text(&mut self, text: &str, file: &str) -> Result<Option<String>, String> {
        self.optional(Request::Save(text.into(), file.into()))
    }
    fn desktop(&mut self, request: DesktopRequest) -> Result<String, String> {
        if !self.desktop_tasks || self.isolated {
            return Err("This window cannot use desktop tasks.".into());
        }
        self.completed = None;
        match self.call(Request::Desktop(request))? {
            Response::Text(text) => Ok(text),
            Response::Desktop(text, completed) => {
                self.completed = Some(completed);
                Ok(text)
            }
            _ => Err("Expected a desktop response from Olo.".into()),
        }
    }
    fn desktop_clock(&self) -> Option<i64> {
        self.completed
    }
}

fn answer(result: Result<Output, Stop>, wake: Option<i64>, trace: Vec<String>, tones: Vec<Tone>, stopped_at: Option<i64>) -> Result<wire::Packet, Stop> {
    wire::encode(&Message::Answer(Answer { result, wake, trace, tones, stopped_at })).map_err(crate::encoding_error)
}

fn apply(vm: &mut Runtime, command: Command, sound: bool) -> Result<wire::Packet, Stop> {
    let Command { op, options, budget_ms, wake_time } = command;
    let sound = sound && op.may_sound();
    drop(vm.take_tones());
    vm.set_deadline(Instant::now() + Duration::from_millis(budget_ms.min(300_000)));
    if let Some(clock) = options.clock {
        vm.set_clock(clock)
    }
    if let Some(limits) = options.limits {
        vm.set_limits(limits)
    }
    if let Some(size) = options.viewport {
        vm.set_viewport(size)?;
    }
    if let Some((dark, colors)) = options.theme {
        vm.set_theme(dark, colors)
    }
    for (key, rows, cols) in options.visible {
        vm.set_visible(&key, rows, cols)
    }
    let mut output = Output::Done;
    match op {
        Operation::Open => vm.open()?,
        Operation::Invoke(id, args) => vm.invoke(id, &args)?,
        Operation::Event(name, args) => vm.event(&name, &args)?,
        Operation::Key(key, down) => vm.key(&key, down)?,
        Operation::ReleaseKeys(key) => vm.release_keys(key.as_deref()),
        Operation::Advance(millis) => vm.advance_with(millis, wake_time, None)?,
        Operation::AdvanceTimed(millis) => {
            let mut timings = Default::default();
            vm.advance_with(millis, wake_time, Some(&mut timings))?;
            output = Output::Timings(timings);
        }
        Operation::Setting(name, value) => vm.setting(&name, value)?,
        Operation::Settings => output = Output::Json(vm.settings()?),
        Operation::ImportWindow(snapshot) => vm.import_window(&snapshot)?,
        Operation::Render(w, h) | Operation::RenderWindow(w, h) => {
            let window = matches!(op, Operation::RenderWindow(..));
            return vm.render_shared(w, h, |vm, view| {
                if window {
                    crate::require_content(&view)?;
                }
                answer(Ok(Output::Rendered { view, state: vm.window_state() }), vm.next_wake(), vec![], vec![], None)
            });
        }
        Operation::Transfer(state, context) => vm.restore_window_in(&state, context)?,
        Operation::Restore(state, window) => {
            if window {
                vm.restore_window(&state)?
            } else {
                vm.restore(&state)?
            }
        }
        Operation::Offer(name, args) => output = Output::Json(vm.offer_from("external", &name, &args)?),
        Operation::Check(index) => vm.run_check(index)?,
        Operation::ResetCheck { .. } => return Err(crate::error("Start the next check in a fresh runtime.")),
    }
    let tones = if sound { vm.take_tones() } else { vec![] };
    answer(Ok(output), vm.next_wake(), vm.take_trace(), tones, None)
}

/// Enter from the host's sandbox-init argument before starting any threads.
/// The parent supplies one full-duplex Unix socket as standard input.
pub fn worker() -> Result<()> {
    restrict::restrict()?;
    // SAFETY: the child exclusively owns fd 0. No other part of the child
    // reads stdin, and it exits immediately when this function returns.
    let mut socket = unsafe { File::from_raw_fd(0) };
    wire::announce(&mut socket, true, true)?;
    let capabilities = wire::agree(&mut socket)?;
    let (code, initial, isolated) = if capabilities.prepare_window {
        (wire::receive::<WindowSource>(&mut socket)?, None, false)
    } else {
        let Start { source, ends, imports, clock, seed, zone, isolated, origins, settings, display } = wire::receive(&mut socket)?;
        (WindowSource { source, ends, imports }, Some(Initialize { clock, seed, zone, origins, settings, display }), isolated)
    };
    ensure!(code.source.is_char_boundary(code.ends), "Invalid source length.");
    ensure!(code.imports.len() <= 128 && code.imports.iter().all(|i| i.validate().is_ok()), "Invalid dependency types.");
    let (app, rest) = code.source.split_at(code.ends);
    let checks = rest.strip_prefix('\n').unwrap_or(rest);
    let program = Arc::new(otalk_lang::compile(Inputs { app, checks, others: &code.imports, trying: false }).map_err(|_| anyhow::anyhow!("The worker rejected the source."))?);
    drop(code);
    // A prepared window has no bridge and cannot run an initializer
    // until the parent supplies the verified binding.
    let Initialize { mut clock, mut seed, mut zone, origins, mut settings, mut display } = match initial {
        Some(initial) => initial,
        None => {
            wire::send(&mut socket, &Preparation::Compiled)?;
            wire::receive(&mut socket)?
        }
    };
    ensure!(capabilities.initial_display || display.is_none(), "The host did not negotiate an initial window display.");
    let bridge = Bridge {
        socket: Arc::new(Mutex::new(socket)),
        isolated,
        defer_empty_checks: isolated && capabilities.defer_empty_checks,
        desktop_tasks: capabilities.desktop_tasks,
        completed: None,
        origins,
        display: None,
    };
    loop {
        // The previous VM has dropped before we initialize another one.
        // Only the compiled program, socket and source ownership survive.
        ensure!(capabilities.initial_settings || settings.is_empty(), "The host did not negotiate startup settings.");
        let host = Bridge { display: display.take(), ..bridge.clone() };
        let mut vm = match Runtime::configured_with_settings(program.clone(), Box::new(host), clock, seed, &zone, Arc::default(), Some(settings)) {
            Ok(vm) => vm,
            Err(e) => {
                let mut socket = bridge.socket.lock().unwrap();
                wire::send(&mut *socket, &Message::Answer(Answer { result: Err(e), wake: None, stopped_at: None, trace: vec![], tones: vec![] }))?;
                return Ok(());
            }
        };
        vm.set_files(Box::new(bridge.clone()));
        let mut packet = answer(Ok(Output::Done), vm.next_wake(), vec![], vec![], None)?;
        let mut passed = false;
        loop {
            let command: Command = {
                let mut socket = bridge.socket.lock().unwrap();
                packet.send(&mut *socket)?;
                wire::receive(&mut *socket)?
            };
            if command.wake_time.is_some() {
                ensure!(capabilities.wake_time && matches!(command.op, Operation::Advance(_) | Operation::AdvanceTimed(_)), "Unexpected desktop wake time.");
            }
            if let Operation::ResetCheck { clock: time, seed: random, zone: region, settings: next } = command.op {
                ensure!(capabilities.check_reset && bridge.isolated && passed, "The worker cannot start another check.");
                (clock, seed, zone, settings) = (time, random, region, next);
                break;
            }
            ensure!(capabilities.render_window || !matches!(command.op, Operation::RenderWindow(..)), "Window rendering was not negotiated.");
            ensure!(capabilities.window_context || command.options.viewport.is_none() && !matches!(command.op, Operation::Transfer(..)), "Window context was not negotiated.");
            ensure!(capabilities.window_import || !matches!(command.op, Operation::ImportWindow(_)), "Window imports were not negotiated.");
            ensure!(capabilities.task_timings || !matches!(command.op, Operation::AdvanceTimed(_)), "Task timings were not negotiated.");
            let check = matches!(command.op, Operation::Check(_));
            let advance = capabilities.advance_clock && matches!(command.op, Operation::Advance(_) | Operation::AdvanceTimed(_));
            let outcome = apply(&mut vm, command, capabilities.tones && !isolated);
            passed = check && outcome.is_ok();
            packet = match outcome {
                Ok(packet) => packet,
                Err(e) => {
                    let stopped_at = advance.then(|| vm.clock());
                    answer(Err(e), vm.next_wake(), vm.take_trace(), vec![], stopped_at).or_else(|limit| answer(Err(limit), vm.next_wake(), vec![], vec![], stopped_at))?
                }
            };
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_worker_can_return_a_window_at_the_view_depth_limit() -> Result<()> {
        for depth in [60, 61, 64] {
            let mut body = r#"Text("Dock 7", name: "Destination")"#.to_owned();
            let mut sections = String::new();
            for level in 0..depth - 2 {
                sections.push_str(&format!("view part{level}() {{ Section {{ {body} }} }}\n"));
                body = format!("part{level}()");
            }
            let app = format!("app Orders {{ view {{ Panel {{ {body} }} }} }}\n{sections}");
            let program = otalk_lang::compile(Inputs { app: &app, ..Default::default() }).map_err(|e| anyhow::anyhow!(e.show()))?;
            let mut vm = Runtime::new(Arc::new(program))?;
            vm.open()?;
            let command = Command { op: Operation::RenderWindow(840., 560.), options: Default::default(), budget_ms: 1000, wake_time: None };
            let mut response = Vec::new();
            apply(&mut vm, command, false)?.send(&mut response)?;
            let reply = wire::worker_message(&mut response.as_slice()).unwrap_or_else(|e| panic!("{depth} controls: {e}"));
            let Message::Answer(Answer { result: Ok(Output::Rendered { view, .. }), .. }) = reply else { panic!("No view for {depth} controls") };
            assert_eq!(view.walk().count(), depth);
            assert_eq!(view.walk().last().unwrap().label(), "Destination");
        }
        Ok(())
    }

    #[test]
    fn older_commands_can_edit_and_resume_a_window_without_context() -> Result<()> {
        let app = r#"app Notes {
            state draft = ""
            view { Field(draft, id:"entry", name:"Draft", change:s=>draft=s) }
        }"#;
        let program = Arc::new(otalk_lang::compile(Inputs { app, ..Default::default() }).map_err(|e| anyhow::anyhow!(e.show()))?);
        let run = |vm: &mut Runtime, op: J| -> Result<J> {
            let command = serde_json::json!({"op":op,"options":{"clock":null,"theme":null,"visible":[],"limits":null},"budget_ms":1000});
            let parsed: Command = serde_json::from_value(command.clone())?;
            assert_eq!(serde_json::to_value(&parsed)?, command);
            let mut response = Vec::new();
            apply(vm, parsed, false)?.send(&mut response)?;
            let packet: J = wire::receive(&mut response.as_slice())?;
            Ok(packet["Answer"]["result"]["Ok"].clone())
        };
        let render = serde_json::json!({"Render":[320.,200.]});
        let mut vm = Runtime::new(program.clone())?;
        assert_eq!(run(&mut vm, "Open".into())?, "Done");
        let first = run(&mut vm, render.clone())?;
        let change = &first["Rendered"]["view"]["nodes"][0]["callbacks"]["change"];
        run(&mut vm, serde_json::json!({"Invoke":[change,["Tea"]]}))?;
        let frame = run(&mut vm, render.clone())?;
        let mut saved = frame["Rendered"]["state"].clone();
        saved["$otalk"].as_object_mut().unwrap().remove("timers");
        let mut next = Runtime::new(program)?;
        run(&mut next, serde_json::json!({"Restore":[saved,true]}))?;
        let resumed = run(&mut next, render.clone())?;
        assert_eq!(resumed["Rendered"]["state"]["draft"], "Tea");
        let change = &resumed["Rendered"]["view"]["nodes"][0]["callbacks"]["change"];
        run(&mut next, serde_json::json!({"Invoke":[change,["Tea and pears"]]}))?;
        assert_eq!(run(&mut next, render)?["Rendered"]["state"]["draft"], "Tea and pears");
        Ok(())
    }

    #[test]
    fn a_sounding_event_stays_silent_for_an_older_parent() -> Result<()> {
        struct Live;
        impl Host for Live {}

        let app = r#"app Bell {
            on focus { tone("sine", 440, 440, 100ms, 0.25) }
            view { Text("Bell") }
        }"#;
        let program = otalk_lang::compile(Inputs { app, ..Default::default() }).map_err(|e| anyhow::anyhow!(e.show()))?;
        let mut vm = Runtime::configured(Arc::new(program), Box::new(Live), 0, 1, "UTC")?;
        vm.open()?;
        let prior = [*b"OTWK", wire::VERSION.to_be_bytes(), wire::VERSION.to_be_bytes(), 7_u32.to_be_bytes()].concat();
        let mut current = Vec::new();
        wire::announce(&mut current, false, false)?;
        for (greeting, expected) in [(prior, false), (current, true)] {
            let capabilities = wire::agree(&mut greeting.as_slice())?;
            let command = Command { op: Operation::Event("focus".into(), vec![]), options: Default::default(), budget_ms: 1000, wake_time: None };
            let mut response = Vec::new();
            apply(&mut vm, command, capabilities.tones)?.send(&mut response)?;
            let packet: J = wire::receive(&mut response.as_slice())?;
            let answer = &packet["Answer"];
            assert_eq!(answer["result"]["Ok"], "Done");
            assert_eq!(answer.get("tones").is_some(), expected);
            if expected {
                assert_eq!(answer["tones"].as_array().unwrap().len(), 1);
            }
        }
        Ok(())
    }
}
