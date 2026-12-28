//! Declarative bidirectional lens mapping between an app's record schema and a shared kind. Lenses
//! are restricted to reversible primitives rather than arbitrary code.

use std::sync::Arc;

use crate::ast::{self, BinOp, Expr, ExprKind, LensHow, Name, Part, Pattern, StmtKind};
use crate::problem::{Problem, Span, closest};
use crate::types::{Record, Type, Types};

#[derive(Clone, Debug, PartialEq)]
pub enum Const {
    None,
    Bool(bool),
    Int(i64),
    Num(f64),
    Text(Arc<str>),
    /// Enum variant constant by name.
    Case(Arc<str>),
}

#[derive(Clone, Debug, PartialEq)]
pub enum Piece {
    Field(Arc<str>),
    Text(Arc<str>),
}

/// Bidirectional mapping for a single field in a lens.
#[derive(Clone, Debug, PartialEq)]
pub enum How {
    /// Direct field rename (`app_field = user_field`).
    Same(Arc<str>),
    /// String template joining multiple fields (`"{first} {last}"`); reverses by splitting on
    /// literals.
    Join(Vec<Piece>),
    /// Zero-based split piece (`split(name, by: " ", part: 0)`).
    Split {
        from: Arc<str>,
        by: Arc<str>,
        part: usize,
    },
    /// Duration between two timestamps in `unit_ms` steps; reverses by adjusting one endpoint.
    Between {
        from: Arc<str>,
        to: Arc<str>,
        unit: f64,
        moves_end: bool,
        whole: bool,
    },
    /// Linear unit conversion (`x * times + plus`).
    Scale {
        from: Arc<str>,
        times: f64,
        plus: f64,
        /// True if the user-side field is an `Int`.
        whole: bool,
        /// True if the app-side field is an `Int`.
        gives_whole: bool,
    },
    /// Date portion of a timestamp; reverses while preserving time of day.
    Day(Arc<str>),
    /// Minutes since midnight of a timestamp; reverses while preserving the date.
    Minute(Arc<str>),
    /// Explicit value lookup table mapping user values to app values.
    Match {
        from: Arc<str>,
        pairs: Vec<(Const, Const)>,
    },
    Not(Arc<str>),
    /// Fallback constant when the optional user field is `none`.
    Or(Arc<str>, Const),
    /// Read-only constant value on the app side.
    Fixed(Const),
    /// Extra app-only field stored alongside the user record under the app's namespace.
    Kept(Option<Const>),
    /// The store binds these two spellings only for the owner’s recorded migration.
    Migrated {
        original: Arc<str>,
        scoped: Arc<str>,
        usual: Option<Arc<Const>>,
        direct: bool,
    },
}

