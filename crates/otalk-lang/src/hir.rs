//! Typed high-level intermediate representation with resolved names, types, and coercions.

use std::sync::Arc;

use crate::ast::{BinOp, Sort};
use crate::problem::Span;
use crate::types::Type;

#[derive(Clone, Debug, PartialEq)]
pub struct E {
    pub ty: Type,
    pub at: Span,
    pub k: K,
}

#[derive(Clone, Debug, PartialEq)]
pub enum K {
    Int(i64),
    Num(f64),
    Bool(bool),
    Text(Arc<str>),
    Color(u32),
    Duration(i64),
    None,
    Nothing,
    Local(u16),
    Global(u16),
    Field(Box<E>, u16),
    /// List index, map lookup, or JSON subscript expression.
    Index(Box<E>, Box<E>),
    ToNum(Box<E>),
    /// String interpolation concatenating evaluated pieces.
    Join(Vec<E>),
    /// Initializes view-local state on first render and returns the instance slot key.
    Begin(u16, Box<E>),
    Not(Box<E>),
    Minus(Box<E>),
    Binary(BinOp, Box<E>, Box<E>),
    /// `x in from...to`
    InRange(Box<E>, Box<E>, Box<E>, bool),
    Call(u32, Vec<E>),
    /// Mutating method call evaluated against an assignable `Place`.
    CallOn(Place, u32, Vec<E>),
    CallValue(Box<E>, Vec<E>),
    Lib(u16, Vec<E>),
    LibOn(Place, u16, Vec<E>),
    Offer(u16, Vec<E>),
    Record(u16, Vec<E>),
    Case(u16, u16, Vec<E>),
    List(Vec<E>),
    Map(Vec<(E, E)>),
    Range(Box<E>, Box<E>, bool),
    /// Closure creation with the lambda's function ID and captured outer local slots.
    Lambda(u32, Vec<u16>),
    /// Optional test binding the unwrapped value into a local slot when present.
    Is(u16, Box<E>),
    If(Box<E>, Box<E>, Option<Box<E>>),
    /// `if let` expression binding the unwrapped value into a local slot.
    IfLet {
        slot: u16,
        value: Box<E>,
        more: Option<Box<E>>,
        then: Box<E>,
        other: Option<Box<E>>,
    },
    Match(u16, Box<E>, Vec<Arm>),
    Block(Vec<S>, Option<Box<E>>),
    Element(u16, Vec<(u16, E)>, Option<Vec<S>>),
    Data(Box<Data>),
    Add(Box<E>, Option<Box<E>>),
}

#[derive(Clone, Debug, PartialEq)]
pub struct Data {
    pub kind: u16,
    pub what: DataWhat,
    /// Indexable store filter predicates: `(field_idx, op, rhs)`.
    pub filters: Vec<(u16, BinOp, E)>,
    /// Full fallback predicate lambda evaluated on candidate records.
    pub test: Option<E>,
}

#[derive(Clone, Debug, PartialEq)]
pub enum DataWhat {
    /// Return all matching records as a list.
    List,
    /// Return the first matching record, if any.
    First,
    Count,
    Get(E),
    /// Fetches the parent series of a repeating record given one occurrence ID.
    Whole(E),
    /// Queries records overlapping a time range, expanding repeating occurrences.
    Between(E, E),
}

#[derive(Clone, Debug, PartialEq)]
pub struct Arm {
    pub patterns: Vec<Pat>,
    pub when: Option<E>,
    pub body: E,
}

#[derive(Clone, Debug, PartialEq)]
pub enum Pat {
    Case(u16, Vec<(u16, u16)>),
    Value(E),
    None,
    Else,
}

#[derive(Clone, Debug, PartialEq)]
pub enum Root {
    Local(u16),
    Global(u16),
}

/// Assignable target (variable, field, or indexed element).
#[derive(Clone, Debug, PartialEq)]
pub struct Place {
    pub root: Root,
    pub steps: Vec<Step>,
    pub ty: Type,
}

#[derive(Clone, Debug, PartialEq)]
pub enum Step {
    Field(u16),
    Index(E),
    Key(E),
}

#[derive(Clone, Debug, PartialEq)]
pub enum S {
    Let(u16, E),
    Set(Place, Option<BinOp>, E),
    /// Loop over a collection with element local, optional index local, and mutable write-back
    /// flag.
    For {
        item: u16,
        index: Option<u16>,
        over: E,
        back: Option<Place>,
        body: Vec<S>,
    },
    While(E, Vec<S>),
    Return(Option<E>),
    Break,
    Continue,
    Expr(E),
    Change {
        thing: E,
        set: Vec<(u16, Option<BinOp>, E)>,
        because: Option<E>,
    },
    /// Deletes a shared record with optional `because` reason and `for_good` permanent flag.
    Delete(E, Option<E>, bool),
    Start(u32, Vec<E>),
    Given(u16, E),
    GivenThing(E),
    Expect(E, Option<E>),
}

