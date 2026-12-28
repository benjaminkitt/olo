//! Declarative invariants for shared kinds (such as `end >= start`). Rules compare fields and
//! constants rather than running code so the store can enforce them uniformly across apps, lenses,
//! and manual edits.

use std::sync::Arc;

use crate::ast::{self, BinOp, Expr, ExprKind, Part};
use crate::lens::Const;
use crate::problem::{Problem, Span, closest};
use crate::types::{Record, Type, Types};

/// Field path traversing nested records (for example, `repeat?.interval`).
pub type Path = Vec<Arc<str>>;

#[derive(Clone, Debug, PartialEq)]
pub enum Of {
    Field(Path),
    /// String field value with leading and trailing whitespace trimmed.
    Trimmed(Path),
    /// Character count of a `Text` value or element count of a `List`.
    Count(Box<Of>),
    Fixed(Const),
    Sum(Box<Of>, Box<Of>),
    Less(Box<Of>, Box<Of>),
}

#[derive(Clone, Debug, PartialEq)]
pub enum Must {
    /// Asserts that a boolean field is true.
    Yes(Path),
    Compare(BinOp, Of, Of),
    All(Vec<Must>),
    Any(Vec<Must>),
    Not(Box<Must>),
    /// Asserts that no two records share the same value for this field path.
    Unique(Path),
}

#[derive(Clone, Debug, PartialEq)]
pub struct Rule {
    pub must: Must,
    /// Plain-English explanation shown when a write violates this rule.
    pub because: Arc<str>,
    /// Original source text of the rule.
    pub code: Arc<str>,
}

impl Must {
    fn paths<'a>(&'a self, out: &mut Vec<&'a Path>) {
        fn of<'a>(o: &'a Of, out: &mut Vec<&'a Path>) {
            match o {
                Of::Field(p) | Of::Trimmed(p) => out.push(p),
                Of::Count(o) => of(o, out),
                Of::Fixed(_) => {}
                Of::Sum(a, b) | Of::Less(a, b) => {
                    of(a, out);
                    of(b, out);
                }
            }
        }
        match self {
            Must::Yes(p) => out.push(p),
            Must::Compare(_, a, b) => {
                of(a, out);
                of(b, out);
            }
            Must::All(l) | Must::Any(l) => l.iter().for_each(|m| m.paths(out)),
            Must::Not(m) => m.paths(out),
            Must::Unique(_) => {}
        }
    }

    /// Returns all top-level field names referenced by this rule.
    pub fn fields(&self) -> Vec<Arc<str>> {
        if let Must::Unique(f) = self {
            return f.clone();
        }
        let mut all = Vec::new();
        self.paths(&mut all);
        let mut out: Vec<Arc<str>> = Vec::new();
        for p in all {
            if !out.contains(&p[0]) {
                out.push(p[0].clone());
            }
        }
        out
    }
}

const CAN: &str = "A rule compares fields with each other or with fixed values: `end >= start`, `title.trim() != \
 \"\"`, `rating >= 1 && rating <= 5`, `people.count <= 12`, `end - start <= 24h`. A field \
 without a value breaks no rule, unless it is compared with `none`. `unique name` means that no \
 two items have the same name.";

struct Reader<'a> {
    types: &'a Types,
    /// `None` when re-parsing an already-validated rule without schema checking.
    kind: Option<&'a Record>,
    source: &'a str,
}

type Read<T> = Result<T, Problem>;