impl How {
    /// Returns user-side field names read by this mapping.
    pub fn reads(&self) -> Vec<Arc<str>> {
        match self {
            How::Join(p) => p
                .iter()
                .filter_map(|p| match p {
                    Piece::Field(f) => Some(f.clone()),
                    Piece::Text(_) => None,
                })
                .collect(),
            How::Between { from, to, .. } => vec![from.clone(), to.clone()],
            How::Same(f) | How::Day(f) | How::Minute(f) | How::Not(f) | How::Or(f, _) => vec![f.clone()],
            How::Split { from, .. } | How::Scale { from, .. } | How::Match { from, .. } => vec![from.clone()],
            How::Fixed(_) | How::Kept(_) | How::Migrated { .. } => vec![],
        }
    }
    /// Returns user-side field names written by this mapping.
    pub fn writes(&self) -> Vec<Arc<str>> {
        match self {
            How::Between { from, to, moves_end, .. } => vec![if *moves_end { to.clone() } else { from.clone() }],
            How::Migrated { original, scoped, .. } => vec![original.clone(), scoped.clone()],
            h => h.reads(),
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct Only {
    pub field: Arc<str>,
    pub op: BinOp,
    pub value: Const,
}

#[derive(Clone, PartialEq)]
pub struct Lens {
    /// The app's kind.
    pub name: Arc<str>,
    /// Your kind.
    pub from: Arc<str>,
    pub fields: Vec<(Arc<str>, How)>,
    /// Filter predicates restricting which records are visible through this lens.
    pub only: Vec<Only>,
    pub hidden: Vec<Arc<str>>,
    /// When true, repeating records expand into individual occurrences with read-only recurrence.
    pub one_by_one: bool,
    defaults: std::collections::BTreeMap<Arc<str>, bool>,
}

// The store includes the lens in access fingerprints. The proof below
// adds no fields or predicates to that mapping.
impl std::fmt::Debug for Lens {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Lens")
            .field("name", &self.name)
            .field("from", &self.from)
            .field("fields", &self.fields)
            .field("only", &self.only)
            .field("hidden", &self.hidden)
            .field("one_by_one", &self.one_by_one)
            .finish()
    }
}

impl Lens {
    /// For a direct mapping with a declared default on either side,
    /// say whether both records can omit the field and get the same value.
    pub fn same_default(&self, name: &str) -> Option<bool> {
        self.defaults.get(name).copied()
    }

    pub(crate) fn check_defaults(&mut self, types: &Types, funcs: &[crate::hir::Func]) {
        use crate::hir::K;
        let record = |name: &str| &types.records[types.record(name).expect("checked kind") as usize];
        let (left, right) = (record(&self.name), record(&self.from));
        let literal = |id: Option<u32>| {
            let k = &funcs.get(id? as usize)?.body.k;
            match k {
                K::Text(_) | K::Bool(_) | K::Int(_) | K::Num(_) | K::Duration(_) | K::Color(_) | K::None => Some(k),
                K::Case(_, _, fields) | K::List(fields) if fields.is_empty() => Some(k),
                K::Map(items) if items.is_empty() => Some(k),
                _ => None,
            }
        };
        for (name, how) in &self.fields {
            if !matches!(how, How::Same(from) if from == name) {
                continue;
            }
            let Some((a, b)) = left.field(name).zip(right.field(name)) else { continue };
            let (a, b) = (&left.fields[a as usize], &right.fields[b as usize]);
            if a.default.is_some() || b.default.is_some() {
                let same = a.ty == b.ty && literal(a.default).zip(literal(b.default)).is_some_and(|(x, y)| x == y);
                self.defaults.insert(name.clone(), same);
            }
        }
    }
}

/// Validates a parsed lens; `adds` is true if the app inserts new records through it.
pub fn check(l: &ast::Lens, types: &Types, source: &str, adds: bool) -> Result<Lens, Vec<Problem>> {
    let mut problems = Vec::new();
    let find = |n: &Name, problems: &mut Vec<Problem>| -> Option<Record> {
        let r = types.record(n).map(|i| types.records[i as usize].clone()).filter(|r| r.shared);
        if r.is_none() {
            problems
                .push(Problem::new(n.at, format!("There is no kind called `{}`.", &**n)).help("A lens maps a kind that the app defines, `kind Appointment { … }`, to a shared kind, such as Event."));
        }
        r
    };
    let (theirs, ours) = (find(&l.name, &mut problems), find(&l.from, &mut problems));
    let (Some(theirs), Some(ours)) = (theirs, ours) else { return Err(problems) };
    if theirs.name == ours.name {
        return Err(vec![Problem::new(l.at, "A kind needs no lens to itself.")]);
    }
    let mut c = Maker { types, source, ours: &ours, problems };
    let mut out = Lens { name: theirs.name.clone(), from: ours.name.clone(), fields: Vec::new(), only: Vec::new(), hidden: Vec::new(), one_by_one: false, defaults: Default::default() };
    for s in &l.steps {
        match &s.how {
            LensHow::Hide => {
                for n in &s.to {
                    if c.field(n).is_some() {
                        out.hidden.push(n.text.clone());
                    }
                }
            }
            LensHow::OneByOne => {
                if c.field(&s.to[0]).is_some_and(|t| c.is_repeat(&t)) {
                    out.one_by_one = true;
                } else {
                    c.say(s.at, "Only a repeat field can be `shown one by one`.");
                }
            }
            LensHow::Only(e) => c.only(e, &mut out.only),
            LensHow::From(e, writes) => {
                let name = &s.to[0];
                let Some(f) = theirs.fields[..theirs.declared()].iter().find(|f| f.name == name.text) else {
                    let all: Vec<&str> = theirs.fields[..theirs.declared()].iter().map(|f| &*f.name).collect();
                    let mut p = Problem::new(name.at, format!("{} has no field `{}`.", theirs.name, &**name));
                    if let Some(m) = closest(name, all) {
                        p = p.fix(format!("did you mean `{m}`"), name.at, m);
                    }
                    c.problems.push(p);
                    continue;
                };
                if out.fields.iter().any(|(n, _)| *n == name.text) {
                    c.say(name.at, "This field appears twice.");
                }
                if let Some(h) = c.how(e, &f.ty, writes) {
                    out.fields.push((name.text.clone(), h));
                }
            }
        }
    }
    let Maker { mut problems, .. } = c;
    if problems.is_empty() {
        let missing: Vec<&str> = theirs.fields[..theirs.declared()].iter().filter(|f| !out.fields.iter().any(|(n, _)| *n == f.name)).map(|f| &*f.name).collect();
        if !missing.is_empty() {
            problems.push(
                Problem::new(l.name.at, format!("The lens doesn't say where {} comes from.", missing.join(", ")))
                    .help(format!("If {} has nothing like it, write `{} = kept(…)` with a default value, and Olo stores it with the item.", ours.name, missing[0])),
            );
        }
        // Every required user-side field must be populated when adding records through the lens.
        let given: Vec<Arc<str>> = out.fields.iter().flat_map(|(_, h)| h.writes()).chain(out.only.iter().filter(|o| o.op == BinOp::Eq).map(|o| o.field.clone())).collect();
        let lost: Vec<&str> = ours.fields[..ours.declared()].iter().filter(|f| f.default.is_none() && !given.contains(&f.name)).map(|f| &*f.name).collect();
        if adds && !lost.is_empty() {
            problems.push(
                Problem::new(l.name.at, format!("{} made by the app would have no {}.", crate::access::capital(&crate::access::one(&ours.name)), lost.join(" and no ")))
                    .help(format!("Every {} needs it, so one of the app's fields has to give it.", crate::access::one_bare(&ours.name))),
            );
        }
        // Apps without a repeat field must declare `repeat shown one by one`.
        let repeat = ours.fields[..ours.declared()].iter().find(|f| matches!(&f.ty, Type::Option(t) if matches!(**t, Type::Record(r) if &*types.records[r as usize].name == "Repeat")));
        if let Some(f) = repeat
            && !out.one_by_one
            && !out.fields.iter().any(|(_, h)| h.reads().contains(&f.name))
        {
            problems.push(
                Problem::new(
                    l.name.at,
                    format!("{} can repeat, and the app's {} doesn't support that.", crate::access::capital(&crate::access::many(&ours.name)), crate::access::one_bare(&theirs.name)),
                )
                .help(format!("Add the line `{} shown one by one` to the lens.", f.name)),
            );
        }
        for (n, h) in &out.fields {
            if let Some(f) = h.reads().iter().find(|f| out.hidden.contains(f)) {
                problems.push(Problem::new(l.name.at, format!("`{n}` shows `{f}`, which the lens hides.")));
            }
        }
        // Reject multiple lens fields writing to the same underlying field.
        let mut seen: Vec<(Arc<str>, bool)> = Vec::new();
        for (n, h) in &out.fields {
            let part = matches!(h, How::Day(_) | How::Minute(_) | How::Split { .. });
            for w in h.writes() {
                if seen.iter().any(|(s, p)| *s == w && !(*p && part)) {
                    problems.push(Problem::new(l.name.at, format!("`{n}` and another field both change `{w}`.")).help("Changing one would change the other. Choose which one it belongs to."));
                }
                seen.push((w, part));
            }
        }
    }
    if problems.is_empty() { Ok(out) } else { Err(problems) }
}

struct Maker<'a> {
    types: &'a Types,
    source: &'a str,
    ours: &'a Record,
    problems: Vec<Problem>,
}

const STEPS: &str = "A lens can rename (`name = title`), join (`name = \"{first} {last}\"`), split (`first = split(name, by: \" \", part: 0)`), convert (`minutes = minutes(from: start, to: end) writes end`, `km = meters / 1000`, `minutes = length / 1min`, `day = day(start)`, `minute = minute(start)`, `open = !done`, `match state { … }`), fill in (`place ?? \"\"`, a fixed value, `kept(usual)`), filter (`where done == false`) and hide (`hide place`).";

impl Maker<'_> {
    fn say(&mut self, at: Span, say: impl Into<String>) {
        self.problems.push(Problem::new(at, say));
    }

