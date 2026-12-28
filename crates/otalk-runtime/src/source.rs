//! Data provenance (taint) bitmask tracking for user data flowing through an app.

use std::sync::Arc;

use otalk_lang::access::Access;
use otalk_lang::check::GlobalKind;
use otalk_lang::program::Program;

use crate::value::Src;

/// Registry of up to 32 taint source labels for an app, each assigned one bit in `Src`.
#[derive(Clone, Debug, Default)]
pub struct Sources {
    names: Vec<Arc<str>>,
    /// Per-kind taint bits: `(record_id, per_field_bits, whole_kind_bit)`.
    kinds: Vec<(u16, Vec<Src>, Src)>,
}

pub const TYPED: &str = "typed";
pub const FILES: &str = "files";
const REST: &str = "something else";

impl Sources {
    pub fn new(program: &Program) -> Sources {
        let mut s = Sources::default();
        let read: Vec<u16> = program
            .needs
            .iter()
            .filter_map(|n| match &n.access {
                Access::Read(k) => program.types.record(k),
                _ => None,
            })
            .collect();
        s.named(TYPED);
        let keeps: Vec<_> = program.globals.iter().filter(|g| g.kind == GlobalKind::Keep).collect();
        let others = keeps.len() + program.needs.len() + 3;
        let fields: usize = read.iter().map(|k| program.types.records[*k as usize].declared() + 1).sum();
        // Collapse per-field taint bits into a single kind-level bit when total sources exceed 32.
        let apart = others + fields <= 32;
        for k in read {
            let kind = &program.types.records[k as usize];
            let whole = s.named(&kind.name);
            let marks = kind.fields[..kind.declared()].iter().map(|f| if apart { s.named(&format!("{}.{}", kind.name, f.name)) } else { whole }).collect();
            s.kinds.push((k, marks, whole));
        }
        for k in keeps {
            s.named(&format!("keep {}", k.name));
        }
        s
    }

    /// Return the taint bit for `name`, allocating a new bit (or the overflow bucket bit 31) if
    /// needed.
    pub fn named(&mut self, name: &str) -> Src {
        if let Some(i) = self.names.iter().position(|n| &**n == name) {
            return 1 << i;
        }
        if self.names.len() >= 31 {
            if self.names.len() == 31 {
                self.names.push(REST.into());
            }
            return 1 << 31;
        }
        self.names.push(name.into());
        1 << (self.names.len() - 1)
    }

    pub fn of_kind(&self, kind: u16) -> Src {
        self.kinds.iter().find(|(k, ..)| *k == kind).map_or(0, |k| k.2)
    }

    pub fn of_field(&self, kind: u16, field: usize) -> Src {
        self.kinds.iter().find(|(k, ..)| *k == kind).and_then(|k| k.1.get(field)).copied().unwrap_or(0)
    }

    #[cfg(test)]
    pub fn names(&self, src: Src) -> Vec<Arc<str>> {
        self.names.iter().enumerate().filter(|(i, _)| src & (1 << i) != 0).map(|(_, n)| n.clone()).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn more_than_fit_share_the_last_mark() {
        let mut s = Sources::default();
        let marks: Vec<Src> = (0..40).map(|i| s.named(&format!("s{i}"))).collect();
        assert_eq!(marks[3], 8);
        assert_eq!(marks[35], 1 << 31);
        assert_eq!(s.names(8 | 1 << 31).iter().map(|n| n.to_string()).collect::<Vec<_>>(), ["s3", REST]);
        assert_eq!(s.named("s3"), 8);
    }
}
