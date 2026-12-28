//! Type system representation for `.otalk` values.

use std::sync::Arc;

#[derive(Clone, Debug, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
pub enum Type {
    Int,
    Num,
    Text,
    Bool,
    /// Point-in-time timestamp.
    Time,
    /// Calendar date without time of day.
    Date,
    Duration,
    Color,
    Picture,
    /// Opaque handle to a file on disk.
    File,
    /// Dynamically typed JSON value.
    Json,
    Nothing,
    /// UI element tree produced by a `view`.
    View,
    /// Bottom type returned by diverging statements like `return`.
    Never,
    /// Unconstrained type of bare `none` before inference.
    Missing,
    /// Error sentinel type preventing cascading type errors.
    Unknown,
    List(Arc<Type>),
    Map(Arc<Type>, Arc<Type>),
    Option(Arc<Type>),
    Record(u16),
    Enum(u16),
    /// Reference ID pointing to a shared-kind record.
    Id(u16),
    Fn(Arc<[Type]>, Arc<Type>),
    /// Generic type parameter placeholder in standard library signatures.
    Var(char),
}

impl Type {
    pub fn list(t: Type) -> Type {
        Type::List(Arc::new(t))
    }
    pub fn option(t: Type) -> Type {
        match t {
            // Avoid double-wrapping `Option<Option<T>>`.
            Type::Option(_) | Type::Missing | Type::Unknown => t,
            t => Type::Option(Arc::new(t)),
        }
    }
    pub fn is_number(&self) -> bool {
        matches!(self, Type::Int | Type::Num)
    }
    /// Returns true for summable types (`Int`, `Num`, `Duration`).
    pub fn adds_up(&self) -> bool {
        self.is_number() || *self == Type::Duration
    }
    /// Returns true for orderable types supporting `<` and sorting.
    pub fn has_order(&self) -> bool {
        match self {
            Type::Int | Type::Num | Type::Text | Type::Bool | Type::Time | Type::Date | Type::Duration => true,
            Type::Unknown | Type::Var(_) => true,
            Type::List(t) | Type::Option(t) => t.has_order(),
            _ => false,
        }
    }
    pub fn is_unknown(&self) -> bool {
        matches!(self, Type::Unknown)
    }
}

/// Single field in a record or enum variant.
#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct Field {
    pub name: Arc<str>,
    pub ty: Type,
    /// Optional field with a default-value function ID.
    pub default: Option<u32>,
    pub about: Option<Arc<str>>,
    /// True if this field was added by an app via `extend` on a built-in shared kind.
    pub extra: bool,
}

#[derive(Clone, Debug, PartialEq, Default, serde::Serialize, serde::Deserialize)]
pub struct Record {
    pub name: Arc<str>,
    pub fields: Vec<Field>,
    /// True for shared-store kinds, which implicitly end with `id` and `waiting` fields.
    pub shared: bool,
    /// True for built-in Olo records.
    pub own: bool,
    /// Invariants enforced on every record of this kind.
    #[serde(skip)]
    pub rules: Vec<crate::rules::Rule>,
}

/// Implicit metadata fields present on every shared-store record.
pub const HIDDEN: [&str; 2] = ["id", "waiting"];

impl Record {
    /// Number of user-declared fields (excluding implicit `id` and `waiting`).
    pub fn declared(&self) -> usize {
        self.fields.len() - if self.shared { HIDDEN.len() } else { 0 }
    }
    pub fn field(&self, name: &str) -> Option<u16> {
        self.fields.iter().position(|f| &*f.name == name).map(|i| i as u16)
    }
}

#[derive(Clone, Debug, PartialEq, Default, serde::Serialize, serde::Deserialize)]
pub struct Enum {
    pub name: Arc<str>,
    pub cases: Vec<(Arc<str>, Vec<Field>)>,
    pub own: bool,
}

#[derive(Clone, Debug, PartialEq, Default, serde::Serialize, serde::Deserialize)]
pub struct Types {
    pub records: Vec<Record>,
    pub enums: Vec<Enum>,
}

impl Types {
    pub fn record(&self, name: &str) -> Option<u16> {
        self.records.iter().position(|r| &*r.name == name).map(|i| i as u16)
    }
    pub fn enumeration(&self, name: &str) -> Option<u16> {
        self.enums.iter().position(|r| &*r.name == name).map(|i| i as u16)
    }

    /// Formats a tuple type name such as `(Int, Text)`.
    pub fn pair_name(&self, all: &[Type]) -> String {
        format!("({})", all.iter().map(|t| self.show(t)).collect::<Vec<_>>().join(", "))
    }

