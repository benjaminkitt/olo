//! Stack bytecode for a single turn of an otalk app.

use std::collections::HashSet;
use std::sync::{
    Arc, OnceLock,
    atomic::{AtomicBool, Ordering},
};
use std::time::Instant;

use otalk_lang::emit::{Bin, Const, Op, Path, PathRoot, PathStep, QueryWhat};
use otalk_lang::library::library;
use otalk_lang::{Program, Span};
use smallvec::SmallVec;

use crate::host::{Cause, Edit, Effect, Host, Query};
use crate::native::{self, Known};
use crate::rng::Rng;
use crate::source::Sources;
use crate::value::{Closure, Key, Map, Src, Value, Weight, order};
use crate::view::{Builder, View};

/// Failure of an action or an assertion. Spans refer to the active program.
#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Stop {
    pub say: String,
    pub at: Span,
    pub func: Arc<str>,
    pub expected: bool,
    pub limit: bool,
}

impl std::fmt::Display for Stop {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if !self.func.is_empty() {
            write!(f, "{} at byte {}. ", self.func, self.at.start)?;
        }
        f.write_str(&self.say)
    }
}
impl std::error::Error for Stop {}

pub type Res<T = Value> = Result<T, Stop>;

pub fn stop<T>(say: impl Into<String>) -> Res<T> {
    Err(Stop { say: say.into(), at: Span::default(), func: "".into(), expected: false, limit: false })
}

pub fn too_much<T>(say: &str) -> Res<T> {
    Err(Stop { say: say.into(), at: Span::default(), func: "".into(), expected: false, limit: true })
}

#[derive(Clone, Copy, Debug, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Limits {
    pub steps: i64,
    pub bytes: usize,
    pub depth: usize,
    pub items: usize,
    pub jobs: usize,
    pub nodes: usize,
}

impl Default for Limits {
    fn default() -> Self {
        Limits { steps: 2_000_000, bytes: 32 << 20, depth: 128, items: 200_000, jobs: 64, nodes: 12_000 }
    }
}

pub const LONGEST: usize = 4_000_000;
#[derive(Clone, Copy, Debug)]
struct Frame {
    func: u32,
    pc: u32,
    base: u32,
}

/// Execution state (value stack and call frames) for one handler, task, or check.
#[derive(Clone, Default)]
pub struct Machine {
    pub stack: Vec<Value>,
    frames: Vec<Frame>,
    check: bool,
}

impl Machine {
    pub(crate) fn task_id(&self, program: &Program) -> u64 {
        let root = &program.funcs[self.frames[0].func as usize];
        otalk_lang::facts::fingerprint([root.name.as_bytes()])
    }

    pub(crate) fn weigh(&self, weight: &mut Weight) {
        weight.bytes += self.stack.capacity() * size_of::<Value>() + self.frames.capacity() * size_of::<Frame>();
        for value in &self.stack {
            weight.add(value);
        }
    }

    pub fn for_check() -> Machine {
        Machine { check: true, ..Machine::default() }
    }
}
pub enum Flow {
    Done,
    Refresh,
    Wait(u16, SmallVec<[Value; 4]>),
}

impl Machine {
    pub fn stack_spans(&self, p: &Program) -> Vec<Span> {
        self.frames
            .iter()
            .map(|f| {
                let code = &p.funcs[f.func as usize];
                code.spans.get((f.pc as usize).saturating_sub(1)).copied().unwrap_or(code.at)
            })
            .collect()
    }
    pub fn at(&self, p: &Program) -> Span {
        let Some(f) = self.frames.last() else { return Span::default() };
        let code = &p.funcs[f.func as usize];
        code.spans.get((f.pc as usize).saturating_sub(1)).copied().unwrap_or(code.at)
    }
}

pub struct Vm {
    pub program: Arc<Program>,
    pub layers: crate::layers::Layers,
    pub preparing: bool,
    consts: Vec<Value>,
    known: &'static [Known],
    pub globals: Vec<Value>,
    pub loaded_keeps: HashSet<usize>,
    pub parts: crate::runtime::Instances,
    pub now: i64,
    pub wake_time: Option<i64>,
    pub rng: Rng,
    pub size: (f64, f64),
    pub host: Box<dyn Host>,
    pub limits: Limits,
    pub cancel: Arc<AtomicBool>,
    pub deadline: Option<Instant>,
    pub steps: i64,
    pub made: usize,
    nested: usize,
    pub sources: Sources,
    pub starts: Vec<(u32, Vec<Value>, Vec<Span>)>,
    pub cause: Cause,
    pub begin_pending: bool,
    pub origin: Vec<Span>,
    pub build: Option<Builder>,
    pub redraw_every: Option<i64>,
    pub screen: Arc<View>,
    pub refresh: bool,
    pub trace: Vec<String>,
    pub tones: Vec<crate::Tone>,
    pub choose_files: bool,
    pub dark: bool,
    pub colors: std::collections::BTreeMap<String, u32>,
    pub keys: HashSet<String>,
    pub visible: crate::view::Ranges,
    pub tables: crate::view::data_table::Tables,
    pub record: Option<crate::checks::Record>,
}

fn constants(p: &Program) -> Vec<Value> {
    let value = |c: &Const| match c {
        Const::Int(v) => Value::Int(0, *v),
        Const::Num(v) => Value::Num(0, *v),
        Const::Text(t) => Value::text(t.to_string()),
        Const::Color(c) => Value::Color(*c),
        Const::Duration(d) => Value::Duration(0, *d),
        Const::Nothing => Value::None,
    };
    p.tables.consts.iter().map(value).collect()
}

impl Vm {
    pub fn new(program: Arc<Program>, host: Box<dyn Host>) -> Vm {
        static NATIVE: OnceLock<Vec<Known>> = OnceLock::new();
        Vm {
            layers: Default::default(),
            preparing: false,
            known: NATIVE.get_or_init(|| library().entries.iter().map(Known::new).collect()),
            sources: Sources::new(&program),
            globals: vec![Value::None; program.globals.len()],
            loaded_keeps: HashSet::new(),
            consts: constants(&program),
            program,
            host,
            parts: Default::default(),
            now: 0,
            wake_time: None,
            rng: Rng::new(0),
            size: (800.0, 600.0),
            limits: Limits::default(),
            cancel: Arc::default(),
            deadline: None,
            steps: 0,
            made: 0,
            nested: 0,
            starts: Vec::new(),
            cause: Cause::default(),
            begin_pending: false,
            origin: Vec::new(),
            build: None,
            redraw_every: None,
            screen: Arc::default(),
            refresh: true,
            trace: Vec::new(),
            tones: Vec::new(),
            choose_files: false,
            dark: false,
            colors: Default::default(),
            keys: Default::default(),
            visible: Default::default(),
            tables: Default::default(),
            record: None,
        }
    }

    pub fn theme(&self, role: &str) -> Res {
        self.colors.get(role).copied().or_else(|| crate::theme::default_color(self.dark, role)).map(Value::Color).map_or_else(|| stop(format!("The window has no color for {role}.")), Ok)
    }

