//! Check source locations and operation signatures against the parent's
//! compiled program. Only the parent owns the host, file adapters and caller.

use std::{
    collections::HashMap,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
};

use otalk_lang::{Program, Span, emit::Op, library::library};
use otalk_runtime::{Cause, DesktopRequest, Files, Host};

use crate::wire::{Reply, Request, Response};

pub struct Broker {
    pub host: Box<dyn Host>,
    pub startup: otalk_runtime::WindowStart,
    pub reads: otalk_runtime::WindowReads,
    pub files: Option<Box<dyn Files>>,
    pub program: Arc<Program>,
    sites: HashMap<Span, Vec<Op>>,
    active: Option<(u64, u64)>,
    source: Option<Span>,
    files_requested: Vec<String>,
    permitted: Vec<String>,
    pub checking: bool,
}

const DENIED: &str = "The worker requested an operation outside its program.";

fn desktop_task(key: &str) -> bool {
    matches!(key, "browse_folder" | "folder_usage" | "file_action" | "activity_snapshot" | "capture_screen")
}

impl Broker {
    pub fn new(host: Box<dyn Host>, program: Arc<Program>) -> Self {
        let mut sites: HashMap<_, Vec<_>> = HashMap::new();
        for f in &program.funcs {
            for (&span, op) in f.spans.iter().zip(&f.ops) {
                if span.start < span.end {
                    sites.entry(span).or_default().push(*op);
                }
            }
        }
        for g in &program.globals {
            sites.entry(g.at).or_default();
        }
        Self::with_sites(host, program, sites)
    }

    fn with_sites(host: Box<dyn Host>, program: Arc<Program>, sites: HashMap<Span, Vec<Op>>) -> Self {
        let reads = otalk_runtime::WindowReads::new(&program, &host.origins());
        Self { host, startup: Default::default(), reads, files: None, program, sites, active: None, source: None, files_requested: vec![], permitted: vec![], checking: false }
    }

    /// The retiring check and its successor run the same program. Only
    /// the instruction table belongs to that program. The new host
    /// supplies its own reads, permissions and transaction state.
    pub(super) fn next_check(&mut self, host: Box<dyn Host>) -> Self {
        Self::with_sites(host, self.program.clone(), std::mem::take(&mut self.sites))
    }

    pub fn idle(&self) -> bool {
        self.active.is_none() && self.awaiting_desktop().is_none()
    }

    fn awaiting_desktop(&self) -> Option<&str> {
        self.permitted.last().map(String::as_str).filter(|key| desktop_task(key))
    }

    pub fn abort(&mut self) {
        if self.active.take().is_some() {
            self.startup.rollback_turn(self.host.as_mut());
        } else {
            self.startup.abort(self.host.as_mut());
        }
        self.source = None;
        self.files_requested.clear();
        self.permitted.clear();
    }

    fn origin(&mut self, stack: &[Span]) -> Reply {
        if stack.is_empty() || stack.len() > 128 || stack.iter().any(|s| !self.sites.contains_key(s) || (!self.checking && s.end as usize > self.program.ends)) {
            return Err(DENIED.into());
        }
        self.source = None;
        self.host.source(stack)?;
        self.source = stack.last().copied();
        let ops = &self.sites[&self.source.expect("checked source")];
        for op in ops {
            if let Op::Lib(id, _) = op {
                let key = &library().entries[*id as usize].key;
                let desktop = desktop_task(key);
                if desktop && (self.checking || self.host.isolated() || self.startup.pending()) {
                    return Err(DENIED.into());
                }
                if !self.checking && (desktop || matches!(key.as_str(), "choose_files" | "choose_place" | "read_text" | "save_text")) {
                    if !self.files_requested.is_empty() {
                        self.files_requested.clear();
                        return Err("Only one file request can run in a turn.".into());
                    }
                    self.files_requested.push(key.clone());
                }
            }
        }
        Ok(Response::Ok)
    }

    fn files(&mut self, key: &str) -> Result<&mut Box<dyn Files>, String> {
        if self.checking || self.startup.pending() || self.active.is_some() {
            return Err(DENIED.into());
        }
        let Some(i) = self.permitted.iter().position(|v| v == key) else { return Err(DENIED.into()) };
        self.permitted.remove(i);
        self.files.as_mut().ok_or_else(|| "File access is unavailable.".to_owned())
    }

