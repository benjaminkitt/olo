//! Values as they are stored and passed between apps.

use std::sync::Arc;

use otalk_lang::program::Program;
use otalk_lang::types::{Field, Type};
use serde_json::{Map as Object, Value as J};

use crate::host::Thing;
use crate::value::{Json, Key, Map, Src, Value, number};
use crate::vm::{LONGEST, Machine, Res, Vm, stop, too_much};
use crate::{text, time};

impl Vm {
    pub fn encode(&mut self, v: &Value, ty: &Type) -> Res<J> {
        self.charge_value(v, 0)?;
        Ok(self.to_json(v, ty))
    }

    pub fn to_json(&self, v: &Value, ty: &Type) -> J {
        let types = &self.program.types;
        let fields = |f: &[Field], l: &[Value]| -> Object<String, J> { f.iter().zip(l).map(|(f, v)| (f.name.to_string(), self.to_json(v, &f.ty))).collect() };
        match (v, ty) {
            (Value::None | Value::Taken | Value::Fn(_), _) => J::Null,
            (_, Type::Option(t)) => self.to_json(v, t),
            (Value::Bool(_, b), _) => J::Bool(*b),
            (Value::Int(_, n), _) => (*n).into(),
            (Value::Num(_, n), _) => number(if n.is_finite() { *n } else { 0.0 }),
            (Value::Time(_, n) | Value::Duration(_, n), _) => (*n).into(),
            (Value::Date(_, d), _) => time::iso_date(*d).into(),
            (Value::Color(c), _) => text::hex(*c).into(),
            (Value::Text(_, t) | Value::Id(_, t), _) => t.as_str().into(),
            (Value::File(..), _) => J::Null,
            (Value::Json(_, j), _) => j.plain(),
            (Value::List(_, l), Type::List(t)) => l.iter().map(|v| self.to_json(v, t)).collect(),
            (Value::Record(l), Type::Record(r)) => fields(&types.records[*r as usize].fields, l).into(),
            (Value::Case(_, c, l), Type::Enum(e)) => {
                let (name, f) = &types.enums[*e as usize].cases[*c as usize];
                match l {
                    None => name.to_string().into(),
                    Some(l) => {
                        let mut out = Object::new();
                        out.insert("case".into(), name.to_string().into());
                        out.extend(fields(f, l));
                        out.into()
                    }
                }
            }
            (Value::Map(_, m), Type::Map(k, t)) => {
                if matches!(**k, Type::Text | Type::Id(_)) {
                    m.iter().map(|(k, v)| (k.0.as_str().to_string(), self.to_json(v, t))).collect::<Object<_, _>>().into()
                } else {
                    m.iter().map(|(key, v)| J::Array(vec![self.to_json(&key.0, k), self.to_json(v, t)])).collect()
                }
            }
            _ => J::Null,
        }
    }

    /// Reject a stored value that no longer fits its declared type.
    pub fn decode(&mut self, j: &J, ty: &Type, src: Src) -> Res {
        self.decode_value(j, ty, src, false)
    }

    /// File access expires with the worker. A saved null can stand for
    /// an expired handle, but a caller cannot supply a new handle in JSON.
    pub fn decode_saved(&mut self, j: &J, ty: &Type, src: Src) -> Res {
        self.decode_value(j, ty, src, true)
    }

    fn decode_value(&mut self, j: &J, ty: &Type, src: Src, saved: bool) -> Res {
        let program = self.program.clone();
        self.charge_json(j)?;
        match self.read_value(&program, j, ty, src, saved)? {
            Some(v) => Ok(v),
            None => crate::vm::stop(format!("Expected a value of type {}.", program.types.show(ty))),
        }
    }

    pub(crate) fn read(&mut self, p: &Program, j: &J, ty: &Type, src: Src) -> Res<Option<Value>> {
        self.read_value(p, j, ty, src, false)
    }