    fn field(&mut self, n: &Name) -> Option<Type> {
        let f = self.ours.fields[..self.ours.declared()].iter().find(|f| f.name == n.text);
        if f.is_none() {
            let all: Vec<&str> = self.ours.fields[..self.ours.declared()].iter().map(|f| &*f.name).collect();
            let mut p = Problem::new(n.at, format!("{} has no field `{}`.", self.ours.name, &**n)).help(format!("It has {}.", all.join(", ")));
            if let Some(m) = closest(n, all) {
                p = p.fix(format!("did you mean `{m}`"), n.at, m);
            }
            self.problems.push(p);
        }
        f.map(|f| f.ty.clone())
    }

    fn is_repeat(&self, t: &Type) -> bool {
        match t {
            Type::Option(t) => self.is_repeat(t),
            Type::Record(r) => &*self.types.records[*r as usize].name == "Repeat",
            _ => false,
        }
    }

    fn constant(&self, e: &Expr) -> Option<Const> {
        Some(match &e.kind {
            ExprKind::None => Const::None,
            ExprKind::Bool(b) => Const::Bool(*b),
            ExprKind::Int(v) | ExprKind::Time(v) => Const::Int(*v),
            ExprKind::Num(v) => Const::Num(*v),
            ExprKind::Dot(n) => Const::Case(n.text.clone()),
            ExprKind::Text(p) => match p.as_slice() {
                [Part::Plain(s)] => Const::Text(s.as_str().into()),
                _ => return None,
            },
            _ => return None,
        })
    }