    pub fn interrupt(&self) -> Res<()> {
        if self.cancel.load(Ordering::Relaxed) {
            return stop("The action was cancelled.");
        }
        if self.deadline.is_some_and(|end| Instant::now() >= end) {
            return too_much("The action exceeded its deadline.");
        }
        Ok(())
    }

    pub fn spend(&mut self, steps: usize) -> Res<()> {
        self.steps = self.steps.saturating_sub(i64::try_from(steps).unwrap_or(i64::MAX));
        if self.steps < 0 { too_much("The action exceeded its step limit.") } else { self.interrupt() }
    }

    /// Charge allocations cumulatively so a loop cannot allocate and release
    /// many large temporary collections between checks of retained state.
    pub fn charge(&mut self, bytes: usize) -> Res<()> {
        self.made = self.made.saturating_add(bytes);
        if self.made > self.limits.bytes {
            return too_much("The action exceeded its memory limit.");
        }
        Ok(())
    }
    pub fn grow(&mut self, _m: &Machine, bytes: usize) -> Res<()> {
        self.charge(bytes)
    }
    pub fn items(&self, count: usize) -> Res<()> {
        if count > self.limits.items.min(LONGEST) { too_much("The collection exceeded its item limit.") } else { Ok(()) }
    }
    pub fn note(&mut self, message: String) -> Res<()> {
        if self.trace.len() >= self.limits.items.min(8192) {
            return too_much("The check produced too many steps.");
        }
        self.charge(message.len() + 24)?;
        self.trace.push(message);
        Ok(())
    }
    fn private(&self, m: &Machine, index: u16) -> Res<()> {
        if self.layers.empty() {
            return Ok(());
        }
        let calls = m.frames.iter().map(|frame| {
            let code = &self.program.funcs[frame.func as usize];
            code.spans.get((frame.pc as usize).saturating_sub(1)).copied().unwrap_or(code.at)
        });
        self.layers.global(&self.program, index, self.origin.iter().copied().chain(calls))
    }
    pub fn may_write(&self) -> Res<()> {
        if self.preparing {
            return stop("Wait for activation before writing data or starting an external operation.");
        }
        Ok(())
    }
    pub fn source(&mut self, m: &Machine) -> Res<Vec<Span>> {
        self.spend(100)?;
        let mut stack = self.origin.clone();
        stack.extend(m.stack_spans(&self.program));
        if stack.len() > self.limits.depth {
            return too_much("The action has too many nested calls.");
        }
        self.source_stack(&stack)?;
        Ok(stack)
    }
    pub fn source_stack(&mut self, stack: &[Span]) -> Res<()> {
        if self.begin_pending {
            self.host.begin(self.cause.action).or_else(stop)?;
            self.begin_pending = false;
        }
        self.host.source(stack).or_else(stop)
    }
    pub fn effect(&mut self, m: &Machine, effect: Effect, reason: Option<String>) -> Res {
        self.may_write()?;
        self.source(m)?;
        let bytes = match &effect {
            Effect::Copy(text) | Effect::Notice(text) => text.len(),
        };
        self.charge(bytes + 64)?;
        let by = Cause { lines: self.lines(m), reason, ..self.cause.clone() };
        if let Some(rec) = &mut self.record {
            match &effect {
                Effect::Copy(text) => rec.clipboard = Value::record(vec![Value::text(text), Value::None, Value::list(vec![]), Value::text(""), Value::text(""), Value::text("")]),
                Effect::Notice(text) => rec.notices.push(text.to_owned()),
            }
        }
        self.host.effect(effect, &by).or_else(stop)?;
        Ok(Value::None)
    }
    /// Push `args` and an initial call frame for `func` onto `m`.
    pub fn enter(&mut self, m: &mut Machine, func: u32, args: impl IntoIterator<Item = Value>) {
        m.stack.extend(args);
        self.frame(m, func, None);
    }

    #[inline]
    fn frame(&mut self, m: &mut Machine, func: u32, captured: Option<&Closure>) {
        let code = &self.program.funcs[func as usize];
        let base = m.stack.len() - code.params as usize;
        m.stack.resize(base + code.locals as usize, Value::None);
        if let Some(c) = captured {
            for (slot, v) in code.captured.iter().zip(&c.captured) {
                m.stack[base + *slot as usize] = v.clone();
            }
        }
        m.frames.push(Frame { func, pc: 0, base: base as u32 });
    }

    /// Call a function value from inside a library function.
    pub fn call(&mut self, m: &mut Machine, f: &Value, args: impl IntoIterator<Item = Value>) -> Res {
        let Value::Fn(c) = f else { return stop("There is nothing to call here.") };
        let depth = m.frames.len();
        m.stack.extend(args);
        self.frame(m, c.func, Some(c));
        self.finish(m, depth, c.func)
    }

    /// Synchronously invoke function `func` and return its result.
    pub fn call_func(&mut self, m: &mut Machine, func: u32, args: impl IntoIterator<Item = Value>) -> Res {
        let depth = m.frames.len();
        self.enter(m, func, args);
        self.finish(m, depth, func)
    }

    fn finish(&mut self, m: &mut Machine, depth: usize, func: u32) -> Res {
        if depth >= self.limits.depth {
            return too_much("It called itself without end.");
        }
        match self.run(m, depth)? {
            Flow::Done => {
                let gives = self.program.funcs[func as usize].gives;
                Ok(if gives { m.stack.pop().unwrap_or_default() } else { Value::None })
            }
            _ => stop("It can't wait here."),
        }
    }

    /// Run until the function returns or an operation needs a reply.
    pub fn run(&mut self, m: &mut Machine, until: usize) -> Res<Flow> {
        let program = self.program.clone();
        if self.nested >= 12 {
            return too_much("The action nested too many library calls.");
        }
        self.nested += 1;
        let result = self.steps_of(&program, self.known, m, until);
        self.nested -= 1;
        result.map_err(|mut e| {
            if e.func.is_empty()
                && let Some(f) = m.frames.last()
            {
                let code = &program.funcs[f.func as usize];
                e.func = code.name.clone();
                e.at = code.spans.get((f.pc as usize).saturating_sub(1)).copied().unwrap_or_default();
            }
            e
        })
    }