    fn read_value(&mut self, p: &Program, j: &J, ty: &Type, src: Src, saved: bool) -> Res<Option<Value>> {
        self.spend(1)?;
        let expired = |t: &Type, value: &J| saved && *t == Type::File && value.is_null();
        Ok(Some(match (ty, j) {
            (Type::Json, j) => Value::Json(src, Arc::new(Json::new(j))),
            (Type::File, J::Null) if saved => empty(p, ty),
            (Type::Option(_), J::Null) => Value::None,
            (Type::Option(t), j) => return self.read_value(p, j, t, src, saved),
            (Type::Int, J::Number(n)) => Value::Int(
                src,
                match n.as_i64() {
                    Some(i) => i,
                    None => return Ok(None),
                },
            ),
            (Type::Num, J::Number(n)) => Value::Num(src, n.as_f64().unwrap_or(0.0)),
            (Type::Text, J::String(t)) => Value::Text(src, Arc::new(t.clone())),
            (Type::Bool, J::Bool(b)) => Value::Bool(src, *b),
            (Type::Time, J::Number(n)) => Value::Time(
                src,
                match n.as_i64() {
                    Some(i) => i,
                    None => return Ok(None),
                },
            ),
            (Type::Duration, J::Number(n)) => Value::Duration(
                src,
                match n.as_i64() {
                    Some(i) => i,
                    None => return Ok(None),
                },
            ),
            (Type::Date, J::String(t)) => match time::read_date(t) {
                Some(d) => Value::Date(src, d),
                None => return Ok(None),
            },
            (Type::Color, J::String(t)) => match text::read_color(t) {
                Some(c) => Value::Color(c),
                None => return Ok(None),
            },
            (Type::Id(_), J::String(t)) => Value::Id(src, Arc::new(t.clone())),
            (Type::List(t), J::Array(l)) => {
                let mut out = Vec::with_capacity(l.len());
                for j in l {
                    if expired(t, j) {
                        continue;
                    }
                    let Some(item) = self.read_value(p, j, t, src, saved)? else { return Ok(None) };
                    out.push(item);
                }
                Value::List(src, Arc::new(out))
            }
            (Type::Map(k, t), J::Object(o)) => {
                let mut out = Map::new();
                for (name, j) in o {
                    if expired(t, j) {
                        continue;
                    }
                    let key = self.read_value(p, &J::String(name.clone()), k, src, saved)?;
                    if let (Some(k), Some(v)) = (key, self.read_value(p, j, t, src, saved)?) {
                        if out.insert(Key(k), v).is_some() {
                            return Ok(None);
                        }
                    } else {
                        return Ok(None);
                    }
                }
                Value::Map(src, Arc::new(out))
            }
            (Type::Map(k, t), J::Array(l)) => {
                let mut out = Map::new();
                for pair in l {
                    let (Some(a), Some(b)) = (pair.get(0), pair.get(1)) else { return Ok(None) };
                    if expired(k, a) || expired(t, b) {
                        continue;
                    }
                    if let (Some(k), Some(v)) = (self.read_value(p, a, k, src, saved)?, self.read_value(p, b, t, src, saved)?) {
                        if out.insert(Key(k), v).is_some() {
                            return Ok(None);
                        }
                    } else {
                        return Ok(None);
                    }
                }
                Value::Map(src, Arc::new(out))
            }
            (Type::Record(r), J::Object(o)) => {
                let fields = &p.types.records[*r as usize].fields;
                Value::Record(Arc::new(self.fields(p, fields, |n| o.get(n), |_| src, saved)?))
            }
            (Type::Enum(e), J::String(name)) => {
                let cases = &p.types.enums[*e as usize].cases;
                match cases.iter().position(|(n, f)| **n == *name && f.is_empty()) {
                    Some(c) => Value::Case(*e, c as u16, None),
                    None => return Ok(None),
                }
            }
            (Type::Enum(e), J::Object(o)) => {
                let cases = &p.types.enums[*e as usize].cases;
                let name = o.get("case").and_then(J::as_str).unwrap_or_default();
                match cases.iter().position(|(n, _)| **n == *name) {
                    Some(c) => {
                        let l = self.fields(p, &cases[c].1, |n| o.get(n), |_| src, saved)?;
                        Value::Case(*e, c as u16, (!l.is_empty()).then(|| Arc::new(l)))
                    }
                    None => return Ok(None),
                }
            }
            _ => return Ok(None),
        }))
    }

    fn fields<'j>(&mut self, p: &Program, fields: &[Field], get: impl Fn(&str) -> Option<&'j J>, src: impl Fn(usize) -> Src, saved: bool) -> Res<Vec<Value>> {
        let mut out = Vec::with_capacity(fields.len());
        for (i, f) in fields.iter().enumerate() {
            let read = match get(&f.name) {
                Some(j) => match self.read_value(p, j, &f.ty, src(i), saved)? {
                    Some(value) => Some(value),
                    None => return crate::vm::stop(format!("Wrong type for field {}.", f.name)),
                },
                None => None,
            };
            out.push(match read {
                Some(v) => v,
                None => self.usual(p, f)?,
            });
        }
        Ok(out)
    }

    /// Compute a field's default value (calling its default initializer if any, else `empty`).
    fn usual(&mut self, p: &Program, f: &Field) -> Res {
        match f.default {
            Some(d) if d != u32::MAX => self.call_func(&mut Machine::default(), d, []),
            _ => Ok(empty(p, &f.ty)),
        }
    }

    /// Deserialize a shared data `Thing` into a record, tagging each field with its provenance
    /// source.
    pub fn thing(&mut self, kind: u16, t: &Thing) -> Res {
        if !t.body.is_object() {
            return stop("The provider supplied an invalid record.");
        }
        self.charge_json(&t.body)?;
        let p = self.program.clone();
        let record = &p.types.records[kind as usize];
        let marks: Vec<Src> = (0..record.declared()).map(|i| self.sources.of_field(kind, i)).collect();
        let mut l = self.fields(&p, &record.fields[..record.declared()], |n| t.body.get(n), |i| marks[i], false)?;
        l.push(Value::Id(0, Arc::new(t.id.to_string())));
        l.push(Value::bool(t.waiting));
        Ok(Value::record(l))
    }

    /// Serialize a record's declared fields to JSON for storage.
    pub fn thing_body(&mut self, kind: u16, v: &Value) -> Res<J> {
        self.charge_value(v, 0)?;
        let record = &self.program.types.records[kind as usize];
        let list = record.fields[..record.declared()].iter().zip(v.as_list());
        Ok(J::Object(list.map(|(f, v)| (f.name.to_string(), self.to_json(v, &f.ty))).collect()))
    }
}