impl Reader<'_> {
    fn cant<T>(&self, at: Span) -> Read<T> {
        Err(Problem::new(at, format!("`{}` can't be in a rule.", at.of(self.source))).help(CAN))
    }

    /// Resolves a field path expression to `(path, type)`.
    fn path(&self, e: &Expr) -> Read<(Path, Type)> {
        let inside = |r: &Record, n: &ast::Name| -> Read<Type> {
            let fields = &r.fields[..r.declared()];
            if let Some(f) = fields.iter().find(|f| f.name == n.text) {
                return Ok(f.ty.clone());
            }
            let all: Vec<&str> = fields.iter().map(|f| &*f.name).collect();
            let mut p = Problem::new(n.at, format!("{} has no field `{}`.", r.name, &**n));
            if let Some(m) = closest(n, all) {
                p = p.fix(format!("did you mean `{m}`"), n.at, m);
            }
            Err(p)
        };
        match &e.kind {
            ExprKind::Name(n) => match self.kind {
                Some(k) => Ok((vec![n.text.clone()], inside(k, n)?)),
                None => Ok((vec![n.text.clone()], Type::Unknown)),
            },
            ExprKind::Field(a, n) | ExprKind::Maybe(a, n) => {
                let (mut path, ty) = self.path(a)?;
                if self.kind.is_none() {
                    path.push(n.text.clone());
                    return Ok((path, Type::Unknown));
                }
                let bare = if let Type::Option(t) = &ty { (**t).clone() } else { ty.clone() };
                let Type::Record(r) = bare else { return self.cant(e.at) };
                let ty = inside(&self.types.records[r as usize], n)?;
                path.push(n.text.clone());
                Ok((path, ty))
            }
            _ => self.cant(e.at),
        }
    }

    fn of(&self, e: &Expr) -> Read<(Of, Type)> {
        let fixed = |c: Const, t: Type| Ok((Of::Fixed(c), t));
        match &e.kind {
            ExprKind::None => fixed(Const::None, Type::Missing),
            ExprKind::Bool(b) => fixed(Const::Bool(*b), Type::Bool),
            ExprKind::Int(v) => fixed(Const::Int(*v), Type::Int),
            ExprKind::Num(v) => fixed(Const::Num(*v), Type::Num),
            ExprKind::Time(v) => fixed(Const::Int(*v), Type::Duration),
            ExprKind::Dot(n) => fixed(Const::Case(n.text.clone()), Type::Unknown),
            ExprKind::Text(p) => match p.as_slice() {
                [] => fixed(Const::Text("".into()), Type::Text),
                [Part::Plain(s)] => fixed(Const::Text(s.as_str().into()), Type::Text),
                _ => self.cant(e.at),
            },
            ExprKind::Minus(a) => match self.of(a)? {
                (Of::Fixed(Const::Int(v)), t) => fixed(Const::Int(-v), t),
                (Of::Fixed(Const::Num(v)), t) => fixed(Const::Num(-v), t),
                _ => self.cant(e.at),
            },
            ExprKind::Field(a, n) | ExprKind::Maybe(a, n) if &*n.text == "count" => {
                let (of, t) = self.of(a)?;
                let bare = if let Type::Option(t) = &t { (**t).clone() } else { t };
                match bare {
                    Type::Text | Type::List(_) | Type::Map(..) | Type::Unknown => Ok((Of::Count(Box::new(of)), Type::Int)),
                    _ => self.cant(e.at),
                }
            }
            ExprKind::Call(f, args, None) if args.is_empty() => match &f.kind {
                ExprKind::Field(a, n) if &*n.text == "trim" => match self.path(a)? {
                    (p, Type::Text | Type::Unknown) => Ok((Of::Trimmed(p), Type::Text)),
                    _ => self.cant(e.at),
                },
                _ => self.cant(e.at),
            },
            ExprKind::Binary(op @ (BinOp::Add | BinOp::Sub), a, b) => {
                let ((a, s), (b, t)) = (self.of(a)?, self.of(b)?);
                let bare = |t: Type| if let Type::Option(t) = t { (*t).clone() } else { t };
                let ty = match (bare(s), *op, bare(t)) {
                    _ if self.kind.is_none() => Type::Unknown,
                    (Type::Time, BinOp::Sub, Type::Time) => Type::Duration,
                    (Type::Time, _, Type::Duration) => Type::Time,
                    (Type::Duration, _, Type::Duration) => Type::Duration,
                    (Type::Int, _, Type::Int) => Type::Int,
                    (s, _, t) if s.is_number() && t.is_number() => Type::Num,
                    _ => return self.cant(e.at),
                };
                let (a, b) = (Box::new(a), Box::new(b));
                Ok((if *op == BinOp::Add { Of::Sum(a, b) } else { Of::Less(a, b) }, ty))
            }
            _ => self.path(e).map(|(p, t)| (Of::Field(p), t)),
        }
    }

    fn must(&self, e: &Expr) -> Read<Must> {
        match &e.kind {
            ExprKind::Binary(BinOp::And, a, b) => Ok(Must::All(vec![self.must(a)?, self.must(b)?])),
            ExprKind::Binary(BinOp::Or, a, b) => Ok(Must::Any(vec![self.must(a)?, self.must(b)?])),
            ExprKind::Not(a) => Ok(Must::Not(Box::new(self.must(a)?))),
            ExprKind::Binary(op, a, b) if matches!(op, BinOp::Eq | BinOp::Ne | BinOp::Lt | BinOp::Le | BinOp::Gt | BinOp::Ge) => {
                let ((x, s), (y, t)) = (self.of(a)?, self.of(b)?);
                self.alike(e.at, *op, &s, &t, (&x, &y))?;
                Ok(Must::Compare(*op, x, y))
            }
            ExprKind::Field(a, n) if &*n.text == "is_empty" => {
                let (of, t) = self.of(a)?;
                if !matches!(t, Type::Text | Type::List(_) | Type::Map(..) | Type::Unknown) {
                    return self.cant(e.at);
                }
                Ok(Must::Compare(BinOp::Eq, Of::Count(Box::new(of)), Of::Fixed(Const::Int(0))))
            }
            _ => match self.path(e)? {
                (p, Type::Bool | Type::Unknown) => Ok(Must::Yes(p)),
                _ => self.cant(e.at),
            },
        }
    }

    /// Checks whether two operand types are compatible under comparison operator `op`.
    fn alike(&self, at: Span, op: BinOp, a: &Type, b: &Type, (x, y): (&Of, &Of)) -> Read<()> {
        if self.kind.is_none() {
            return Ok(());
        }
        let bare = |t: &Type| if let Type::Option(t) = t { (**t).clone() } else { t.clone() };
        let same = matches!(op, BinOp::Eq | BinOp::Ne);
        let case = |t: &Type, o: &Of| match (bare(t), o) {
            (Type::Enum(e), Of::Fixed(Const::Case(n))) => self.types.enums[e as usize].cases.iter().any(|(c, _)| c == n),
            _ => false,
        };
        let fits = match (bare(a), bare(b)) {
            (Type::Missing, _) | (_, Type::Missing) => same && (matches!(a, Type::Option(_)) || matches!(b, Type::Option(_))),
            (Type::Unknown, _) => same && case(b, x),
            (_, Type::Unknown) => same && case(a, y),
            (s, t) => (s == t || s.is_number() && t.is_number()) && (same || s.has_order()),
        };
        if fits {
            return Ok(());
        }
        let (a, b) = (self.types.show(a), self.types.show(b));
        Err(Problem::new(at, format!("These can't be compared: one is {a}, the other {b}.")).help(CAN))
    }
}

