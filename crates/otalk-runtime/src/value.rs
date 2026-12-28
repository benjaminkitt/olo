//! Runtime values and the data sources that contributed to each one.
use std::cmp::Ordering;
use std::hash::{Hash, Hasher};
use std::sync::Arc;

use indexmap::IndexMap;
use otalk_lang::types::Types;

/// Taint bitmask with one bit per data source in the app.
pub type Src = u32;

pub type Map = IndexMap<Key, Value>;

#[derive(Clone, Default)]
pub enum Value {
    #[default]
    None,
    Bool(Src, bool),
    Int(Src, i64),
    Num(Src, f64),
    /// Milliseconds since 1970.
    Time(Src, i64),
    /// Days since 1970.
    Date(Src, i32),
    /// Milliseconds.
    Duration(Src, i64),
    /// Packed RGBA color (`0xRRGGBBAA`).
    Color(u32),
    Text(Src, Arc<String>),
    Json(Src, Arc<Json>),
    List(Src, Arc<Vec<Value>>),
    Map(Src, Arc<Map>),
    /// The fields of a record, in the order the code declares them.
    Record(Arc<Vec<Value>>),
    /// Which enum, which case, and its fields.
    Case(u16, u16, Option<Arc<Vec<Value>>>),
    Id(Src, Arc<String>),
    File(Src, Arc<String>),
    Fn(Arc<Closure>),
    /// Temporary placeholder while a value is moved out for in-place mutation.
    Taken,
}

pub struct Closure {
    pub func: u32,
    pub captured: Vec<Value>,
}

/// Dynamically typed JSON value.
#[derive(Debug, PartialEq)]
pub enum Json {
    Null,
    Bool(bool),
    Num(f64),
    Text(Arc<String>),
    List(Vec<Arc<Json>>),
    Map(IndexMap<String, Arc<Json>>),
}

impl Json {
    pub fn new(v: &serde_json::Value) -> Json {
        use serde_json::Value as J;
        match v {
            J::Null => Json::Null,
            J::Bool(b) => Json::Bool(*b),
            J::Number(n) => Json::Num(n.as_f64().unwrap_or(0.0)),
            J::String(s) => Json::Text(Arc::new(s.clone())),
            J::Array(a) => Json::List(a.iter().map(|v| Arc::new(Json::new(v))).collect()),
            J::Object(m) => Json::Map(m.iter().map(|(k, v)| (k.clone(), Arc::new(Json::new(v)))).collect()),
        }
    }

    pub fn plain(&self) -> serde_json::Value {
        use serde_json::Value as J;
        match self {
            Json::Null => J::Null,
            Json::Bool(b) => J::Bool(*b),
            Json::Num(n) => number(*n),
            Json::Text(s) => J::String(s.to_string()),
            Json::List(l) => J::Array(l.iter().map(|v| v.plain()).collect()),
            Json::Map(m) => J::Object(m.iter().map(|(k, v)| (k.clone(), v.plain())).collect()),
        }
    }
}

/// Convert an `f64` to a JSON number, writing safe whole numbers as integers.
pub fn number(n: f64) -> serde_json::Value {
    if n.fract() == 0.0 && n.abs() < 9e15 { (n as i64).into() } else { n.into() }
}

impl Value {
    pub fn text(t: impl Into<String>) -> Value {
        Value::Text(0, Arc::new(t.into()))
    }
    pub fn int(n: i64) -> Value {
        Value::Int(0, n)
    }
    pub fn num(n: f64) -> Value {
        Value::Num(0, n)
    }
    pub fn bool(b: bool) -> Value {
        Value::Bool(0, b)
    }
    pub fn list(l: Vec<Value>) -> Value {
        Value::List(0, Arc::new(l))
    }
    pub fn record(l: Vec<Value>) -> Value {
        Value::Record(Arc::new(l))
    }
    pub fn json(v: &serde_json::Value, src: Src) -> Value {
        Value::Json(src, Arc::new(Json::new(v)))
    }
    pub fn is_none(&self) -> bool {
        matches!(self, Value::None)
    }