    /// Interns a tuple type as a synthetic record with fields `0`, `1`, ...
    pub fn pair(&mut self, all: &[Type]) -> Type {
        let name = self.pair_name(all);
        if let Some(r) = self.record(&name) {
            return Type::Record(r);
        }
        let field = |(i, ty): (usize, &Type)| Field { name: i.to_string().into(), ty: ty.clone(), default: None, about: None, extra: false };
        let fields = all.iter().enumerate().map(field).collect();
        self.records.push(Record { name: name.into(), fields, own: true, ..Record::default() });
        Type::Record(self.records.len() as u16 - 1)
    }

    /// Returns the element types if `t` is a synthetic tuple record.
    pub fn in_pair(&self, t: &Type) -> Option<Vec<Type>> {
        let Type::Record(r) = t else { return None };
        let r = self.records.get(*r as usize).filter(|r| r.name.starts_with('('))?;
        Some(r.fields.iter().map(|f| f.ty.clone()).collect())
    }

    /// Formats a resolved type back into `.otalk` source syntax.
    pub fn show(&self, t: &Type) -> String {
        match t {
            Type::Int => "Int".into(),
            Type::Num => "Num".into(),
            Type::Text => "Text".into(),
            Type::Bool => "Bool".into(),
            Type::Time => "Time".into(),
            Type::Date => "Date".into(),
            Type::Duration => "Duration".into(),
            Type::Color => "Color".into(),
            Type::Picture => "Picture".into(),
            Type::File => "File".into(),
            Type::Json => "Json".into(),
            Type::Nothing => "Nothing".into(),
            Type::View => "View".into(),
            Type::Never => "nothing".into(),
            Type::Missing => "none".into(),
            Type::Unknown => "?".into(),
            Type::List(t) => format!("List<{}>", self.show(t)),
            Type::Map(k, v) => format!("Map<{}, {}>", self.show(k), self.show(v)),
            Type::Option(t) => format!("{}?", self.show(t)),
            Type::Record(i) => self.records[*i as usize].name.to_string(),
            Type::Enum(i) => self.enums[*i as usize].name.to_string(),
            Type::Id(i) => format!("Id<{}>", self.records[*i as usize].name),
            Type::Fn(p, r) => {
                let p: Vec<_> = p.iter().map(|t| self.show(t)).collect();
                format!("({}) -> {}", p.join(", "), self.show(r))
            }
            Type::Var(c) => c.to_string(),
        }
    }

    /// Returns true if values of type `t` can be persisted in `keep` storage.
    pub fn can_be_kept(&self, t: &Type) -> bool {
        fn go(types: &Types, t: &Type, seen: &mut Vec<Type>) -> bool {
            if seen.contains(t) {
                return true;
            }
            seen.push(t.clone());
            match t {
                Type::Fn(..) | Type::Nothing | Type::Never | Type::View => false,
                Type::List(t) | Type::Option(t) => go(types, t, seen),
                Type::Map(k, v) => go(types, k, seen) && go(types, v, seen),
                Type::Record(i) => {
                    let r = &types.records[*i as usize];
                    r.fields.iter().all(|f| go(types, &f.ty, seen))
                }
                Type::Enum(i) => types.enums[*i as usize].cases.iter().all(|(_, f)| f.iter().all(|f| go(types, &f.ty, seen))),
                _ => true,
            }
        }
        go(self, t, &mut Vec::new())
    }

    /// Canonical structural signature of `t`, used to detect private-storage schema changes across
    /// app versions.
    pub fn shape(&self, t: &Type) -> String {
        fn go(types: &Types, t: &Type, inside: &mut Vec<Type>, out: &mut String) {
            match t {
                Type::List(t) => {
                    out.push_str("List<");
                    go(types, t, inside, out);
                    out.push('>');
                }
                Type::Option(t) => {
                    go(types, t, inside, out);
                    out.push('?');
                }
                Type::Map(k, v) => {
                    out.push_str("Map<");
                    go(types, k, inside, out);
                    out.push(',');
                    go(types, v, inside, out);
                    out.push('>');
                }
                Type::Record(_) | Type::Enum(_) => {
                    if inside.contains(t) {
                        out.push_str(&types.show(t));
                        return;
                    }
                    inside.push(t.clone());
                    let fields = |f: &[Field], inside: &mut Vec<Type>, out: &mut String| {
                        for f in f {
                            out.push_str(&f.name);
                            out.push(':');
                            go(types, &f.ty, inside, out);
                            out.push(';');
                        }
                    };
                    match t {
                        Type::Record(i) => {
                            out.push('{');
                            fields(&types.records[*i as usize].fields, inside, out);
                            out.push('}');
                        }
                        Type::Enum(i) => {
                            out.push('(');
                            for (name, f) in &types.enums[*i as usize].cases {
                                out.push_str(name);
                                out.push('[');
                                fields(f, inside, out);
                                out.push(']');
                            }
                            out.push(')');
                        }
                        _ => {}
                    }
                    inside.pop();
                }
                _ => out.push_str(&types.show(t)),
            }
        }
        let mut out = String::new();
        go(self, t, &mut Vec::new(), &mut out);
        out
    }
}