    fn steps_of(&mut self, program: &Program, known: &[Known], m: &mut Machine, until: usize) -> Res<Flow> {
        macro_rules! pop {
            () => {
                m.stack.pop().expect("a value")
            };
        }
        while m.frames.len() > until {
            let frame = m.frames.last().expect("a frame");
            if m.stack.len() > self.limits.bytes / size_of::<Value>() {
                return too_much("The call stack exceeded its memory limit.");
            }
            let base = frame.base as usize;
            let mut pc = frame.pc as usize;
            let code = &program.funcs[frame.func as usize];
            let ops = &code.ops[..];
            loop {
                if self.steps & 255 == 0 {
                    m.frames.last_mut().expect("a frame").pc = (pc + 1) as u32;
                    self.interrupt()?;
                }
                let op = ops[pc];
                pc += 1;
                self.steps = self.steps.saturating_sub(1);
                if self.steps < 0 {
                    m.frames.last_mut().expect("a frame").pc = pc as u32;
                    return too_much("The action exceeded its step limit.");
                }
                macro_rules! save {
                    () => {
                        m.frames.last_mut().expect("a frame").pc = pc as u32
                    };
                }
                match op {
                    Op::Int(v) => m.stack.push(Value::Int(0, v as i64)),
                    Op::Const(c) => m.stack.push(self.consts[c as usize].clone()),
                    Op::Bool(b) => m.stack.push(Value::Bool(0, b)),
                    Op::None => m.stack.push(Value::None),
                    Op::Pop => {
                        m.stack.pop();
                    }
                    Op::Load(s) => match m.stack[base + s as usize] {
                        // Fast-path `Int` and `Num` loads directly without going through
                        // `Value::clone`.
                        Value::Int(s, n) => m.stack.push(Value::Int(s, n)),
                        Value::Num(s, n) => m.stack.push(Value::Num(s, n)),
                        Value::Taken => {
                            save!();
                            return stop(TAKEN);
                        }
                        ref v => {
                            let v = v.clone();
                            m.stack.push(v);
                        }
                    },
                    Op::Store(s) => {
                        let (at, top) = (base + s as usize, m.stack.len() - 1);
                        match (&m.stack[top], &m.stack[at]) {
                            (&Value::Int(s, n), Value::Int(..)) => {
                                m.stack[at] = Value::Int(s, n);
                                m.stack.pop();
                            }
                            (&Value::Num(s, n), Value::Num(..)) => {
                                m.stack[at] = Value::Num(s, n);
                                m.stack.pop();
                            }
                            _ => {
                                let v = pop!();
                                m.stack[at] = v;
                            }
                        }
                    }
                    Op::Global(g) => {
                        if !self.layers.empty() {
                            save!();
                            self.private(m, g)?;
                        }
                        let v = self.globals[g as usize].clone();
                        if let Value::Taken = v {
                            save!();
                            return stop(TAKEN);
                        }
                        m.stack.push(v);
                    }
                    Op::Get(p) => {
                        save!();
                        match self.find(m, base, &program.tables.paths[p as usize])? {
                            Some(&Value::Int(s, n)) => m.stack.push(Value::Int(s, n)),
                            Some(&Value::Num(s, n)) => m.stack.push(Value::Num(s, n)),
                            v => {
                                let v = v.cloned().unwrap_or(Value::None);
                                m.stack.push(v);
                            }
                        }
                    }
                    Op::Set(p) => {
                        save!();
                        let v = pop!();
                        self.set(m, base, &program.tables.paths[p as usize], v)?;
                    }
                    Op::Update(p, bin) => {
                        save!();
                        let v = pop!();
                        let path = &program.tables.paths[p as usize];
                        let walk = walk(path, &m.stack[base..])?;
                        let mut made = 0;
                        let place = self.place(m, base, path.root, &walk)?;
                        let old = std::mem::take(place);
                        // Safe to move out of `place` here: any error triggers a full handler
                        // rollback.
                        *place = calculate(bin, old, v, &mut made)?;
                        let len = place.as_list().len();
                        self.items(len)?;
                        self.spend(made / 16)?;
                        self.grow(m, made)?;
                    }
                    Op::Take(p) => {
                        save!();
                        let path = &program.tables.paths[p as usize];
                        let walk = walk(path, &m.stack[base..])?;
                        let place = self.place(m, base, path.root, &walk)?;
                        let v = std::mem::replace(place, Value::Taken);
                        if let Value::Taken = v {
                            return stop(TAKEN);
                        }
                        m.stack.push(v);
                    }
                    Op::Count(p) => {
                        save!();
                        let v = self.get(m, base, &program.tables.paths[p as usize])?;
                        m.stack.push(Value::Int(0, v.as_list().len() as i64));
                    }
                    Op::Field(f) => {
                        save!();
                        let v = pop!();
                        let Value::Record(l) = &v else { return stop("There is nothing here to read.") };
                        m.stack.push(l[f as usize].clone());
                    }
                    Op::Index => {
                        save!();
                        let i = pop!();
                        let v = pop!();
                        m.stack.push(index(&v, &i)?);
                    }
                    Op::ToNum => {
                        let v = pop!();
                        m.stack.push(match v {
                            Value::Int(s, n) => Value::Num(s, n as f64),
                            v => v,
                        });
                    }
                    Op::Join(n) => {
                        save!();
                        let at = m.stack.len() - n as usize;
                        let mut out = String::new();
                        let mut src = 0;
                        for v in &m.stack[at..] {
                            src |= v.src();
                            v.show(&program.types, &mut out);
                            if out.len() > LONGEST {
                                return too_much("A text got too long.");
                            }
                        }
                        if out.len() > LONGEST {
                            return too_much("A text got too long.");
                        }
                        m.stack.truncate(at);
                        self.spend(out.len() / 16)?;
                        let bytes = out.capacity() + 40;
                        m.stack.push(Value::Text(src, Arc::new(out)));
                        self.grow(m, bytes)?;
                    }
                    Op::Not => {
                        let v = pop!();
                        m.stack.push(Value::Bool(v.src(), !v.as_bool()));
                    }
                    Op::Minus => {
                        let v = pop!();
                        m.stack.push(match v {
                            Value::Int(s, n) => Value::Int(s, n.wrapping_neg()),
                            Value::Num(s, n) => Value::Num(s, -n),
                            Value::Duration(s, n) => Value::Duration(s, n.wrapping_neg()),
                            v => v,
                        });
                    }
                    Op::Bin(b) => {
                        if quick(b, &mut m.stack) {
                            m.stack.pop();
                            continue;
                        }
                        let y = pop!();
                        let x = pop!();
                        save!();
                        let mut made = 0;
                        let v = calculate(b, x, y, &mut made)?;
                        if made > 0 {
                            self.items(v.as_list().len())?;
                            self.spend(made / 16)?;
                            self.grow(m, made)?;
                        }
                        m.stack.push(v);
                    }
                    Op::InRange(closed) => {
                        let to = pop!();
                        let from = pop!();
                        let x = pop!();
                        let below = order(&x, &to);
                        let inside = order(&from, &x).is_le() && if closed { below.is_le() } else { below.is_lt() };
                        m.stack.push(Value::Bool(x.src() | from.src() | to.src(), inside));
                    }
                    Op::Jump(to) => pc = to as usize,
                    Op::JumpFalse(to) => {
                        if !m.stack.last().expect("a value").as_bool() {
                            pc = to as usize;
                        }
                        m.stack.pop();
                    }
                    Op::AndFalse(to) => {
                        if m.stack.last().expect("a value").as_bool() {
                            m.stack.pop();
                        } else {
                            pc = to as usize;
                        }
                    }
                    Op::OrTrue(to) => {
                        if m.stack.last().expect("a value").as_bool() {
                            pc = to as usize;
                        } else {
                            m.stack.pop();
                        }
                    }
                    Op::JumpNone(to) => {
                        if m.stack.last().expect("a value").is_none() {
                            m.stack.pop();
                            pc = to as usize;
                        }
                    }
                    Op::JumpSome(to) => {
                        if m.stack.last().expect("a value").is_none() {
                            m.stack.pop();
                        } else {
                            pc = to as usize;
                        }
                    }
                    Op::Call(f) => {
                        save!();
                        if !self.layers.empty() {
                            self.layers.call(program, code.spans[pc - 1], f)?;
                        }
                        if m.frames.len() >= self.limits.depth {
                            return too_much("It called itself without end.");
                        }
                        self.frame(m, f, None);
                        break;
                    }
                    Op::CallValue(_) => {
                        save!();
                        let f = pop!();
                        let Value::Fn(c) = &f else { return stop("There is nothing to call here.") };
                        if m.frames.len() >= self.limits.depth {
                            return too_much("It called itself without end.");
                        }
                        if !self.layers.empty() {
                            self.layers.call(program, code.spans[pc - 1], c.func)?;
                        }
                        self.frame(m, c.func, Some(c));
                        break;
                    }
                    Op::Lib(id, n) => {
                        save!();
                        let at = m.stack.len() - n as usize;
                        let mut args: SmallVec<[Value; 4]> = m.stack.drain(at..).collect();
                        let entry = &known[id as usize];
                        if entry.check && !m.check {
                            return stop("Only a check may use this operation.");
                        }
                        if entry.waits {
                            if m.check
                                && self.nested > 1
                                && let Some(step) = library().entries[id as usize].check
                                && step.name().starts_with("screen.")
                            {
                                let v = crate::checks::observe(self, step, args[0].as_str())?;
                                self.native_result(&v)?;
                                m.stack.push(v);
                                continue;
                            }
                            return Ok(Flow::Wait(id, args));
                        }
                        let src = args.iter().fold(0, |s, v| s | v.src());
                        for arg in &args {
                            self.spend(arg.as_str().len() / 32 + arg.as_list().len() / 16)?;
                        }
                        let mut v = (entry.run)(self, m, &mut args)?;

                        self.native_result(&v)?;
                        if src != 0 {
                            v = if entry.outside { mark_outside(v, src) } else { v.marked(src) };
                        }
                        if entry.gives {
                            m.stack.push(v);
                        }
                    }
                    Op::LibOn(id, n, p) => {
                        save!();
                        let at = m.stack.len() - n as usize;
                        let mut args: SmallVec<[Value; 4]> = m.stack.drain(at..).collect();
                        let entry = &known[id as usize];
                        let path = &program.tables.paths[p as usize];
                        let walk = walk(path, &m.stack[base..])?;
                        let v = if entry.calls_back {
                            // Temporarily swap in `Value::Taken` while running the predicate so
                            // re-entrant reads of the same list fail safely.
                            let mut this = std::mem::replace(self.place(m, base, path.root, &walk)?, Value::Taken);
                            let v = native::remove_all(self, m, &mut this, &args[0]);
                            *self.place(m, base, path.root, &walk)? = this;
                            v?
                        } else {
                            let max = self.limits.items.min(LONGEST);
                            let place = self.place(m, base, path.root, &walk)?;
                            let (v, cost) = (entry.change)(place, &mut args)?;
                            if place.as_list().len() > max {
                                return too_much("The list exceeded its item limit.");
                            }
                            self.spend(cost / 4)?;
                            self.grow(m, cost * size_of::<Value>())?;
                            v
                        };
                        if entry.gives {
                            m.stack.push(v);
                        }
                    }
                    Op::Offer(id, n) => {
                        save!();
                        let at = m.stack.len() - n as usize;
                        let args: Vec<Value> = m.stack.drain(at..).collect();
                        let v = self.offer(m, program, id, args)?;

                        if let Some(v) = v {
                            m.stack.push(v);
                        }
                    }
                    Op::Record(r) => {
                        save!();
                        let kind = &program.types.records[r as usize];
                        let at = m.stack.len() - kind.declared();
                        let mut l = Vec::with_capacity(kind.fields.len());
                        l.extend(m.stack.drain(at..));
                        if kind.shared {
                            l.push(Value::Id(0, Arc::default()));
                            l.push(Value::bool(false));
                        }
                        let bytes = l.len() * size_of::<Value>() + 40;
                        m.stack.push(Value::Record(Arc::new(l)));
                        self.grow(m, bytes)?;
                    }
                    Op::Case(e, c) => {
                        let n = program.types.enums[e as usize].cases[c as usize].1.len();
                        let l: Vec<Value> = m.stack.drain(m.stack.len() - n..).collect();
                        m.stack.push(Value::Case(e, c, (n > 0).then(|| Arc::new(l))));
                    }
                    Op::NotCase(c, to) => {
                        if !matches!(pop!(), Value::Case(_, d, _) if d == c) {
                            pc = to as usize;
                        }
                    }
                    Op::CaseField(s, f) => {
                        let v = match &m.stack[base + s as usize] {
                            Value::Case(_, _, Some(l)) => l[f as usize].clone(),
                            _ => Value::None,
                        };
                        m.stack.push(v);
                    }
                    Op::List(n) => {
                        self.items(n as usize)?;
                        save!();
                        let l: Vec<Value> = m.stack.drain(m.stack.len() - n as usize..).collect();
                        m.stack.push(Value::list(l));
                        self.grow(m, n as usize * size_of::<Value>() + 40)?;
                    }
                    Op::Map(n) => {
                        self.items(n as usize)?;
                        save!();
                        let mut map = Map::with_capacity(n as usize);
                        let mut l = m.stack.drain(m.stack.len() - 2 * n as usize..);
                        while let (Some(k), Some(v)) = (l.next(), l.next()) {
                            map.insert(Key(k), v);
                        }
                        drop(l);
                        m.stack.push(Value::Map(0, Arc::new(map)));
                        self.grow(m, n as usize * 56 + 100)?;
                    }
                    Op::Range(closed) => {
                        save!();
                        let to = pop!();
                        let from = pop!();
                        let end = if closed { to.as_int().saturating_add(1) } else { to.as_int() };
                        let n = end.saturating_sub(from.as_int()).max(0) as usize;
                        self.items(n)?;
                        if n > LONGEST {
                            return too_much("A list got too long.");
                        }
                        self.spend(n)?;
                        self.grow(m, n * size_of::<Value>())?;
                        let src = from.src() | to.src();
                        m.stack.push(Value::list((from.as_int()..end).map(|i| Value::Int(src, i)).collect()));
                    }
                    Op::Closure(f) => {
                        // A native collection operation cannot suspend halfway through
                        // its predicate. Refresh before handing it a screen query.
                        if m.check && self.refresh && self.nested == 1 && program.uses.get(f as usize).is_some_and(|u| u.looks) {
                            m.frames.last_mut().expect("a frame").pc = pc as u32 - 1;
                            return Ok(Flow::Refresh);
                        }
                        if !self.layers.empty() {
                            save!();
                            self.layers.call(program, code.at, f)?;
                        }
                        let n = program.funcs[f as usize].captured.len();
                        self.charge(n * size_of::<Value>() + 48)?;
                        let captured: Vec<Value> = m.stack.drain(m.stack.len() - n..).collect();
                        m.stack.push(Value::Fn(Arc::new(Closure { func: f, captured })));
                    }
                    Op::NextInt(s, to) => {
                        let s = base + s as usize;
                        let (Value::Int(src, i), Value::Int(_, end)) = (&m.stack[s], &m.stack[s + 1]) else {
                            save!();
                            return stop("This isn't a range of whole numbers.");
                        };
                        let (src, i) = (*src, *i);
                        if i < *end {
                            m.stack[s] = Value::Int(src, i + 1);
                            m.stack.push(Value::Int(src, i));
                        } else {
                            pc = to as usize;
                        }
                    }
                    Op::NextItem(s, to) => {
                        let s = base + s as usize;
                        let i = m.stack[s + 1].as_int();
                        match m.stack[s].as_list().get(i as usize) {
                            Some(v) => {
                                let v = v.clone();
                                m.stack[s + 1] = Value::int(i + 1);
                                m.stack.push(v);
                            }
                            None => {
                                m.stack[s] = Value::None;
                                pc = to as usize;
                            }
                        }
                    }
                    Op::NextEntry(s, to) => {
                        let s = base + s as usize;
                        let i = m.stack[s + 1].as_int();
                        let next = match &m.stack[s] {
                            Value::Map(_, l) => l.get_index(i as usize).map(|(k, v)| (k.0.clone(), v.clone())),
                            _ => None,
                        };
                        match next {
                            Some((k, v)) => {
                                m.stack[s + 1] = Value::int(i + 1);
                                m.stack.push(k);
                                m.stack.push(v);
                            }
                            None => {
                                m.stack[s] = Value::None;
                                pc = to as usize;
                            }
                        }
                    }
                    Op::Begin(own) => {
                        if !self.layers.empty() {
                            save!();
                            self.private(m, own)?;
                        }
                        let first = m.stack.pop().expect("its first value");
                        let part = self.build.as_mut().map_or(0, |b| b.part(own));
                        self.parts.begin(own, part, &mut self.globals[own as usize], first);
                        m.stack.push(Value::int(part));
                    }
                    Op::Element(n) => {
                        save!();
                        let used = &program.tables.elements[n as usize];
                        let at = m.stack.len() - used.args.len();
                        let args: Vec<Value> = m.stack.drain(at..).collect();
                        crate::view::open(self, m, n, used, args)?;
                    }
                    Op::Close => {
                        save!();
                        crate::view::close(self)?;
                    }
                    Op::Query(n) => {
                        save!();
                        self.query(program, m, n)?;
                    }
                    Op::Add(kind, because) => {
                        save!();
                        let because = if because { reason(&pop!()) } else { None };
                        let v = pop!();
                        let body = self.thing_body(kind, &v)?;
                        let name = program.types.records[kind as usize].name.clone();
                        let id = self.edit(m, Edit::Add { kind: name, body }, because)?;
                        let Value::Record(mut l) = v else { return stop("There is nothing to add.") };
                        let fields = Arc::make_mut(&mut l);
                        let at = fields.len() - 2;
                        fields[at] = Value::Id(0, Arc::new(id.to_string()));
                        m.stack.push(Value::Record(l));
                    }
                    Op::Change(n) => {
                        save!();
                        let used = &program.tables.changes[n as usize];
                        let because = if used.because { reason(&pop!()) } else { None };
                        let values: Vec<Value> = m.stack.drain(m.stack.len() - used.fields.len()..).collect();
                        let thing = pop!();
                        let kind = &program.types.records[used.kind as usize];
                        let old = thing.as_list().to_vec();
                        let mut fields = Vec::new();
                        for ((f, op), v) in used.fields.iter().zip(values) {
                            let v = match op {
                                Some(op) => calculate(*op, old[*f as usize].clone(), v, &mut 0)?,
                                None => v,
                            };
                            let field = &kind.fields[*f as usize];
                            fields.push((field.name.clone(), self.encode(&v, &field.ty)?));
                        }
                        let id: Arc<str> = old[old.len() - 2].as_str().into();
                        self.edit(m, Edit::Change { kind: kind.name.clone(), id, fields }, because)?;
                    }
                    Op::Delete(kind, because, for_good) => {
                        save!();
                        let because = if because { reason(&pop!()) } else { None };
                        let thing = pop!();
                        let l = thing.as_list();
                        let id: Arc<str> = l[l.len() - 2].as_str().into();
                        let kind = program.types.records[kind as usize].name.clone();
                        if for_good {
                            return stop("Permanent deletion needs confirmation from the host.");
                        } else {
                            self.edit(m, Edit::Delete { kind, id }, because)?;
                        }
                    }
                    Op::Start(f) => {
                        if !self.layers.empty() {
                            save!();
                            self.layers.call(program, code.spans[pc - 1], f)?;
                        }
                        let n = program.funcs[f as usize].params as usize;
                        let args = m.stack.drain(m.stack.len() - n..).collect();
                        save!();
                        if self.starts.len() >= self.limits.jobs {
                            return too_much("Too many tasks are waiting.");
                        }
                        let mut chain = self.origin.clone();
                        chain.extend(m.stack_spans(program));
                        if chain.len() > self.limits.depth {
                            return too_much("Tasks started each other too many times.");
                        }
                        self.starts.push((f, args, chain));
                    }
                    Op::Given(g) => {
                        self.refresh = true;
                        self.globals[g as usize] = pop!();
                        if !m.check {
                            return stop("Only a check can set fixtures.");
                        }
                    }
                    Op::Give(kind) => {
                        self.refresh = true;
                        save!();
                        let v = pop!();
                        let body = self.thing_body(kind, &v)?;
                        if !m.check {
                            return stop("Only a check can seed records.");
                        }
                        self.source(m)?;
                        self.host.give(&program.types.records[kind as usize].name, body).or_else(stop)?;
                    }
                    Op::Expect(say) => {
                        save!();
                        if say {
                            pop!();
                        }
                        let span = code.spans[pc - 1];
                        self.note(format!("expect at bytes {}..{}", span.start, span.end))?;
                        if !pop!().as_bool() {
                            return unmet(code, pc, None);
                        }
                    }
                    Op::ExpectBin(bin, say) => {
                        save!();
                        if say {
                            pop!();
                        }
                        let span = code.spans[pc - 1];
                        self.note(format!("expect at bytes {}..{}", span.start, span.end))?;
                        let b = pop!();
                        let a = pop!();
                        if !calculate(bin, a.clone(), b.clone(), &mut 0)?.as_bool() {
                            return unmet(code, pc, Some((a, b)));
                        }
                    }
                    Op::Return => {
                        let result = if code.gives { m.stack.pop() } else { None };
                        let this = code.gives_back.map(|s| std::mem::take(&mut m.stack[base + s as usize]));
                        m.stack.truncate(base);
                        m.stack.extend(result);
                        m.stack.extend(this);
                        m.frames.pop();
                        break;
                    }
                }
            }
        }
        Ok(Flow::Done)
    }