    /// Return the direct taint bits on this value without recursing into children.
    pub fn src(&self) -> Src {
        match self {
            Value::Bool(s, _)
            | Value::Int(s, _)
            | Value::Num(s, _)
            | Value::Time(s, _)
            | Value::Date(s, _)
            | Value::Duration(s, _)
            | Value::Text(s, _)
            | Value::Json(s, _)
            | Value::List(s, _)
            | Value::Map(s, _)
            | Value::Id(s, _)
            | Value::File(s, _) => *s,
            _ => 0,
        }
    }

    /// Return the union of taint bits on this value and all nested values.
    pub fn all_src(&self) -> Src {
        let inside = |l: &[Value]| l.iter().fold(0, |s, v| s | v.all_src());
        self.src()
            | match self {
                Value::List(_, l) | Value::Record(l) | Value::Case(_, _, Some(l)) => inside(l),
                Value::Map(_, m) => m.iter().fold(0, |s, (k, v)| s | k.0.all_src() | v.all_src()),
                _ => 0,
            }
    }

    /// Add `more` taint bits to this value and all nested values.
    pub fn marked(self, more: Src) -> Value {
        if more == 0 {
            return self;
        }
        let all = |l: Arc<Vec<Value>>| {
            let l = Arc::try_unwrap(l).unwrap_or_else(|l| (*l).clone());
            Arc::new(l.into_iter().map(|v| v.marked(more)).collect::<Vec<_>>())
        };
        match self {
            Value::Bool(s, v) => Value::Bool(s | more, v),
            Value::Int(s, v) => Value::Int(s | more, v),
            Value::Num(s, v) => Value::Num(s | more, v),
            Value::Time(s, v) => Value::Time(s | more, v),
            Value::Date(s, v) => Value::Date(s | more, v),
            Value::Duration(s, v) => Value::Duration(s | more, v),
            Value::Text(s, v) => Value::Text(s | more, v),
            Value::Json(s, v) => Value::Json(s | more, v),
            Value::Id(s, v) => Value::Id(s | more, v),
            Value::File(s, v) => Value::File(s | more, v),
            Value::List(s, l) => Value::List(s | more, all(l)),
            Value::Record(l) => Value::Record(all(l)),
            Value::Case(e, c, Some(l)) => Value::Case(e, c, Some(all(l))),
            Value::Map(s, m) => {
                let m = m.iter().map(|(k, v)| (Key(k.0.clone().marked(more)), v.clone().marked(more))).collect();
                Value::Map(s | more, Arc::new(m))
            }
            v => v,
        }
    }

    pub fn as_int(&self) -> i64 {
        match self {
            Value::Int(_, v) | Value::Time(_, v) | Value::Duration(_, v) => *v,
            Value::Num(_, v) => *v as i64,
            Value::Date(_, v) => *v as i64,
            _ => 0,
        }
    }
    pub fn as_num(&self) -> f64 {
        match self {
            Value::Num(_, v) => *v,
            v => v.as_int() as f64,
        }
    }
    pub fn as_bool(&self) -> bool {
        matches!(self, Value::Bool(_, true))
    }
    pub fn as_str(&self) -> &str {
        match self {
            Value::Text(_, t) | Value::Id(_, t) => t,
            _ => "",
        }
    }
    pub fn as_list(&self) -> &[Value] {
        match self {
            Value::List(_, l) | Value::Record(l) => l,
            _ => &[],
        }
    }

    /// Fast pointer/value identity check without deep traversal; may return false for structurally
    /// equal values.
    pub fn is_same(&self, o: &Value) -> bool {
        match (self, o) {
            (Value::None, Value::None) => true,
            (Value::List(_, a), Value::List(_, b)) => Arc::ptr_eq(a, b),
            (Value::Record(a), Value::Record(b)) => Arc::ptr_eq(a, b),
            (Value::Map(_, a), Value::Map(_, b)) => Arc::ptr_eq(a, b),
            (Value::Json(_, a), Value::Json(_, b)) => Arc::ptr_eq(a, b),
            (Value::Fn(a), Value::Fn(b)) => Arc::ptr_eq(a, b),
            (Value::Case(e, a, None), Value::Case(f, b, None)) => a == b && e == f,
            (Value::Case(_, a, Some(x)), Value::Case(_, b, Some(y))) => a == b && Arc::ptr_eq(x, y),
            (Value::Text(_, a), Value::Text(_, b)) => Arc::ptr_eq(a, b) || (a.len() < 200 && a == b),
            (Value::List(..) | Value::Record(_) | Value::Map(..) | Value::Json(..), _) => false,
            (a, b) => a == b,
        }
    }