#[derive(Clone, Debug, PartialEq)]
pub struct Func {
    /// Function name used in diagnostics and lookups.
    pub name: Arc<str>,
    pub sort: Sort,
    pub params: u16,
    pub locals: Vec<Local>,
    pub body: E,
    pub result: Type,
    /// Local slot holding `self` when the function mutates and returns its receiver.
    pub gives_back: Option<u16>,
    /// Local slots populated from the enclosing scope when creating a closure.
    pub captured: Vec<u16>,
    pub at: Span,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Local {
    pub name: Arc<str>,
    pub ty: Type,
}

/// Visit the source locations stored in a typed body. The incremental
/// emitter stores offsets relative to a function, so moving the function
/// does not invalidate its instructions.
impl E {
    pub(crate) fn spans(&mut self, visit: &mut impl FnMut(&mut Span)) {
        fn place(p: &mut Place, visit: &mut impl FnMut(&mut Span)) {
            for step in &mut p.steps {
                if let Step::Index(e) | Step::Key(e) = step {
                    e.spans(visit);
                }
            }
        }
        fn stmts(items: &mut [S], visit: &mut impl FnMut(&mut Span)) {
            for s in items {
                match s {
                    S::Let(_, v) | S::Expr(v) | S::Given(_, v) | S::GivenThing(v) => v.spans(visit),
                    S::Set(p, _, v) => {
                        place(p, visit);
                        v.spans(visit);
                    }
                    S::For { over, back, body, .. } => {
                        over.spans(visit);
                        if let Some(p) = back {
                            place(p, visit);
                        }
                        stmts(body, visit);
                    }
                    S::While(v, body) => {
                        v.spans(visit);
                        stmts(body, visit);
                    }
                    S::Return(v) => {
                        if let Some(v) = v {
                            v.spans(visit);
                        }
                    }
                    S::Break | S::Continue => {}
                    S::Change { thing, set, because } => {
                        thing.spans(visit);
                        for (_, _, v) in set {
                            v.spans(visit);
                        }
                        if let Some(v) = because {
                            v.spans(visit);
                        }
                    }
                    S::Start(_, args) => {
                        for arg in args {
                            arg.spans(visit);
                        }
                    }
                    S::Delete(v, why, _) | S::Expect(v, why) => {
                        v.spans(visit);
                        if let Some(e) = why {
                            e.spans(visit);
                        }
                    }
                }
            }
        }
        visit(&mut self.at);
        match &mut self.k {
            K::Field(e, _) | K::ToNum(e) | K::Begin(_, e) | K::Not(e) | K::Minus(e) | K::Is(_, e) => e.spans(visit),
            K::Index(a, b) | K::Binary(_, a, b) | K::Range(a, b, _) => {
                a.spans(visit);
                b.spans(visit);
            }
            K::InRange(a, b, c, _) => {
                a.spans(visit);
                b.spans(visit);
                c.spans(visit);
            }
            K::Join(list) | K::List(list) | K::Call(_, list) | K::Lib(_, list) | K::Offer(_, list) | K::Record(_, list) | K::Case(_, _, list) => {
                for e in list {
                    e.spans(visit);
                }
            }
            K::CallOn(p, _, list) | K::LibOn(p, _, list) => {
                place(p, visit);
                for e in list {
                    e.spans(visit);
                }
            }
            K::CallValue(f, args) => {
                f.spans(visit);
                for e in args {
                    e.spans(visit);
                }
            }
            K::Map(items) => {
                for (key, val) in items {
                    key.spans(visit);
                    val.spans(visit);
                }
            }
            K::If(test, yes, no) => {
                test.spans(visit);
                yes.spans(visit);
                if let Some(e) = no {
                    e.spans(visit);
                }
            }
            K::IfLet { value, more, then, other, .. } => {
                value.spans(visit);
                if let Some(e) = more {
                    e.spans(visit);
                }
                then.spans(visit);
                if let Some(e) = other {
                    e.spans(visit);
                }
            }
            K::Match(_, e, arms) => {
                e.spans(visit);
                for arm in arms {
                    for p in &mut arm.patterns {
                        if let Pat::Value(e) = p {
                            e.spans(visit);
                        }
                    }
                    if let Some(e) = &mut arm.when {
                        e.spans(visit);
                    }
                    arm.body.spans(visit);
                }
            }
            K::Block(body, last) => {
                stmts(body, visit);
                if let Some(e) = last {
                    e.spans(visit);
                }
            }
            K::Element(_, args, children) => {
                for (_, arg) in args {
                    arg.spans(visit);
                }
                if let Some(body) = children {
                    stmts(body, visit);
                }
            }
            K::Data(d) => {
                match &mut d.what {
                    DataWhat::Get(e) | DataWhat::Whole(e) => e.spans(visit),
                    DataWhat::Between(a, b) => {
                        a.spans(visit);
                        b.spans(visit);
                    }
                    _ => {}
                }
                for (_, _, e) in &mut d.filters {
                    e.spans(visit);
                }
                if let Some(e) = &mut d.test {
                    e.spans(visit);
                }
            }
            K::Add(thing, because) => {
                thing.spans(visit);
                if let Some(e) = because {
                    e.spans(visit);
                }
            }
            K::Int(_) | K::Num(_) | K::Text(_) | K::Color(_) | K::Bool(_) | K::Duration(_) | K::None | K::Nothing | K::Local(_) | K::Global(_) | K::Lambda(..) => {}
        }
    }
}