    // ---- places ----

    fn get(&self, m: &Machine, base: usize, path: &Path) -> Res {
        Ok(self.find(m, base, path)?.cloned().unwrap_or(Value::None))
    }

    /// Resolve a read `Path`, returning `Ok(None)` if a map key is absent.
    #[inline]
    fn find<'a>(&'a self, m: &'a Machine, base: usize, path: &Path) -> Res<Option<&'a Value>> {
        let mut v = match path.root {
            PathRoot::Local(s) => &m.stack[base + s as usize],
            PathRoot::Global(g) => {
                self.private(m, g)?;
                &self.globals[g as usize]
            }
        };
        for step in &path.steps {
            if let Value::Taken = v {
                return stop(TAKEN);
            }
            v = match (step, v) {
                (PathStep::Field(f), Value::Record(l)) => &l[*f as usize],
                (PathStep::Index(s), Value::List(_, l)) => item(l, &m.stack[base + *s as usize])?,
                (PathStep::Key(s), Value::Map(_, l)) => match l.get(&Key(m.stack[base + *s as usize].clone())) {
                    Some(v) => v,
                    None => return Ok(None),
                },
                _ => return stop("There is nothing here to read."),
            };
        }
        if let Value::Taken = v { stop(TAKEN) } else { Ok(Some(v)) }
    }