    /// Format a value for string interpolation.
    pub fn show(&self, types: &Types, out: &mut String) {
        use std::fmt::Write;
        match self {
            Value::Bool(_, b) => out.push_str(if *b { "yes" } else { "no" }),
            Value::Int(_, n) => write!(out, "{n}").expect("text"),
            Value::Num(_, n) => show_num(*n, out),
            Value::Time(_, t) => out.push_str(&crate::time::clock(*t)),
            Value::Date(_, d) => out.push_str(&crate::time::show_date(*d, "%a %-d %b")),
            Value::Duration(_, d) => out.push_str(&crate::time::show_duration(*d)),
            Value::Color(c) => out.push_str(&crate::text::hex(*c)),
            Value::Text(_, t) | Value::Id(_, t) => out.push_str(t),
            Value::File(_, f) => out.push_str(file_name(f)),
            Value::Case(e, c, _) => {
                let name = &types.enums[*e as usize].cases[*c as usize].0;
                out.push_str(&name.replace('_', " "));
            }
            Value::Json(_, j) => match &**j {
                Json::Text(t) => out.push_str(t),
                Json::Num(n) => show_num(*n, out),
                Json::Bool(b) => out.push_str(if *b { "true" } else { "false" }),
                Json::Null => {}
                j => out.push_str(&j.plain().to_string()),
            },
            _ => {}
        }
    }
}

pub fn file_name(path: &str) -> &str {
    path.rsplit('/').next().unwrap_or(path)
}

/// Format an `f64` cleanly (up to 6 decimal places, stripping trailing zeros and floating-point
/// noise).
pub fn show_num(n: f64, out: &mut String) {
    use std::fmt::Write;
    if n.is_nan() {
        out.push('?');
    } else if n.is_infinite() {
        out.push_str(if n > 0.0 { "∞" } else { "-∞" });
    } else if n.abs() >= 1e15 {
        write!(out, "{n}").expect("text");
    } else {
        let from = out.len();
        write!(out, "{n:.6}").expect("text");
        while out.ends_with('0') {
            out.pop();
        }
        if out.ends_with('.') {
            out.pop();
        }
        if &out[from..] == "-0" {
            out.truncate(from);
            out.push('0');
        }
    }
}

impl PartialEq for Value {
    fn eq(&self, o: &Value) -> bool {
        match (self, o) {
            (Value::None, Value::None) | (Value::Taken, Value::Taken) => true,
            (Value::Bool(_, a), Value::Bool(_, b)) => a == b,
            (Value::Int(_, a), Value::Int(_, b)) => a == b,
            (Value::Num(_, a), Value::Num(_, b)) => a == b,
            (Value::Int(_, a), Value::Num(_, b)) | (Value::Num(_, b), Value::Int(_, a)) => *a as f64 == *b,
            (Value::Time(_, a), Value::Time(_, b)) | (Value::Duration(_, a), Value::Duration(_, b)) => a == b,
            (Value::Date(_, a), Value::Date(_, b)) => a == b,
            (Value::Color(a), Value::Color(b)) => a == b,
            (Value::Text(_, a), Value::Text(_, b)) | (Value::Id(_, a), Value::Id(_, b)) | (Value::File(_, a), Value::File(_, b)) => a == b,
            (Value::Json(_, a), Value::Json(_, b)) => a == b,
            (Value::List(_, a), Value::List(_, b)) | (Value::Record(a), Value::Record(b)) => Arc::ptr_eq(a, b) || a == b,
            (Value::Map(_, a), Value::Map(_, b)) => Arc::ptr_eq(a, b) || (a.len() == b.len() && a.iter().all(|(k, v)| b.get(k) == Some(v))),
            (Value::Case(_, a, x), Value::Case(_, b, y)) => a == b && x == y,
            (Value::Fn(a), Value::Fn(b)) => Arc::ptr_eq(a, b),
            _ => false,
        }
    }
}

