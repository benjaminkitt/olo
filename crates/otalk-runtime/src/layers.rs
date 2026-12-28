//! A helper inherits its caller's layer. Assign ownership from the spans
//! recorded by the package composer, never from comments in a source file.

use otalk_lang::{Program, Span, check::GlobalKind};

use crate::vm::{Res, Stop, stop};

#[derive(Default)]
pub struct Layers {
    regions: Vec<(Span, String)>,
    pub reads: crate::WindowReads,
}

impl Layers {
    pub fn new(mut regions: Vec<(Span, String)>, program: &Program) -> Res<Self> {
        regions.sort_by_key(|(s, _)| s.start);
        let mut end = 0;
        for (span, name) in &regions {
            if span.start < end || span.start >= span.end || name.is_empty() || program.source.get(span.start as usize..span.end as usize).is_none() {
                return stop("The layer source map does not match this revision.");
            }
            end = span.end;
        }
        let layers = Self { reads: crate::WindowReads::new(program, &regions), regions };
        if !layers.empty() {
            program.audit_layers(|at| layers.owner(at).map(str::to_owned)).map_err(|problem| Stop { say: problem.say, at: problem.at, func: "layer".into(), expected: false, limit: false })?;
        }
        Ok(layers)
    }

    pub fn empty(&self) -> bool {
        self.regions.is_empty()
    }

    pub fn owner(&self, at: Span) -> Option<&str> {
        let i = self.regions.partition_point(|(span, _)| span.start <= at.start);
        let (s, layer) = self.regions.get(i.checked_sub(1)?)?;
        (at.start < s.end).then_some(layer)
    }

    pub fn global(&self, p: &Program, index: u16, chain: impl Iterator<Item = Span>) -> Res<()> {
        let g = &p.globals[index as usize];
        if !matches!(g.kind, GlobalKind::Keep | GlobalKind::State) {
            return Ok(());
        }
        let owner = self.owner(g.at);
        let mut reached = owner.is_none();
        for layer in chain.filter_map(|at| self.owner(at)) {
            if owner != Some(layer) {
                return stop("A layer cannot read or change another layer’s private state. Pass the required value as an argument.");
            }
            reached = true;
        }
        if !reached {
            return stop("This value belongs to a different layer.");
        }
        Ok(())
    }

    pub fn call(&self, p: &Program, caller: Span, target: u32) -> Res<()> {
        let f = &p.funcs[target as usize];
        if self.owner(caller) != self.owner(f.at) && (!f.captured.is_empty() || f.inputs.iter().any(|t| !p.types.can_be_kept(t))) {
            return stop("A function that captures state cannot cross a layer boundary.");
        }
        Ok(())
    }
}