    fn set(&mut self, m: &mut Machine, base: usize, path: &Path, v: Value) -> Res<()> {
        if let Some((PathStep::Key(s), before)) = path.steps.split_last() {
            // Assigning to a map key inserts the entry if it does not already exist.
            let key = Key(m.stack[base + *s as usize].clone());
            let walk = walk_steps(before, &m.stack[base..])?;
            let limit = self.limits.items.min(LONGEST);
            let place = self.place(m, base, path.root, &walk)?;
            let Value::Map(_, map) = place else { return stop("There is no map here.") };
            if map.len() >= limit && !map.contains_key(&key) {
                return too_much("A map got too long.");
            }
            Arc::make_mut(map).insert(key, v);
            return self.grow(m, 56);
        }
        let walk = walk(path, &m.stack[base..])?;
        *self.place(m, base, path.root, &walk)? = v;
        Ok(())
    }

    fn place<'a>(&'a mut self, m: &'a mut Machine, base: usize, root: PathRoot, walk: &[Walk]) -> Res<&'a mut Value> {
        let mut v = match root {
            PathRoot::Local(s) => &mut m.stack[base + s as usize],
            PathRoot::Global(g) => {
                self.private(m, g)?;
                &mut self.globals[g as usize]
            }
        };
        for step in walk {
            if let Value::Taken = v {
                return stop(TAKEN);
            }
            v = match (step, v) {
                (Walk::Field(f), Value::Record(l)) => &mut Arc::make_mut(l)[*f as usize],
                (Walk::Item(i), Value::List(_, l)) => {
                    if *i < 0 || *i as usize >= l.len() {
                        return no_item(*i, l.len());
                    }
                    &mut Arc::make_mut(l)[*i as usize]
                }
                (Walk::Key(k), Value::Map(_, l)) => match Arc::make_mut(l).get_mut(k) {
                    Some(v) => v,
                    None => return stop("There is no such entry in the map to change."),
                },
                _ => return stop("There is nothing here to change."),
            };
        }
        Ok(v)
    }