    fn fits(&self, c: &Const, t: &Type) -> bool {
        match (c, t) {
            (Const::None, Type::Option(_)) => true,
            (_, Type::Option(t)) => self.fits(c, t),
            (Const::Bool(_), Type::Bool) | (Const::Text(_), Type::Text) => true,
            (Const::Int(_), Type::Int | Type::Num | Type::Duration) | (Const::Num(_), Type::Num) => true,
            (Const::Case(n), Type::Enum(e)) => self.types.enums[*e as usize].cases.iter().any(|(c, _)| c == n),
            _ => false,
        }
    }

    fn number(&self, e: &Expr) -> Option<f64> {
        match e.kind {
            ExprKind::Int(v) | ExprKind::Time(v) => Some(v as f64),
            ExprKind::Num(v) => Some(v),
            _ => None,
        }
    }

    fn cant(&mut self, at: Span) -> Option<How> {
        let src = at.of(self.source).to_string();
        self.problems.push(Problem::new(at, format!("`{src}` isn't reversible, so it can't be used in a lens.")).help(STEPS));
        None
    }

    fn mismatch(&mut self, at: Span, found: &Type, want: &Type) -> Option<How> {
        let (f, w) = (self.types.show(found), self.types.show(want));
        let mut p = Problem::new(at, format!("This is {f}, but the app's field is {w}."));
        if matches!(found, Type::Option(_)) && !matches!(want, Type::Option(_)) {
            p = p.help("Say what to show when it's missing, as in `place ?? \"\"`.");
        } else {
            p = p.help(STEPS);
        }
        self.problems.push(p);
        None
    }