/// Validates and compiles a parsed `must`/`unique` rule against `kind`.
pub fn check(r: &ast::Rule, types: &Types, kind: &Record, source: &str) -> Read<Rule> {
    rule(r, Reader { types, kind: Some(kind), source })
}

fn rule(r: &ast::Rule, reader: Reader<'_>) -> Read<Rule> {
    let must = match &r.what {
        ast::RuleWhat::Must(e) => reader.must(e)?,
        ast::RuleWhat::Unique(names) => {
            let mut fields = Vec::new();
            for n in names {
                let e = Expr { at: n.at, kind: ExprKind::Name(n.clone()) };
                match reader.path(&e)? {
                    (_, Type::List(_) | Type::Map(..) | Type::Record(_) | Type::Picture | Type::Json) => {
                        return Err(Problem::new(n.at, format!("`{}` holds more than one value.", &**n)).help("Only a field with a single value can be unique: a text, a number, a date or a time."));
                    }
                    (mut p, _) => fields.append(&mut p),
                }
            }
            Must::Unique(fields)
        }
    };
    Ok(Rule { must, because: r.because.clone(), code: r.at.of(reader.source).trim().into() })
}

/// Re-parses a stored rule string without needing its full kind definition.
pub fn read(code: &str) -> Option<Rule> {
    let whole = format!("kind K {{\n    {code}\n}}");
    let (file, problems) = crate::parse::parse(&whole);
    let r = file.kinds.first()?.rules.first().filter(|_| problems.is_empty())?;
    rule(r, Reader { types: &Types::default(), kind: None, source: &whole }).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rules(kind: &str) -> Result<Vec<Rule>, String> {
        let code = format!("app A {{\n title \"A\"\n view {{ Text(\"a\") }}\n}}\n{kind}");
        let p = crate::compile(crate::Inputs { app: &code, ..Default::default() }).map_err(|e| e.show())?;
        let name = if kind.contains("extend") { "Event" } else { "Book" };
        let r = p.types.record(name).map(|i| &p.types.records[i as usize]);
        Ok(r.map(|r| r.rules.clone()).unwrap_or_default())
    }

    #[test]
    fn a_kind_says_what_has_to_be_true() {
        let kind = "kind Book {\n title: Text\n pages: Int = 0\n read: Int = 0\n begun: Date? = none\n done: Date? = none\n
            stars: Int? = none\n tags: List<Text> = []\n
            must title.trim() != \"\" because \"A book has a title\"\n
            must read >= 0 && read <= pages because \"You can't have read more pages than there are\"\n
            must stars >= 1 && stars <= 5 because \"One to five stars\"\n
            must done == none || done >= begun because \"You can't finish it before you begin\"\n
            must tags.count <= 8 because \"Eight tags are enough\"\n
            unique title because \"You have that book already\"\n}";
        let all = rules(kind).expect("it compiles");
        assert_eq!(all.len(), 6);
        assert_eq!(all[1].must.fields(), ["read".into(), "pages".into()]);
        assert_eq!(&*all[5].because, "You have that book already");
        // Verify round-trip parsing of serialized rules.
        for r in &all {
            assert_eq!(read(&r.code).as_ref(), Some(r), "{}", r.code);
        }
    }

    #[test]
    fn what_can_not_be_a_rule_is_explained() {
        let says = |rule: &str| rules(&format!("kind Book {{\n title: Text\n pages: Int = 0\n {rule}\n}}")).unwrap_err();
        assert!(says("must pages > 0").contains("has no explanation"));
        assert!(says("must paces > 0 because \"x\"").contains("did you mean `pages`"));
        assert!(says("must title > 3 because \"x\"").contains("can't be compared"));
        assert!(says("must pages * 2 > 3 because \"x\"").contains("can't be in a rule"));
        assert!(says("must title.starts_with(\"a\") because \"x\"").contains("can't be in a rule"));
        let record = rules("record Pair {\n a: Int\n must a > 0 because \"x\"\n}").unwrap_err();
        assert!(record.contains("Only a kind can have rules"), "{record}");
        // Apps may add invariants to fields they introduce, not to existing fields on shared kinds.
        let own = "extend Event {\n travel: Duration = 0s \"How long it takes to get there\"\n must travel >= 0s because \"Not less than nothing\"\n}";
        assert!(rules(own).expect("it compiles").iter().any(|r| &*r.because == "Not less than nothing"));
        let other = "extend Event {\n travel: Duration = 0s \"How long it takes to get there\"\n must title != \"\" because \"x\"\n}";
        assert!(rules(other).unwrap_err().contains("doesn't use any of the fields you add"));
    }
}