    fn edit(&mut self, m: &Machine, edit: Edit, reason: Option<String>) -> Res<String> {
        self.may_write()?;
        self.source(m)?;
        let by = Cause { lines: self.lines(m), reason, ..self.cause.clone() };
        self.host.edit(edit, &by).or_else(stop)
    }

    pub fn lines(&self, m: &Machine) -> Vec<Arc<str>> {
        m.frames
            .iter()
            .rev()
            .find_map(|f| {
                let lines = self.program.lines_of(f.func);
                (!lines.is_empty()).then_some(lines)
            })
            .unwrap_or_default()
    }
    fn query(&mut self, program: &Program, m: &mut Machine, n: u32) -> Res<()> {
        let used = &program.tables.queries[n as usize];
        let kind = &program.types.records[used.kind as usize];
        let test = if used.test { m.stack.pop() } else { None };
        let filters: Vec<Value> = m.stack.drain(m.stack.len() - used.filters.len()..).collect();
        let ends = match used.what {
            QueryWhat::Between => 2,
            QueryWhat::Get | QueryWhat::Whole => 1,
            _ => 0,
        };
        let args: Vec<Value> = m.stack.drain(m.stack.len() - ends..).collect();
        let mut query = Query { kind: kind.name.clone(), get: None, between: None, filters: Vec::new() };
        match used.what {
            QueryWhat::Between => query.between = Some((args[0].as_int(), args[1].as_int())),
            QueryWhat::Get => query.get = Some(args[0].as_str().to_string()),
            // Strip any `@<occurrence>` suffix on a recurring item ID to fetch the base
            // record.
            QueryWhat::Whole => query.get = args[0].as_str().split('@').next().map(str::to_string),
            _ => {}
        }
        for ((f, op), v) in used.filters.iter().zip(&filters) {
            let field = &kind.fields[*f as usize];
            query.filters.push((field.name.clone(), *op, self.encode(v, &field.ty)?));
        }

        self.source(m)?;
        let things = self.host.query(&query).or_else(stop)?;
        self.items(things.len())?;
        self.spend(things.len() * 20)?;
        self.charge(things.len() * size_of::<Value>())?;
        let mut out = Vec::with_capacity(things.len());
        for t in &things {
            if t.id.len() > LONGEST {
                return too_much("The record ID is too long.");
            }
            self.charge(t.id.len())?;
            out.push(self.thing(used.kind, t)?);
        }
        let found = Value::List(self.sources.of_kind(used.kind), Arc::new(out));
        let found = match test {
            Some(t) => {
                let from = m.stack.len();
                for v in found.as_list() {
                    if self.call(m, &t, [v.clone()])?.as_bool() {
                        m.stack.push(v.clone());
                    }
                }
                Value::List(found.src(), Arc::new(m.stack.drain(from..).collect()))
            }
            None => found,
        };
        m.stack.push(match used.what {
            QueryWhat::List | QueryWhat::Between => found,
            QueryWhat::First | QueryWhat::Get | QueryWhat::Whole => found.as_list().first().cloned().unwrap_or_default(),
            QueryWhat::Count => Value::Int(found.src(), found.as_list().len() as i64),
        });
        Ok(())
    }