    fn how(&mut self, e: &Expr, want: &Type, writes: &[Name]) -> Option<How> {
        let bare = |t: &Type| match t {
            Type::Option(t) => (**t).clone(),
            t => t.clone(),
        };
        if let Some(c) = self.constant(e) {
            if !self.fits(&c, want) {
                let w = self.types.show(want);
                self.say(e.at, format!("The app's field is {w}, which this isn't."));
                return None;
            }
            return Some(How::Fixed(c));
        }
        match &e.kind {
            ExprKind::Name(n) => {
                let t = self.field(n)?;
                if t == *want || Type::option(t.clone()) == *want || self.types.shape(&t) == self.types.shape(want) {
                    Some(How::Same(n.text.clone()))
                } else if bare(&t) == Type::Int && bare(want) == Type::Num && !matches!(t, Type::Option(_)) {
                    Some(How::Scale { from: n.text.clone(), times: 1.0, plus: 0.0, whole: true, gives_whole: false })
                } else {
                    self.mismatch(e.at, &t, want)
                }
            }
            ExprKind::Text(parts) => {
                if bare(want) != Type::Text {
                    return self.mismatch(e.at, &Type::Text, want);
                }
                let mut pieces = Vec::new();
                for p in parts {
                    match p {
                        Part::Plain(s) => pieces.push(Piece::Text(s.as_str().into())),
                        Part::Code(Expr { kind: ExprKind::Name(n), at }) => {
                            let t = self.field(n)?;
                            if t != Type::Text {
                                return self.mismatch(*at, &t, &Type::Text);
                            }
                            if matches!(pieces.last(), Some(Piece::Field(_))) {
                                self.say(*at, "Two fields with nothing between them can't be split again.");
                                return None;
                            }
                            pieces.push(Piece::Field(n.text.clone()));
                        }
                        Part::Code(e) => return self.cant(e.at),
                    }
                }
                Some(How::Join(pieces))
            }
            ExprKind::Not(a) => match &a.kind {
                ExprKind::Name(n) => {
                    let t = self.field(n)?;
                    if t != Type::Bool || bare(want) != Type::Bool {
                        return self.mismatch(e.at, &t, want);
                    }
                    Some(How::Not(n.text.clone()))
                }
                _ => self.cant(e.at),
            },
            ExprKind::Binary(BinOp::Else, a, b) => match (&a.kind, self.constant(b)) {
                (ExprKind::Name(n), Some(c)) => {
                    let t = self.field(n)?;
                    let Type::Option(inner) = &t else {
                        self.say(a.at, "This is never missing, so `??` isn't needed.");
                        return None;
                    };
                    if **inner != bare(want) || !self.fits(&c, want) {
                        return self.mismatch(e.at, inner, want);
                    }
                    Some(How::Or(n.text.clone(), c))
                }
                _ => self.cant(e.at),
            },
            ExprKind::Binary(op @ (BinOp::Mul | BinOp::Div | BinOp::Add | BinOp::Sub), a, b) => {
                let (n, v) = match (&a.kind, self.number(b), &b.kind, self.number(a)) {
                    (ExprKind::Name(n), Some(v), ..) => (n, v),
                    (_, _, ExprKind::Name(n), Some(v)) if matches!(op, BinOp::Mul | BinOp::Add) => (n, v),
                    _ => return self.cant(e.at),
                };
                let t = self.field(n)?;
                // Recognize `duration / 1min` as a duration-to-unit conversion.
                let part = matches!((&t, op, &b.kind), (Type::Duration, BinOp::Div, ExprKind::Time(_)));
                if !(t.is_number() || part) || !bare(want).is_number() || v == 0.0 && matches!(op, BinOp::Mul | BinOp::Div) {
                    return self.mismatch(e.at, &t, want);
                }
                let (times, plus) = match op {
                    BinOp::Mul => (v, 0.0),
                    BinOp::Div => (1.0 / v, 0.0),
                    BinOp::Add => (1.0, v),
                    _ => (1.0, -v),
                };
                Some(How::Scale { from: n.text.clone(), times, plus, whole: t == Type::Int || part, gives_whole: bare(want) == Type::Int })
            }
            ExprKind::Match(what, arms) => {
                let ExprKind::Name(n) = &what.kind else { return self.cant(what.at) };
                let t = self.field(n)?;
                let mut pairs: Vec<(Const, Const)> = Vec::new();
                for arm in arms {
                    if let Some(guard) = &arm.when {
                        self.say(guard.at, "A lens needs a fixed pair of values for each case. Remove the condition from this case.");
                        return None;
                    }
                    let from = match arm.pattern.as_slice() {
                        [Pattern::Value(e)] => self.constant(e),
                        [Pattern::Case(n, b, _)] if b.is_empty() => Some(Const::Case(n.text.clone())),
                        _ => None,
                    };
                    let to = match arm.body.body.as_slice() {
                        [s] => match &s.kind {
                            StmtKind::Expr(e) => self.constant(e),
                            _ => None,
                        },
                        _ => None,
                    };
                    let (Some(from), Some(to)) = (from, to) else {
                        self.say(arm.at, "In a lens, `match` pairs one fixed shared value with one of the app's.");
                        return None;
                    };
                    if !self.fits(&from, &t) || !self.fits(&to, want) {
                        self.say(arm.at, "These values don't fit the two fields.");
                        return None;
                    }
                    if pairs.iter().any(|(a, b)| *a == from || *b == to) {
                        self.problems.push(Problem::new(arm.at, "This isn't reversible, because a value is used twice.").help("Each shared value needs its own value in the app."));
                        return None;
                    }
                    pairs.push((from, to));
                }
                Some(How::Match { from: n.text.clone(), pairs })
            }
            ExprKind::Call(f, args, None) => {
                let ExprKind::Name(f) = &f.kind else { return self.cant(e.at) };
                let arg = |name: &str, i: usize| args.iter().find(|a| a.name.as_deref() == Some(name)).or_else(|| args.get(i).filter(|a| a.name.is_none())).map(|a| a.value.clone());
                let as_name = |e: Option<Expr>| match e {
                    Some(Expr { kind: ExprKind::Name(n), .. }) => Some(n),
                    _ => None,
                };
                match &**f {
                    "seconds" | "minutes" | "hours" | "days" => {
                        let (Some(from), Some(to)) = (as_name(arg("from", 0)), as_name(arg("to", 1))) else {
                            return self.cant(e.at);
                        };
                        let (a, b) = (self.field(&from)?, self.field(&to)?);
                        if a != Type::Time || b != Type::Time || !bare(want).is_number() {
                            return self.mismatch(e.at, &a, want);
                        }
                        let moves_end = match writes {
                            [w] if w.text == to.text => true,
                            [w] if w.text == from.text => false,
                            _ => {
                                self.problems.push(Problem::new(e.at, "Say which of the two changes when the app changes this.").fix("the end changes", e.at.after(), format!(" writes {}", &*to)));
                                return None;
                            }
                        };
                        let unit = match &**f {
                            "seconds" => 1000.0,
                            "minutes" => 60_000.0,
                            "hours" => 3_600_000.0,
                            _ => 86_400_000.0,
                        };
                        let whole = bare(want) == Type::Int;
                        Some(How::Between { from: from.text, to: to.text, unit, moves_end, whole })
                    }
                    "day" | "minute" => {
                        let Some(n) = as_name(arg("of", 0)) else { return self.cant(e.at) };
                        let t = self.field(&n)?;
                        let gives = if &**f == "day" { Type::Date } else { Type::Int };
                        if t != Type::Time || bare(want) != gives {
                            return self.mismatch(e.at, &t, want);
                        }
                        Some(if &**f == "day" { How::Day(n.text) } else { How::Minute(n.text) })
                    }
                    "split" => {
                        let (n, by) = (as_name(arg("from", 0)), arg("by", 1).and_then(|e| self.constant(&e)));
                        let part = arg("part", 2).map(|e| self.constant(&e));
                        let (Some(n), Some(Const::Text(by)), Some(Some(Const::Int(part @ 0..=20)))) = (n, by, part) else {
                            return self.cant(e.at);
                        };
                        let t = self.field(&n)?;
                        if t != Type::Text || bare(want) != Type::Text || by.is_empty() {
                            return self.mismatch(e.at, &t, want);
                        }
                        Some(How::Split { from: n.text, by, part: part as usize })
                    }
                    "kept" => {
                        let usual = arg("usual", 0).and_then(|e| self.constant(&e));
                        if let Some(c) = &usual {
                            if !self.fits(c, want) {
                                self.say(e.at, "The default value doesn't fit the app's field.");
                                return None;
                            }
                        } else if !matches!(want, Type::Option(_) | Type::List(_)) {
                            self.say(e.at, "Give a default for existing items, as in `kept(\"blue\")`.");
                            return None;
                        }
                        Some(How::Kept(usual))
                    }
                    _ => self.cant(e.at),
                }
            }
            _ => self.cant(e.at),
        }
    }