impl std::fmt::Debug for Value {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Value::None => f.write_str("none"),
            Value::Bool(_, b) => write!(f, "{b}"),
            Value::Int(_, n) => write!(f, "{n}"),
            Value::Num(_, n) => write!(f, "{n:?}"),
            Value::Time(_, n) => write!(f, "time {n}"),
            Value::Date(_, n) => write!(f, "date {n}"),
            Value::Duration(_, n) => write!(f, "{n}ms"),
            Value::Color(c) => write!(f, "#{c:08x}"),
            Value::Text(_, t) => write!(f, "{t:?}"),
            Value::Id(_, t) => write!(f, "id {t}"),
            Value::File(_, t) => write!(f, "file {t}"),
            Value::Json(_, j) => write!(f, "{}", j.plain()),
            Value::List(_, l) => f.debug_list().entries(l.iter()).finish(),
            Value::Record(l) => {
                f.write_str("{")?;
                for (i, v) in l.iter().enumerate() {
                    write!(f, "{}{v:?}", if i > 0 { ", " } else { "" })?;
                }
                f.write_str("}")
            }
            Value::Map(_, m) => f.debug_map().entries(m.iter().map(|(k, v)| (&k.0, v))).finish(),
            Value::Case(_, c, None) => write!(f, ".{c}"),
            Value::Case(_, c, Some(l)) => write!(f, ".{c}{:?}", l),
            Value::Fn(c) => write!(f, "fn {}", c.func),
            Value::Taken => f.write_str("taken"),
        }
    }
}

/// Which of two values comes first when sorting.
pub fn order(a: &Value, b: &Value) -> Ordering {
    match (a, b) {
        (Value::Text(_, a), Value::Text(_, b)) => order_texts(a, b),
        (Value::Num(..), Value::Int(..) | Value::Num(..)) | (Value::Int(..), Value::Num(..)) => a.as_num().total_cmp(&b.as_num()),
        (Value::Bool(_, a), Value::Bool(_, b)) => a.cmp(b),
        (Value::List(_, a), Value::List(_, b)) | (Value::Record(a), Value::Record(b)) => {
            for (x, y) in a.iter().zip(b.iter()) {
                let o = order(x, y);
                if o != Ordering::Equal {
                    return o;
                }
            }
            a.len().cmp(&b.len())
        }
        (Value::Case(_, a, _), Value::Case(_, b, _)) => a.cmp(b),
        // `None` sorts after all non-`None` values.
        (Value::None, Value::None) => Ordering::Equal,
        (Value::None, _) => Ordering::Greater,
        (_, Value::None) => Ordering::Less,
        _ => a.as_int().cmp(&b.as_int()),
    }
}

/// Case-insensitive string ordering, breaking ties case-sensitively.
fn order_texts(a: &str, b: &str) -> Ordering {
    let low = |s: &str| s.chars().flat_map(char::to_lowercase).collect::<Vec<_>>();
    if a.is_ascii() && b.is_ascii() {
        let o = a.bytes().map(|c| c.to_ascii_lowercase()).cmp(b.bytes().map(|c| c.to_ascii_lowercase()));
        return o.then_with(|| a.cmp(b));
    }
    low(a).cmp(&low(b)).then_with(|| a.cmp(b))
}

/// Hashable wrapper around `Value` for map keys.
#[derive(Clone, Debug, PartialEq)]
pub struct Key(pub Value);

impl Eq for Key {}