    fn cause(&self, mut cause: Cause) -> Result<Cause, String> {
        let Some((child, parent)) = self.active else { return Err(DENIED.into()) };
        if cause.action != child || cause.lines.len() > 1024 || cause.reason.as_ref().is_some_and(|s| s.len() > 4096) {
            return Err(DENIED.into());
        }
        cause.action = parent;
        Ok(cause)
    }

    pub fn route(&mut self, request: Request) -> Reply {
        use Request::*;
        // A desktop task suspends at its call site. Only its immediate
        // request can consume the permission earned by the committed turn.
        if let Some(key) = self.awaiting_desktop()
            && !matches!(&request, Desktop(op) if op.key() == key)
        {
            self.permitted.pop();
            return Err(DENIED.into());
        }
        match request {
            Clock(millis) if self.host.isolated() => {
                self.host.clock(millis);
                return Ok(Response::Ok);
            }
            Begin(child) if self.idle() => {
                static NEXT: AtomicU64 = AtomicU64::new(1);
                let parent = self.startup.begin(self.host.as_mut(), NEXT.fetch_add(1, Ordering::Relaxed))?;
                self.active = Some((child, parent));
                self.source = None;
                return Ok(Response::Ok);
            }
            Select => return self.files("choose_files")?.choose_files().map(Response::Selection),
            Choose(name) => return self.files("choose_place")?.choose_place(&name).map(Response::Optional),
            Read(token) => return self.files("read_text")?.read_text(&token).map(Response::Optional),
            Save(text, token) => return self.files("save_text")?.save_text(&text, &token).map(Response::Optional),
            Desktop(request) if !self.host.isolated() => {
                let files = self.files(request.key())?;
                request.validate()?;
                let text = files.desktop(request)?;
                if text.len() > DesktopRequest::MAX_REPLY_BYTES {
                    return Err("The desktop reply exceeds the text limit.".into());
                }
                return Ok(Response::Text(text));
            }
            _ if self.idle() => return Err(DENIED.into()),
            Commit => {
                let (_, action) = self.active.ok_or(DENIED)?;
                self.startup.end_turn(self.host.as_mut(), action)?;
                self.source = None;
                self.active = None;
                self.permitted.append(&mut self.files_requested);
                return Ok(Response::Ok);
            }
            Rollback => {
                self.startup.rollback_turn(self.host.as_mut());
                self.active = None;
                self.files_requested.clear();
                self.source = None;
                return Ok(Response::Ok);
            }
            Source(stack) => return self.origin(&stack),
            _ => {}
        }
        let Some(at) = self.source.take() else { return Err(DENIED.into()) };
        let ops = &self.sites[&at];
        let p = &self.program;
        let kind = |i: u16| p.types.records[i as usize].name.as_ref();
        let keep = |name: &str, shape: &str, read: bool| {
            p.keeps.iter().any(|k| {
                let g = &p.globals[k.global as usize];
                g.at == at && g.name.as_ref() == name && (p.types.shape(&g.ty) == shape || (read && k.convert.as_ref().is_some_and(|(ty, _)| p.types.shape(ty) == shape)))
            })
        };
        let offer = |app: &str, name: &str, n: usize, acts: bool| {
            ops.iter().any(|op| {
                let Op::Offer(id, args) = op else { return false };
                let (owner, o) = &p.from_others[*id as usize];
                owner.as_ref() == app && o.name.as_ref() == name && o.acts == acts && *args as usize == n
            })
        };
        match request {
            Query(q)
                if ops.iter().any(|op| {
                    let Op::Query(i) = op else { return false };
                    let query = &p.tables.queries[*i as usize];
                    let rec = &p.types.records[query.kind as usize];
                    rec.name == q.kind
                        && query.filters.len() == q.filters.len()
                        && query.filters.iter().zip(&q.filters).all(|((index, cmp), (name, op, _))| rec.fields[*index as usize].name == *name && cmp == op)
                }) =>
            {
                self.host.query(&q).map(Response::Records)
            }
            Edit(e, c)
                if ops.iter().any(|op| match (op, &e) {
                    (Op::Add(i, _), otalk_runtime::Edit::Add { kind: k, body }) => {
                        let r = &p.types.records[*i as usize];
                        kind(*i) == k.as_ref() && body.as_object().is_some_and(|o| o.len() == r.declared() && r.fields[..r.declared()].iter().all(|f| o.contains_key(f.name.as_ref())))
                    }
                    (Op::Change(i), otalk_runtime::Edit::Change { kind: k, fields, .. }) => {
                        let change = &p.tables.changes[*i as usize];
                        let rec = &p.types.records[change.kind as usize];
                        kind(change.kind) == k.as_ref()
                            && fields.len() == change.fields.len()
                            && fields.iter().zip(&change.fields).all(|((name, _), (field, _))| rec.fields[*field as usize].name == *name)
                    }
                    (Op::Delete(i, _, false), otalk_runtime::Edit::Delete { kind: k, .. }) => kind(*i) == k.as_ref(),
                    _ => false,
                }) =>
            {
                let by = self.cause(c)?;
                self.host.edit(e, &by).map(Response::Text)
            }
            Effect(e, c)
                if ops.iter().any(|op| {
                    let Op::Lib(i, _) = op else { return false };
                    matches!((&e, library().entries[*i as usize].key.as_str()), (otalk_runtime::Effect::Copy(_), "copy" | "clipboard.put") | (otalk_runtime::Effect::Notice(_), "notify"))
                }) =>
            {
                let by = self.cause(c)?;
                self.host.effect(e, &by).map(|_| Response::Ok)
            }
            Kept(name, shape) if keep(&name, &shape, true) => self.host.kept(&name, &shape).map(Response::Saved),
            Keep(name, shape, j) if keep(&name, &shape, false) => self.host.keep(&name, &shape, j).map(|_| Response::Ok),
            Ask(app, name, args) if offer(&app, &name, args.len(), false) => self.host.ask(&app, &name, &args).map(Response::Json),
            Offer(app, name, args, c) if offer(&app, &name, args.len(), true) => {
                let by = self.cause(c)?;
                self.host.offer(&app, &name, &args, &by).map(|_| Response::Ok)
            }
            Give(name, j) if self.checking && self.host.isolated() && ops.iter().any(|op| matches!(op,Op::Give(i) if kind(*i)==name)) => self.host.give(&name, j).map(|_| Response::Ok),
            _ => Err(DENIED.into()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use otalk_lang::Inputs;
    use otalk_runtime::{Effect, Query};
    use std::sync::Mutex;

    struct Guard(Arc<Mutex<usize>>);
    impl Host for Guard {
        fn effect(&mut self, _: Effect, _: &Cause) -> Result<(), String> {
            panic!("An undeclared effect reached the host.")
        }
        fn rollback(&mut self) {
            *self.0.lock().unwrap() += 1;
        }
    }

    struct Desktop(Arc<Mutex<Vec<DesktopRequest>>>);
    impl Files for Desktop {
        fn choose_files(&mut self) -> Result<Vec<String>, String> {
            unreachable!()
        }
        fn choose_place(&mut self, _: &str) -> Result<Option<String>, String> {
            unreachable!()
        }
        fn read_text(&mut self, _: &str) -> Result<Option<String>, String> {
            unreachable!()
        }
        fn save_text(&mut self, _: &str, _: &str) -> Result<Option<String>, String> {
            unreachable!()
        }
        fn desktop(&mut self, request: DesktopRequest) -> Result<String, String> {
            self.0.lock().unwrap().push(request);
            Ok("{}".into())
        }
    }

    #[test]
    fn desktop_permission_is_bound_to_the_committed_operation_and_consumed_once() {
        let app = r#"app Browser {
            state body = ""
            task listFolder() { body = browse_folder("") }
            task measure() { body = folder_usage("") }
            on open { start listFolder() }
            view { Text(body) }
        }"#;
        let p = Arc::new(otalk_lang::compile(Inputs { app, ..Default::default() }).unwrap());
        let mut broker = Broker::new(Box::new(Guard(Arc::default())), p);
        let calls = Arc::new(Mutex::new(Vec::new()));
        broker.files = Some(Box::new(Desktop(calls.clone())));
        let site = broker.sites.iter().find(|(_, ops)| ops.iter().any(|op| matches!(op, Op::Lib(id, _) if library().entries[*id as usize].key == "browse_folder"))).map(|(&span, _)| span).unwrap();
        let browse = || Request::Desktop(DesktopRequest::Browse("token".into()));
        let begin = |b: &mut Broker| {
            assert!(b.route(Request::Begin(1)).is_ok());
            assert!(b.route(Request::Source(vec![site])).is_ok());
        };
        assert!(broker.route(browse()).is_err());
        begin(&mut broker);
        assert!(broker.route(browse()).is_err());
        assert!(broker.route(Request::Rollback).is_ok());
        assert!(broker.route(browse()).is_err());
        for wrong in [Request::Desktop(DesktopRequest::Usage("token".into())), Request::Desktop(DesktopRequest::Browse("x".repeat(4097))), Request::Read("token".into()), Request::Begin(2)] {
            begin(&mut broker);
            assert!(broker.route(Request::Commit).is_ok());
            assert!(!broker.idle());
            assert!(broker.route(wrong).is_err());
            assert!(broker.route(browse()).is_err());
            assert!(broker.idle());
        }
        broker.checking = true;
        assert!(broker.route(Request::Begin(3)).is_ok());
        assert!(broker.route(Request::Source(vec![site])).is_err());
        broker.abort();
        broker.checking = false;
        assert!(calls.lock().unwrap().is_empty());
        begin(&mut broker);
        assert!(broker.route(Request::Commit).is_ok());
        assert!(matches!(broker.route(browse()), Ok(Response::Text(s)) if s == "{}"));
        assert!(broker.route(browse()).is_err());
        assert_eq!(*calls.lock().unwrap(), [DesktopRequest::Browse("token".into())]);
    }

    #[test]
    fn a_fresh_check_keeps_the_program_sites_and_drops_the_previous_permissions() {
        let app = r#"app Counter { state n = 0
            view { Text("{n}") }
        }"#;
        let program = Arc::new(otalk_lang::compile(Inputs { app, ..Default::default() }).unwrap());
        let host = || Box::new(Guard(Arc::default()));
        let mut broker = Broker::new(host(), program.clone());
        let (&span, ops) = broker.sites.iter().find(|(_, ops)| !ops.is_empty()).unwrap();
        let original = ops.as_ptr();
        broker.checking = true;
        broker.permitted.push("read_text".into());
        broker.files_requested.push("save_text".into());
        broker.source = Some(span);

        let mut next = broker.next_check(host());
        assert!(Arc::ptr_eq(&next.program, &program));
        assert!(next.idle() && !next.checking && next.source.is_none());
        assert!(next.files_requested.is_empty() && next.permitted.is_empty());
        assert!(next.route(Request::Begin(1)).is_ok());
        assert!(next.route(Request::Source(vec![span])).is_ok());
        next.abort();
        assert_eq!(next.sites[&span].as_ptr(), original);
    }

    #[test]
    fn broker_requires_an_open_transaction_and_a_matching_operation() {
        let source = r#"app Counter { state n=0
            view {Text("{n}")}
        }"#;
        let p = otalk_lang::compile(Inputs { app: source, ..Default::default() }).unwrap();
        let at = p.globals[0].at;
        let ledger = Arc::new(Mutex::new(0));
        let mut broker = Broker::new(Box::new(Guard(ledger.clone())), Arc::new(p));
        assert!(broker.route(Request::Source(vec![at])).is_err());
        assert!(broker.route(Request::Begin(1)).is_ok());
        assert!(broker.route(Request::Source(vec![Span::new(0, usize::MAX)])).is_err());
        assert!(broker.route(Request::Source(vec![at])).is_ok());
        let effect = Request::Effect(Effect::Copy("copy".into()), Cause { action: 1, ..Cause::default() });
        assert!(broker.route(effect).is_err());
        let query = Query { kind: "Entry".into(), get: None, between: None, filters: vec![] };
        assert!(broker.route(Request::Query(query)).is_err());
        broker.abort();
        assert_eq!(*ledger.lock().unwrap(), 1);
        assert!(broker.idle());
        assert!(broker.route(Request::Commit).is_err());
    }
}