/// Return the zero/default empty value for `ty`.
pub fn empty(p: &Program, ty: &Type) -> Value {
    match ty {
        Type::Int => Value::int(0),
        Type::Num => Value::num(0.0),
        Type::Text => Value::text(""),
        Type::Bool => Value::bool(false),
        Type::Time => Value::Time(0, 0),
        Type::Date => Value::Date(0, 0),
        Type::Duration => Value::Duration(0, 0),
        Type::Color => Value::Color(0xff),
        Type::File => Value::File(0, Arc::default()),
        Type::Id(_) => Value::Id(0, Arc::default()),
        Type::Json => Value::Json(0, Arc::new(Json::Null)),
        Type::List(_) => Value::list(vec![]),
        Type::Map(..) => Value::Map(0, Arc::default()),
        Type::Record(r) => Value::record(p.types.records[*r as usize].fields.iter().map(|f| empty(p, &f.ty)).collect()),
        Type::Enum(e) => {
            // Pick the first unit enum variant, or variant 0 if all variants carry fields.
            let cases = &p.types.enums[*e as usize].cases;
            let c = cases.iter().position(|(_, f)| f.is_empty()).unwrap_or(0);
            let l: Vec<Value> = cases.get(c).map(|(_, f)| f.iter().map(|f| empty(p, &f.ty)).collect()).unwrap_or_default();
            Value::Case(*e, c as u16, (!l.is_empty()).then(|| Arc::new(l)))
        }
        _ => Value::None,
    }
}

impl Vm {
    pub fn charge_json(&mut self, j: &J) -> Res<()> {
        self.visit_json(j, 0)
    }

    fn visit_json(&mut self, j: &J, depth: usize) -> Res<()> {
        if depth > 48 {
            return too_much("The input nests too many collections.");
        }
        self.spend(1)?;
        self.charge(64)?;
        match j {
            J::String(s) => self.charge_string(s)?,
            J::Array(l) => {
                self.items(l.len())?;
                for v in l {
                    self.visit_json(v, depth + 1)?;
                }
            }
            J::Object(m) => {
                self.items(m.len())?;
                for (key, v) in m {
                    self.charge_string(key)?;
                    self.visit_json(v, depth + 1)?;
                }
            }
            _ => {}
        }
        Ok(())
    }

    fn charge_string(&mut self, t: &str) -> Res<()> {
        if t.len() > LONGEST {
            return too_much("The text exceeds the size limit.");
        }
        self.spend(t.len() / 16)?;
        self.charge(t.len() + 40)
    }

    /// Count every expanded reference before serializing a shared value.
    /// A list of references to the same large text can be cheap on the
    /// stack and too large to send to the host.
    pub fn charge_value(&mut self, v: &Value, depth: usize) -> Res<()> {
        if depth > 48 {
            return too_much("The value nests too many collections.");
        }
        self.spend(1)?;
        self.charge(48)?;
        match v {
            Value::Text(_, s) | Value::Id(_, s) => self.charge_string(s)?,
            Value::List(_, l) | Value::Record(l) | Value::Case(_, _, Some(l)) => {
                self.items(l.len())?;
                for item in l.iter() {
                    self.charge_value(item, depth + 1)?;
                }
            }
            Value::Map(_, m) => {
                self.items(m.len())?;
                for (k, v) in m.iter() {
                    self.charge_value(&k.0, depth + 1)?;
                    self.charge_value(v, depth + 1)?;
                }
            }
            Value::Json(_, j) => self.charge_dynamic(j, depth)?,
            Value::Num(_, n) if !n.is_finite() => return stop("The number is outside the supported range."),
            _ => {}
        }
        Ok(())
    }

    fn charge_dynamic(&mut self, j: &Json, depth: usize) -> Res<()> {
        if depth > 48 {
            return too_much("The JSON value nests too many collections.");
        }
        self.spend(1)?;
        self.charge(64)?;
        match j {
            Json::Text(t) => self.charge_string(t)?,
            Json::List(l) => {
                self.items(l.len())?;
                for v in l {
                    self.charge_dynamic(v, depth + 1)?;
                }
            }
            Json::Map(m) => {
                self.items(m.len())?;
                for (k, v) in m {
                    self.charge_string(k)?;
                    self.charge_dynamic(v, depth + 1)?;
                }
            }
            _ => {}
        }
        Ok(())
    }

    pub fn native_result(&mut self, v: &Value) -> Res<()> {
        match v {
            Value::List(_, l) => {
                self.items(l.len())?;
                self.charge(40 + l.len() * size_of::<Value>())
            }
            Value::Map(_, m) => {
                self.items(m.len())?;
                self.charge(100 + m.len() * 56)
            }
            Value::Text(_, t) => self.charge_string(t),
            Value::Json(_, j) => self.charge_dynamic(j, 0),
            _ => Ok(()),
        }
    }
}