impl Hash for Key {
    fn hash<H: Hasher>(&self, h: &mut H) {
        match &self.0 {
            Value::Bool(_, b) => b.hash(h),
            Value::Int(_, n) => (*n as f64).to_bits().hash(h),
            Value::Num(_, n) => (if *n == 0.0 { 0.0 } else { *n }).to_bits().hash(h),
            Value::Time(_, n) | Value::Duration(_, n) => n.hash(h),
            Value::Date(_, n) => n.hash(h),
            Value::Color(n) => n.hash(h),
            Value::Text(_, t) | Value::Id(_, t) | Value::File(_, t) => t.hash(h),
            Value::Case(_, c, l) => {
                c.hash(h);
                for v in l.iter().flat_map(|l| l.iter()) {
                    Key(v.clone()).hash(h);
                }
            }
            Value::List(_, l) | Value::Record(l) => {
                for v in l.iter() {
                    Key(v.clone()).hash(h);
                }
            }
            _ => 0.hash(h),
        }
    }
}

/// Estimates heap memory used by `Value`s, counting shared `Arc` allocations only once.
#[derive(Default)]
pub struct Weight {
    seen: std::collections::HashSet<usize>,
    pub bytes: usize,
}

impl Weight {
    pub fn add(&mut self, v: &Value) {
        match v {
            Value::Text(_, t) | Value::Id(_, t) | Value::File(_, t) => {
                if self.first(Arc::as_ptr(t) as usize) {
                    self.bytes += t.capacity() + 40;
                }
            }
            Value::List(_, l) | Value::Record(l) | Value::Case(_, _, Some(l)) => {
                if self.first(Arc::as_ptr(l) as usize) {
                    self.bytes += l.capacity() * size_of::<Value>() + 40;
                    l.iter().for_each(|v| self.add(v));
                }
            }
            Value::Map(_, m) => {
                if self.first(Arc::as_ptr(m) as usize) {
                    self.bytes += m.capacity() * 56 + 100;
                    for (k, v) in m.iter() {
                        self.add(&k.0);
                        self.add(v);
                    }
                }
            }
            Value::Fn(c) => {
                if self.first(Arc::as_ptr(c) as usize) {
                    self.bytes += 48 + c.captured.len() * size_of::<Value>();
                    c.captured.iter().for_each(|v| self.add(v));
                }
            }
            Value::Json(_, j) => self.json(j),
            _ => {}
        }
    }
    fn first(&mut self, at: usize) -> bool {
        self.seen.insert(at)
    }
    fn json(&mut self, j: &Arc<Json>) {
        if self.first(Arc::as_ptr(j) as usize) {
            self.bytes += 48;
            match &**j {
                Json::Text(t) => self.bytes += t.capacity(),
                Json::List(l) => l.iter().for_each(|j| self.json(j)),
                Json::Map(m) => m.iter().for_each(|(k, j)| {
                    self.bytes += k.capacity() + 48;
                    self.json(j);
                }),
                _ => {}
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn values_are_small() {
        assert_eq!(size_of::<Value>(), 16);
    }

    #[test]
    fn numbers_read_well() {
        let show = |n: f64| {
            let mut s = String::new();
            show_num(n, &mut s);
            s
        };
        assert_eq!(show(0.1 + 0.2), "0.3");
        assert_eq!(show(5.0), "5");
        assert_eq!(show(-0.0), "0");
        assert_eq!(show(100.0), "100");
        assert_eq!(show(2.50), "2.5");
        assert_eq!(show(1.0 / 3.0), "0.333333");
    }

    #[test]
    fn marks_spread() {
        let v = Value::list(vec![Value::int(1), Value::record(vec![Value::text("a")])]).marked(4);
        assert_eq!(v.all_src(), 4);
        assert_eq!(v.as_list()[1].as_list()[0].src(), 4);
    }

    #[test]
    fn names_sort_like_in_a_list_of_names() {
        let mut l = vec!["jonas", "Priya", "Ben", "anna", "Anna"];
        l.sort_by(|a, b| order_texts(a, b));
        assert_eq!(l, ["Anna", "anna", "Ben", "jonas", "Priya"]);
    }

    #[test]
    fn keys_of_equal_numbers_match() {
        let mut m = Map::new();
        m.insert(Key(Value::int(2)), Value::int(1));
        assert_eq!(m.get(&Key(Value::num(2.0))), Some(&Value::int(1)));
    }
}