    fn only(&mut self, e: &Expr, out: &mut Vec<Only>) {
        match &e.kind {
            ExprKind::Binary(BinOp::And, a, b) => {
                self.only(a, out);
                self.only(b, out);
            }
            ExprKind::Name(n) if self.field(n) == Some(Type::Bool) => {
                out.push(Only { field: n.text.clone(), op: BinOp::Eq, value: Const::Bool(true) });
            }
            ExprKind::Not(a) => match &a.kind {
                ExprKind::Name(n) if self.field(n) == Some(Type::Bool) => {
                    out.push(Only { field: n.text.clone(), op: BinOp::Eq, value: Const::Bool(false) });
                }
                _ => {
                    self.cant(e.at);
                }
            },
            ExprKind::Binary(op @ (BinOp::Eq | BinOp::Ne | BinOp::Lt | BinOp::Le | BinOp::Gt | BinOp::Ge), a, b) => match (&a.kind, self.constant(b)) {
                (ExprKind::Name(n), Some(value)) => {
                    let Some(t) = self.field(n) else { return };
                    if self.fits(&value, &t) {
                        out.push(Only { field: n.text.clone(), op: *op, value });
                    } else {
                        self.say(b.at, format!("`{}` is {}.", &**n, self.types.show(&t)));
                    }
                }
                _ => {
                    self.cant(e.at);
                }
            },
            _ => {
                self.cant(e.at);
            }
        }
    }
}