    fn offer(&mut self, m: &Machine, program: &Program, id: u16, args: Vec<Value>) -> Res<Option<Value>> {
        let (app, offer) = &program.from_others[id as usize];
        self.source(m)?;
        let args: Vec<_> = args.iter().zip(&offer.params).map(|(v, (_, ty))| self.encode(v, ty)).collect::<Res<_>>()?;
        if offer.acts {
            self.may_write()?;
            let cause = Cause { lines: self.lines(m), ..self.cause.clone() };
            if let Some(rec) = &mut self.record {
                rec.offers.push(format!("{app}.{}", offer.name));
            }
            self.host.offer(app, &offer.name, &args, &cause).or_else(stop)?;
            return Ok(None);
        }
        let answer = self.host.ask(app, &offer.name, &args).or_else(stop)?;
        // The caller sees an optional result even when the provider
        // declares a required return type. Null means no result is available.
        if answer.is_null() {
            return Ok(Some(Value::None));
        }
        let src = self.sources.named(&format!("app {app}.{}", offer.name));
        Ok(Some(self.decode(&answer, &offer.result, src)?))
    }
}

pub const TAKEN: &str = "The action read a value while changing it.";

fn reason(v: &Value) -> Option<String> {
    let text = v.as_str().trim();
    (!text.is_empty() && v.src() == 0).then(|| text.to_owned())
}

pub(crate) fn mark_outside(v: Value, src: Src) -> Value {
    match v {
        Value::List(s, l) => Value::List(s | src, l),
        Value::Map(s, m) => Value::Map(s | src, m),
        Value::Int(s, v) => Value::Int(s | src, v),
        Value::Num(s, v) => Value::Num(s | src, v),
        Value::Bool(s, v) => Value::Bool(s | src, v),
        Value::Text(s, v) => Value::Text(s | src, v),
        v => v,
    }
}

fn unmet(code: &otalk_lang::emit::Code, pc: usize, sides: Option<(Value, Value)>) -> Res<Flow> {
    fn scalar(v: &Value) -> String {
        match v {
            Value::Bool(..) | Value::Int(..) | Value::Num(..) | Value::Duration(..) | Value::Date(..) | Value::Time(..) | Value::None => format!("{v:?}"),
            Value::Text(_, s) => format!("text of {} characters", s.chars().count()),
            Value::List(_, l) if l.len() == 1 => "a list of 1 item".into(),
            Value::List(_, l) => format!("a list of {} items", l.len()),
            _ => "a private value".into(),
        }
    }
    let mut say = match &sides {
        Some((a, b)) => format!("The comparison was false. The left side was {} and the right side was {}.", scalar(a), scalar(b)),
        None => "The assertion was false.".into(),
    };
    // An order check can fail with two lists of the same length. Point
    // to the first differing index without echoing the text of either
    // item. Bound the work even when a check compares a long record set.
    if let Some((Value::List(_, left), Value::List(_, right))) = sides {
        for (i, (a, b)) in left.iter().zip(right.iter()).take(64).enumerate() {
            let (Value::Text(_, a), Value::Text(_, b)) = (a, b) else { break };
            if a.len() > 256 || b.len() > 256 {
                break;
            }
            if a != b {
                say.push_str(&format!(" The lists first differ at index {i}."));
                break;
            }
        }
    }
    let at = code.spans[pc - 1];
    Err(Stop { say, at, func: code.name.clone(), expected: true, limit: false })
}
enum Walk {
    Field(u16),
    Item(i64),
    Key(Key),
}

fn walk(path: &Path, locals: &[Value]) -> Res<SmallVec<[Walk; 4]>> {
    walk_steps(&path.steps, locals)
}

fn walk_steps(steps: &[PathStep], locals: &[Value]) -> Res<SmallVec<[Walk; 4]>> {
    let mut out = SmallVec::new();
    for s in steps {
        out.push(match s {
            PathStep::Field(f) => Walk::Field(*f),
            PathStep::Index(s) => Walk::Item(locals[*s as usize].as_int()),
            PathStep::Key(s) => Walk::Key(Key(locals[*s as usize].clone())),
        });
    }
    Ok(out)
}

fn no_item<T>(i: i64, count: usize) -> Res<T> {
    let has = match count {
        0 => "the list is empty".to_string(),
        1 => "the list has only item 0".to_string(),
        n => format!("the list has items 0 to {}", n - 1),
    };
    stop(format!("It asked for item {i}, but {has}."))
}

fn item<'a>(l: &'a [Value], i: &Value) -> Res<&'a Value> {
    let i = i.as_int();
    match usize::try_from(i).ok().and_then(|i| l.get(i)) {
        Some(v) => Ok(v),
        None => no_item(i, l.len()),
    }
}

fn index(v: &Value, i: &Value) -> Res {
    use crate::value::Json;
    match v {
        Value::List(_, l) => Ok(item(l, i)?.clone()),
        Value::Map(_, l) => Ok(l.get(&Key(i.clone())).cloned().unwrap_or_default()),
        Value::Json(src, j) => {
            let part = match (&**j, i) {
                (Json::Map(m), Value::Text(_, k)) => m.get(k.as_str()).cloned(),
                (Json::List(l), i) => usize::try_from(i.as_int()).ok().and_then(|i| l.get(i)).cloned(),
                _ => None,
            };
            Ok(Value::Json(*src, part.unwrap_or_else(|| Arc::new(Json::Null))))
        }
        _ => stop("There is nothing here to index."),
    }
}

const TOO_LARGE: &str = "A number got too large.";

/// Fast path for binary operations on two `Int` or two `Num` values on top of `stack`. Writes the
/// result into the first slot and returns `true`, or `false` to fall back to `calculate`.
#[inline(always)]
fn quick(op: Bin, stack: &mut [Value]) -> bool {
    let [.., x, y] = stack else { return false };
    match (&mut *x, &*y) {
        (Value::Int(s, a), &Value::Int(t, b)) => {
            let src = *s | t;
            let sum = match op {
                Bin::AddI => a.checked_add(b),
                Bin::SubI => a.checked_sub(b),
                Bin::MulI => a.checked_mul(b),
                Bin::DivI if b > 0 => Some(a.div_euclid(b)),
                Bin::RemI if b > 0 => Some(a.rem_euclid(b)),
                _ => {
                    let is = match op {
                        Bin::LtI => *a < b,
                        Bin::LeI => *a <= b,
                        Bin::GtI => *a > b,
                        Bin::GeI => *a >= b,
                        Bin::Eq => *a == b,
                        Bin::Ne => *a != b,
                        _ => return false,
                    };
                    *x = Value::Bool(src, is);
                    return true;
                }
            };
            let Some(sum) = sum else { return false };
            (*s, *a) = (src, sum);
            true
        }
        (Value::Num(s, a), &Value::Num(t, b)) => {
            let src = *s | t;
            let sum = match op {
                Bin::AddN => *a + b,
                Bin::SubN => *a - b,
                Bin::MulN => *a * b,
                Bin::DivN => *a / b,
                _ => {
                    let is = match op {
                        Bin::LtN => *a < b,
                        Bin::LeN => *a <= b,
                        Bin::GtN => *a > b,
                        Bin::GeN => *a >= b,
                        _ => return false,
                    };
                    *x = Value::Bool(src, is);
                    return true;
                }
            };
            (*s, *a) = (src, sum);
            true
        }
        _ => false,
    }
}

pub fn calculate(op: Bin, x: Value, y: Value, made: &mut usize) -> Res {
    use Value as V;
    let src = x.src() | y.src();
    let int = |v: Option<i64>| v.map_or_else(|| stop(TOO_LARGE), |v| Ok(V::Int(src, v)));
    let compare = |f: fn(std::cmp::Ordering) -> bool| {
        // IEEE NaN comparisons are always false.
        if x.as_num().is_nan() || y.as_num().is_nan() {
            return V::Bool(src, false);
        }
        V::Bool(src, f(order(&x, &y)))
    };
    let (a, b) = (&x, &y);
    Ok(match op {
        Bin::Eq => V::Bool(src, a == b),
        Bin::Ne => V::Bool(src, a != b),
        Bin::LtI => V::Bool(src, a.as_int() < b.as_int()),
        Bin::LeI => V::Bool(src, a.as_int() <= b.as_int()),
        Bin::GtI => V::Bool(src, a.as_int() > b.as_int()),
        Bin::GeI => V::Bool(src, a.as_int() >= b.as_int()),
        Bin::LtN => V::Bool(src, a.as_num() < b.as_num()),
        Bin::LeN => V::Bool(src, a.as_num() <= b.as_num()),
        Bin::GtN => V::Bool(src, a.as_num() > b.as_num()),
        Bin::GeN => V::Bool(src, a.as_num() >= b.as_num()),
        Bin::Lt => compare(|o| o.is_lt()),
        Bin::Le => compare(|o| o.is_le()),
        Bin::Gt => compare(|o| o.is_gt()),
        Bin::Ge => compare(|o| o.is_ge()),
        Bin::AddI => int(a.as_int().checked_add(b.as_int()))?,
        Bin::SubI => int(a.as_int().checked_sub(b.as_int()))?,
        Bin::MulI => int(a.as_int().checked_mul(b.as_int()))?,
        Bin::DivI | Bin::RemI if b.as_int() == 0 => return stop("The app tried to divide by zero."),
        // Use Euclidean division so negative values divide consistently with positive ones.
        Bin::DivI => int(a.as_int().checked_div_euclid(b.as_int()))?,
        Bin::RemI => int(a.as_int().checked_rem_euclid(b.as_int()))?,
        Bin::AddN => V::Num(src, a.as_num() + b.as_num()),
        Bin::SubN => V::Num(src, a.as_num() - b.as_num()),
        Bin::MulN => V::Num(src, a.as_num() * b.as_num()),
        Bin::DivN => V::Num(src, a.as_num() / b.as_num()),
        Bin::RemN => V::Num(src, a.as_num().rem_euclid(b.as_num())),
        Bin::In => V::Bool(
            src,
            match b {
                V::List(_, l) => l.contains(a),
                V::Map(_, l) => l.contains_key(&Key(a.clone())),
                V::Text(_, t) => t.contains(a.as_str()),
                _ => false,
            },
        ),
        Bin::Add | Bin::Sub | Bin::Mul | Bin::Div | Bin::Rem => return mixed(op, x, y, src, made),
    })
}

/// Handle polymorphic binary ops on strings, lists, times, dates, durations, and mixed numeric
/// types.
fn mixed(op: Bin, x: Value, y: Value, src: Src, made: &mut usize) -> Res {
    use Value as V;
    let day = |ms: i64| (ms as f64 / crate::time::DAY as f64).floor() as i64;
    let date = |d: i64| V::Date(src, d.clamp(-700_000, 2_900_000) as i32);
    Ok(match (op, x, y) {
        (Bin::Add, V::Text(_, mut a), V::Text(_, b)) => {
            if a.len() + b.len() > LONGEST {
                return too_much("A text got too long.");
            }
            *made += b.len() + 40;
            if Arc::get_mut(&mut a).is_none() {
                *made += a.len();
            }
            Arc::make_mut(&mut a).push_str(&b);
            V::Text(src, a)
        }
        (Bin::Add, V::List(_, mut a), V::List(_, b)) => {
            if a.len() + b.len() > LONGEST {
                return too_much("A list got too long.");
            }
            *made += (b.len() + if Arc::get_mut(&mut a).is_none() { a.len() } else { 0 }) * size_of::<Value>() + 40;
            Arc::make_mut(&mut a).extend(b.iter().cloned());
            V::List(src, a)
        }
        (Bin::Add, V::Time(_, a), V::Duration(_, b)) | (Bin::Add, V::Duration(_, a), V::Time(_, b)) => V::Time(src, a.saturating_add(b)),
        (Bin::Sub, V::Time(_, a), V::Duration(_, b)) => V::Time(src, a.saturating_sub(b)),
        (Bin::Sub, V::Time(_, a), V::Time(_, b)) => V::Duration(src, a.saturating_sub(b)),
        (Bin::Sub, V::Date(_, a), V::Date(_, b)) => V::Duration(src, (a as i64 - b as i64) * crate::time::DAY),
        (Bin::Add, V::Date(_, a), V::Duration(_, b)) => date(a as i64 + day(b)),
        (Bin::Sub, V::Date(_, a), V::Duration(_, b)) => date(a as i64 - day(b)),
        (Bin::Add, V::Duration(_, a), V::Duration(_, b)) => V::Duration(src, a.saturating_add(b)),
        (Bin::Sub, V::Duration(_, a), V::Duration(_, b)) => V::Duration(src, a.saturating_sub(b)),
        (Bin::Rem, V::Duration(_, a), V::Duration(_, b)) if b != 0 => V::Duration(src, a.checked_rem_euclid(b).unwrap_or_default()),
        (Bin::Div, V::Duration(_, a), V::Duration(_, b)) => V::Num(src, a as f64 / b as f64),
        (Bin::Mul, V::Duration(_, a), b) | (Bin::Mul, b, V::Duration(_, a)) => V::Duration(src, (a as f64 * b.as_num()).round() as i64),
        (Bin::Div, V::Duration(_, a), b) => V::Duration(src, (a as f64 / b.as_num()).round() as i64),
        (op, a, b) => {
            let (a, b) = (a.as_num(), b.as_num());
            V::Num(
                src,
                match op {
                    Bin::Add => a + b,
                    Bin::Sub => a - b,
                    Bin::Mul => a * b,
                    Bin::Div => a / b,
                    _ => a.rem_euclid(b),
                },
            )
        }
    })
}
