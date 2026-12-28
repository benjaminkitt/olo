//! Built-in functions for the language and the native view description.

mod expression;

use std::cmp::Ordering;
use std::sync::Arc;

use otalk_lang::{ast::Sort, library::Entry, types::Type};

use crate::host::Effect;
use crate::value::{Json, Key, Map, Value, file_name, order};
use crate::vm::{LONGEST, Machine, Res, Vm, calculate, stop, too_much};
use crate::{text, time};

pub type Native = fn(&mut Vm, &mut Machine, &mut [Value]) -> Res;
/// Mutates a value in place, returning `(result, step_cost)`.
pub type Change = fn(&mut Value, &mut [Value]) -> Res<(Value, usize)>;

/// Runtime metadata and function pointers for a single standard-library entry.
pub struct Known {
    pub run: Native,
    pub change: Change,
    /// True if this call suspends execution (a task wait or a check action).
    pub waits: bool,
    pub calls_back: bool,
    pub gives: bool,

    pub check: bool,
    pub outside: bool,
}

impl Known {
    pub fn new(e: &Entry) -> Self {
        Self {
            run: find(&e.key).unwrap_or(|_, _, _| stop("This host does not support that operation.")),
            change: change(&e.key).unwrap_or(|_, _| stop("This value does not support that change.")),
            waits: matches!(e.sort, Sort::Task | Sort::Check),
            check: e.sort == Sort::Check,
            calls_back: e.changes && e.params.iter().any(|p| matches!(p.ty, Type::Fn(..))),
            gives: e.result != Type::Nothing,
            outside: matches!(e.on, Some(Type::List(_) | Type::Map(..))),
        }
    }
}
fn take(a: &mut [Value], i: usize) -> Value {
    std::mem::take(&mut a[i])
}
fn list(v: Value) -> Vec<Value> {
    match v {
        Value::List(_, l) => Arc::try_unwrap(l).unwrap_or_else(|l| (*l).clone()),
        _ => Vec::new(),
    }
}
fn day(v: &Value) -> i32 {
    match v {
        Value::Date(_, d) => *d,
        _ => 0,
    }
}

/// Redraw a view at the start of the next local day, unless another
/// control already needs an earlier update.
pub(crate) fn wake_at_midnight(vm: &mut Vm, day: i32) {
    let left = (time::start_of(day + 1).saturating_sub(vm.now)).max(1000);
    vm.redraw_every = Some(vm.redraw_every.map_or(left, |e| e.min(left)));
}

fn num(f: fn(f64) -> f64, a: &[Value]) -> Res {
    Ok(Value::num(f(a[0].as_num())))
}
/// Convert an `f64` to an `Int` value (mapping `NaN` to 0).
fn whole(n: f64) -> Value {
    Value::int(if n.is_nan() { 0 } else { n as i64 })
}
fn count(n: i64) -> usize {
    n.clamp(0, LONGEST as i64 + 1) as usize
}
/// The part of a text from one character up to another.
fn slice(t: &str, from: i64, to: i64) -> String {
    let (from, to) = (count(from), count(to));
    if t.is_ascii() {
        let (from, to) = (from.min(t.len()), to.min(t.len()));
        return t[from..to.max(from)].to_string();
    }
    t.chars().skip(from).take(to.saturating_sub(from)).collect()
}
fn too_long<T>(what: &str) -> Res<T> {
    too_much(&format!("{what} got too long."))
}
fn json(v: &Value) -> Arc<Json> {
    match v {
        Value::Json(_, j) => j.clone(),
        _ => Arc::new(Json::Null),
    }
}
/// Drain values pushed above `from` on the VM stack into a `Value::List` (keeping them accounted
/// for in stack memory).
fn collected(m: &mut Machine, from: usize) -> Value {
    Value::list(m.stack.drain(from..).collect())
}
fn best(a: &mut [Value], want: Ordering) -> Res {
    let mut items = list(take(a, 0)).into_iter();
    let Some(mut best) = items.next() else { return Ok(Value::None) };
    for v in items {
        if order(&v, &best) == want {
            best = v;
        }
    }
    Ok(best)
}
fn best_by(vm: &mut Vm, m: &mut Machine, a: &mut [Value], want: Ordering) -> Res {
    let f = take(a, 1);
    let mut best: Option<(Value, Value)> = None;
    for v in a[0].as_list() {
        let k = vm.call(m, &f, [v.clone()])?;
        if best.as_ref().is_none_or(|(b, _)| order(&k, b) == want) {
            best = Some((k, v.clone()));
        }
    }
    Ok(best.map_or(Value::None, |b| b.1))
}
fn add_up(items: impl Iterator<Item = Value>) -> Res {
    let mut sum = Value::int(0);
    for v in items {
        let op = if matches!((&sum, &v), (Value::Int(..), Value::Int(..))) { otalk_lang::emit::Bin::AddI } else { otalk_lang::emit::Bin::AddN };
        sum = match (&sum, &v) {
            (Value::Int(a, n), Value::Duration(b, d)) | (Value::Duration(a, n), Value::Duration(b, d)) => Value::Duration(a | b, n.saturating_add(*d)),
            _ => calculate(op, sum, v, &mut 0)?,
        };
    }
    Ok(sum)
}
fn position(vm: &mut Vm, m: &mut Machine, a: &[Value]) -> Res<Option<usize>> {
    for (i, v) in a[0].as_list().iter().enumerate() {
        if vm.call(m, &a[1], [v.clone()])?.as_bool() {
            return Ok(Some(i));
        }
    }
    Ok(None)
}
fn maybe_int(i: Option<usize>) -> Res {
    Ok(i.map_or(Value::None, |i| Value::int(i as i64)))
}

fn calculate_expression(vm: &mut Vm, args: &[Value], report_error: bool) -> Res {
    let text = args[0].as_str();
    if text.len() <= expression::MAX_BYTES {
        // Allow for characters, tokens, copied names and a formatted result.
        // Each factorial can multiply at most 170 factors before overflow.
        vm.charge(256 + text.len() * 96)?;
        let factorials = text.bytes().filter(|&b| b == b'!').count();
        vm.spend(32 + text.len() * 6 + factorials * 170)?;
    }
    let reply = match expression::eval(text, args[1].as_bool()) {
        Ok(value) if !report_error => expression::format(value),
        Err(error) if report_error => error,
        _ => String::new(),
    };
    Ok(Value::text(reply))
}

pub fn find(key: &str) -> Option<Native> {
    let f: Native = match key {
        // Numbers
        "min" => |_, _, a| Ok(take(a, if order(&a[0], &a[1]).is_le() { 0 } else { 1 })),
        "max" => |_, _, a| Ok(take(a, if order(&a[0], &a[1]).is_ge() { 0 } else { 1 })),
        "clamp" => |_, _, a| {
            let i = if order(&a[0], &a[1]).is_lt() {
                1
            } else if order(&a[0], &a[2]).is_gt() {
                2
            } else {
                0
            };
            Ok(take(a, i))
        },
        "abs" => |_, _, a| {
            Ok(match a[0] {
                Value::Int(_, n) => Value::int(n.saturating_abs()),
                Value::Duration(s, n) => Value::Duration(s, n.saturating_abs()),
                ref v => Value::num(v.as_num().abs()),
            })
        },
        "sign" => |_, _, a| {
            Ok(match a[0] {
                Value::Int(_, n) => Value::int(n.signum()),
                ref v if v.as_num() == 0.0 => Value::num(0.0),
                ref v => Value::num(v.as_num().signum()),
            })
        },
        "round" | "Num.round" => |_, _, a| Ok(whole(a[0].as_num().round())),
        "floor" | "Num.floor" => |_, _, a| Ok(whole(a[0].as_num().floor())),
        "ceil" | "Num.ceil" => |_, _, a| Ok(whole(a[0].as_num().ceil())),
        "sqrt" => |_, _, a| num(f64::sqrt, a),
        "pow" => |_, _, a| Ok(Value::num(a[0].as_num().powf(a[1].as_num()))),
        "exp" => |_, _, a| num(f64::exp, a),
        "log" => |_, _, a| num(f64::ln, a),
        "sin" => |_, _, a| num(f64::sin, a),
        "cos" => |_, _, a| num(f64::cos, a),
        "tan" => |_, _, a| num(f64::tan, a),
        "calculate_expression" => |vm, _, args| calculate_expression(vm, args, false),
        "expression_error" => |vm, _, args| calculate_expression(vm, args, true),
        "atan2" => |_, _, a| Ok(Value::num(a[0].as_num().atan2(a[1].as_num()))),
        "mix" => |_, _, a| {
            let (x, y) = (a[0].as_num(), a[1].as_num());
            Ok(Value::num(x + (y - x) * a[2].as_num()))
        },
        "pi" => |_, _, _| Ok(Value::num(std::f64::consts::PI)),
        "plural" => |_, _, a| Ok(Value::text(text::plural(a[0].as_int(), a[1].as_str(), a[2].as_str()))),
        "Int.and" => |_, _, a| Ok(Value::int(a[0].as_int() & a[1].as_int())),
        "Int.or" => |_, _, a| Ok(Value::int(a[0].as_int() | a[1].as_int())),
        "Int.xor" => |_, _, a| Ok(Value::int(a[0].as_int() ^ a[1].as_int())),
        "Int.shifted" => |_, _, a| {
            let (n, by) = (a[0].as_int(), a[1].as_int().clamp(-64, 64));
            let far = by.unsigned_abs() as u32;
            // Arithmetic right shift preserves the sign bit for negative numbers.
            Ok(Value::int(if by >= 0 { n.checked_shl(far).unwrap_or(0) } else { n.checked_shr(far).unwrap_or(if n < 0 { -1 } else { 0 }) }))
        },
        "Int.written" => |_, _, a| {
            let (n, base) = (a[0].as_int(), a[1].as_int().clamp(2, 36) as u64);
            let (mut left, mut out) = (n.unsigned_abs(), Vec::new());
            loop {
                out.push(char::from_digit((left % base) as u32, base as u32).expect("a digit"));
                left /= base;
                if left == 0 {
                    break;
                }
            }
            if n < 0 {
                out.push('-');
            }
            Ok(Value::text(out.into_iter().rev().collect::<String>()))
        },
        "Text.int_in" => |_, _, a| {
            let base = a[1].as_int().clamp(2, 36) as u32;
            Ok(i64::from_str_radix(a[0].as_str().trim(), base).map_or(Value::None, Value::int))
        },
        "Int.words" => |_, _, a| Ok(Value::text(text::in_words(a[0].as_int()))),
        "Num.fixed" => |_, _, a| {
            let s = format!("{:.*}", a[1].as_int().clamp(0, 12) as usize, a[0].as_num());
            let zero = s.starts_with('-') && s.chars().all(|c| matches!(c, '-' | '0' | '.'));
            Ok(Value::text(if zero { s[1..].to_string() } else { s }))
        },

        // Texts
        "Text.count" => |_, _, a| Ok(Value::int(a[0].as_str().chars().count() as i64)),
        "Text.is_empty" => |_, _, a| Ok(Value::bool(a[0].as_str().is_empty())),
        "Text.upper" => |_, _, a| Ok(Value::text(a[0].as_str().to_uppercase())),
        "Text.lower" => |_, _, a| Ok(Value::text(a[0].as_str().to_lowercase())),
        "Text.capitalized" => |_, _, a| Ok(Value::text(text::capitalized(a[0].as_str()))),
        "Text.from_html" => |vm, _, a| {
            vm.spend(a[0].as_str().len() / 16)?;
            let (t, as_is) = (a[0].as_str(), a[1].as_bool());
            Ok(Value::text(if as_is { crate::html::decoded(t) } else { crate::html::plain(t) }))
        },
        "Text.to_address" => |vm, _, a| {
            vm.spend(a[0].as_str().len() / 4)?;
            Ok(Value::text(crate::html::to_address(a[0].as_str())))
        },
        "Text.from_address" => |vm, _, a| {
            vm.spend(a[0].as_str().len() / 16)?;
            Ok(Value::text(crate::html::from_address(a[0].as_str())))
        },
        "Text.trim" => |_, _, a| Ok(Value::text(a[0].as_str().trim())),
        "Text.lines" => |vm, _, a| {
            vm.items(a[0].as_str().lines().count())?;
            let l: Vec<Value> = a[0].as_str().lines().map(Value::text).collect();
            vm.spend(l.len())?;
            Ok(Value::list(l))
        },
        "Text.chars" => |vm, _, a| {
            vm.items(a[0].as_str().chars().count())?;
            let l: Vec<Value> = a[0].as_str().chars().map(Value::text).collect();
            vm.spend(l.len() * 2)?;
            Ok(Value::list(l))
        },
        "Text.split" => |vm, _, a| {
            let (t, by) = (a[0].as_str(), a[1].as_str());
            if !by.is_empty() {
                vm.items(t.split(by).count())?;
            }
            let l: Vec<Value> = if by.is_empty() { vec![Value::text(t)] } else { t.split(by).map(Value::text).collect() };
            vm.spend(l.len() * 2)?;
            Ok(Value::list(l))
        },
        "Text.csv" => |vm, _, a| {
            vm.spend(a[0].as_str().len() / 4)?;
            let fields = a[0].as_str().bytes().filter(|b| matches!(b, b',' | b'\n' | b'\t' | b';')).count() + 1;
            vm.items(fields)?;
            vm.charge(fields * 80)?;
            let row = |r: Vec<String>| Value::list(r.into_iter().map(Value::text).collect());
            Ok(Value::list(crate::csv::read(a[0].as_str()).into_iter().map(row).collect()).marked(a[0].src()))
        },
        "csv_text" => |vm, _, a| {
            let mut size = 0usize;
            for row in a[0].as_list() {
                for field in row.as_list() {
                    size = size.saturating_add(field.as_str().len() * 2 + 3 + a[1].as_str().len());
                    if size > LONGEST {
                        return too_much("The table would exceed the text limit.");
                    }
                }
            }
            let rows = a[0].as_list().iter().map(|r| r.as_list().iter().map(|f| f.as_str()).collect());
            let text = crate::csv::write(rows, a[1].as_str());
            vm.spend(text.len() / 4)?;
            Ok(Value::Text(a[0].all_src(), Arc::new(text)))
        },
        "Text.contains" => |_, _, a| Ok(Value::bool(a[0].as_str().contains(a[1].as_str()))),
        "Text.starts_with" => |_, _, a| Ok(Value::bool(a[0].as_str().starts_with(a[1].as_str()))),
        "Text.ends_with" => |_, _, a| Ok(Value::bool(a[0].as_str().ends_with(a[1].as_str()))),
        "Text.index_of" => |_, _, a| {
            let t = a[0].as_str();
            maybe_int(t.find(a[1].as_str()).map(|i| t[..i].chars().count()))
        },
        "Text.replace" => |vm, m, a| {
            let (t, old, new) = (a[0].as_str(), a[1].as_str(), a[2].as_str());
            if old.is_empty() {
                return Ok(Value::text(t));
            }
            if t.matches(old).count() * new.len() > LONGEST {
                return too_long("A text");
            }
            let s = t.replace(old, new);
            vm.grow(m, s.len())?;
            Ok(Value::text(s))
        },
        "Text.slice" => |_, _, a| Ok(Value::text(slice(a[0].as_str(), a[1].as_int(), a[2].as_int()))),
        "Text.take" => |_, _, a| Ok(Value::text(slice(a[0].as_str(), 0, a[1].as_int()))),
        "Text.drop" => |_, _, a| Ok(Value::text(slice(a[0].as_str(), a[1].as_int(), i64::MAX))),
        "Text.repeated" => |vm, m, a| {
            let (t, n) = (a[0].as_str(), count(a[1].as_int()));
            if t.len().saturating_mul(n) > LONGEST {
                return too_long("A text");
            }
            vm.grow(m, t.len() * n)?;
            Ok(Value::text(t.repeat(n)))
        },
        "Text.pad" => |_, _, a| {
            let (t, width, with) = (a[0].as_str(), count(a[1].as_int()).min(10_000), a[2].as_str());
            let missing = width.saturating_sub(t.chars().count());
            let mut s: String = with.chars().cycle().take(if with.is_empty() { 0 } else { missing }).collect();
            s.push_str(t);
            Ok(Value::text(s))
        },
        "Text.int" => |_, _, a| {
            let n = text::read_num(a[0].as_str()).filter(|n| n.fract() == 0.0);
            Ok(n.map_or(Value::None, whole))
        },
        "Text.num" => |_, _, a| Ok(text::read_num(a[0].as_str()).map_or(Value::None, Value::num)),
        "Text.json" => |vm, m, a| {
            let t = a[0].as_str();
            vm.spend(t.len() / 4)?;
            vm.grow(m, t.len() * 3)?;
            Ok(Value::json(&serde_json::from_str(t).unwrap_or_default(), 0))
        },

        // Lists
        "List.count" => |_, _, a| Ok(Value::int(a[0].as_list().len() as i64)),
        "List.is_empty" => |_, _, a| Ok(Value::bool(a[0].as_list().is_empty())),
        "List.first" => |_, _, a| Ok(a[0].as_list().first().cloned().unwrap_or_default()),
        "List.last" => |_, _, a| Ok(a[0].as_list().last().cloned().unwrap_or_default()),
        "List.get" => |_, _, a| {
            let i = usize::try_from(a[1].as_int()).ok();
            Ok(i.and_then(|i| a[0].as_list().get(i)).cloned().unwrap_or_default())
        },
        "List.contains" => |vm, _, a| {
            vm.spend(a[0].as_list().len())?;
            Ok(Value::bool(a[0].as_list().contains(&a[1])))
        },
        "List.index_of" => |vm, _, a| {
            vm.spend(a[0].as_list().len())?;
            maybe_int(a[0].as_list().iter().position(|v| *v == a[1]))
        },
        "List.map" => |vm, m, a| {
            let from = m.stack.len();
            for v in a[0].as_list() {
                let v = vm.call(m, &a[1], [v.clone()])?;
                m.stack.push(v);
            }
            Ok(collected(m, from))
        },
        "List.flat_map" => |vm, m, a| {
            let from = m.stack.len();
            for v in a[0].as_list() {
                let more = vm.call(m, &a[1], [v.clone()])?;
                vm.grow(m, more.as_list().len() * 16)?;
                m.stack.extend(more.as_list().iter().cloned());
                if m.stack.len() - from > LONGEST {
                    return too_long("A list");
                }
            }
            Ok(collected(m, from))
        },
        "List.filter" => |vm, m, a| {
            let from = m.stack.len();
            for v in a[0].as_list() {
                if vm.call(m, &a[1], [v.clone()])?.as_bool() {
                    m.stack.push(v.clone());
                }
            }
            Ok(collected(m, from))
        },
        "List.find" => |vm, m, a| {
            let i = position(vm, m, a)?;
            Ok(i.map_or(Value::None, |i| a[0].as_list()[i].clone()))
        },
        "List.position" => |vm, m, a| maybe_int(position(vm, m, a)?),
        "List.any" => |vm, m, a| Ok(Value::bool(position(vm, m, a)?.is_some())),
        "List.count where" => |vm, m, a| {
            let mut n = 0;
            for v in a[0].as_list() {
                n += i64::from(vm.call(m, &a[1], [v.clone()])?.as_bool());
            }
            Ok(Value::int(n))
        },
        "List.all" => |vm, m, a| {
            for v in a[0].as_list() {
                if !vm.call(m, &a[1], [v.clone()])?.as_bool() {
                    return Ok(Value::bool(false));
                }
            }
            Ok(Value::bool(true))
        },
        "List.sorted" => |vm, _, a| {
            let mut l = list(take(a, 0));
            vm.spend(l.len() * 8)?;
            l.sort_by(order);
            Ok(Value::list(l))
        },
        "List.sorted by" => |vm, m, a| {
            let l = list(take(a, 0));
            let mut keyed = Vec::with_capacity(l.len());
            for v in l {
                keyed.push((vm.call(m, &a[1], [v.clone()])?, v));
            }
            vm.spend(keyed.len() * 8)?;
            keyed.sort_by(|a, b| order(&a.0, &b.0));
            Ok(Value::list(keyed.into_iter().map(|k| k.1).collect()))
        },
        "List.reversed" => |vm, _, a| {
            let mut l = list(take(a, 0));
            vm.spend(l.len())?;
            l.reverse();
            Ok(Value::list(l))
        },
        "List.min" => |_, _, a| best(a, Ordering::Less),
        "List.max" => |_, _, a| best(a, Ordering::Greater),
        "List.min by" => |vm, m, a| best_by(vm, m, a, Ordering::Less),
        "List.max by" => |vm, m, a| best_by(vm, m, a, Ordering::Greater),
        "List.sum" => |vm, _, a| {
            vm.spend(a[0].as_list().len())?;
            add_up(a[0].as_list().iter().cloned())
        },
        "List.sum of" => |vm, m, a| {
            let mut all = Vec::new();
            for v in a[0].as_list() {
                all.push(vm.call(m, &a[1], [v.clone()])?);
            }
            add_up(all.into_iter())
        },
        "List.join" => |vm, m, a| {
            let mut out = String::new();
            let mut src = 0;
            for (i, v) in a[0].as_list().iter().enumerate() {
                if i > 0 {
                    out.push_str(a[1].as_str());
                }
                v.show(&vm.program.types, &mut out);
                src |= v.src();
                if out.len() > LONGEST {
                    return too_long("A text");
                }
            }
            vm.spend(out.len() / 16 + a[0].as_list().len())?;
            vm.grow(m, out.len())?;
            Ok(Value::Text(src, Arc::new(out)))
        },
        "List.take" => |_, _, a| {
            let l = a[0].as_list();
            Ok(Value::list(l[..count(a[1].as_int()).min(l.len())].to_vec()))
        },
        "List.drop" => |_, _, a| {
            let l = a[0].as_list();
            Ok(Value::list(l[count(a[1].as_int()).min(l.len())..].to_vec()))
        },
        "List.slice" => |_, _, a| {
            let l = a[0].as_list();
            let from = count(a[1].as_int()).min(l.len());
            Ok(Value::list(l[from..count(a[2].as_int()).min(l.len()).max(from)].to_vec()))
        },
        "List.unique" => |vm, _, a| {
            vm.spend(a[0].as_list().len() * 2)?;
            let mut seen = std::collections::HashSet::new();
            let l = list(take(a, 0));
            Ok(Value::list(l.into_iter().filter(|v| seen.insert(Key(v.clone()))).collect()))
        },
        "List.chunks" => |vm, _, a| {
            let n = count(a[1].as_int()).max(1);
            vm.spend(a[0].as_list().len())?;
            Ok(Value::list(a[0].as_list().chunks(n).map(|c| Value::list(c.to_vec())).collect()))
        },
        "List.group" => |vm, m, a| {
            let mut groups: Vec<Vec<Value>> = Vec::new();
            let mut at: indexmap::IndexMap<Key, usize> = Default::default();
            for v in a[0].as_list() {
                let k = vm.call(m, &a[1], [v.clone()])?;
                let i = *at.entry(Key(k)).or_insert_with(|| {
                    groups.push(Vec::new());
                    groups.len() - 1
                });
                groups[i].push(v.clone());
            }
            let map: Map = at.into_keys().zip(groups.into_iter().map(Value::list)).collect();
            Ok(Value::Map(0, Arc::new(map)))
        },
        "List.reduce" => |vm, m, a| {
            let mut so_far = take(a, 1);
            for v in a[0].as_list() {
                so_far = vm.call(m, &a[2], [so_far, v.clone()])?;
            }
            Ok(so_far)
        },
        "List.with" => |vm, m, a| {
            let mut l = list(take(a, 0));
            vm.grow(m, l.len() * 16)?;
            vm.spend(l.len() / 8)?;
            l.push(take(a, 1));
            Ok(Value::list(l))
        },
        "filled" => |vm, m, a| {
            let n = count(a[0].as_int());
            vm.items(n)?;
            if n > LONGEST {
                return too_long("A list");
            }
            vm.spend(n)?;
            vm.grow(m, n * 16)?;
            Ok(Value::list(vec![take(a, 1); n]))
        },
        // Maps
        "Map.count" => |_, _, a| Ok(Value::int(map(&a[0]).map_or(0, |m| m.len()) as i64)),
        "Map.is_empty" => |_, _, a| Ok(Value::bool(map(&a[0]).is_none_or(|m| m.is_empty()))),
        "Map.keys" => |vm, _, a| {
            let l: Vec<Value> = map(&a[0]).into_iter().flat_map(|m| m.keys().map(|k| k.0.clone())).collect();
            vm.spend(l.len())?;
            Ok(Value::list(l))
        },
        "Map.values" => |vm, _, a| {
            let l: Vec<Value> = map(&a[0]).into_iter().flat_map(|m| m.values().cloned()).collect();
            vm.spend(l.len())?;
            Ok(Value::list(l))
        },
        "Map.filter" => |vm, m, a| {
            let Value::Map(src, all) = &a[0] else { return Ok(a[0].clone()) };
            let mut out = (**all).clone();
            vm.spend(out.len() / 4)?;
            let mut keep = Vec::with_capacity(out.len());
            for (k, v) in all.iter() {
                keep.push(vm.call(m, &a[1], [k.0.clone(), v.clone()])?.as_bool());
            }
            let mut keep = keep.into_iter();
            out.retain(|_, _| keep.next().unwrap_or(true));
            Ok(Value::Map(*src, Arc::new(out)))
        },
        "Map.contains" => |_, _, a| Ok(Value::bool(map(&a[0]).is_some_and(|m| m.contains_key(&Key(a[1].clone()))))),

        // Time
        "wake_time" => |vm, _, _| Ok(Value::Time(0, vm.wake_time.unwrap_or(vm.now).max(vm.now))),
        "now" => |vm, _, a| {
            let every = a[0].as_int().max(16);
            vm.redraw_every = Some(vm.redraw_every.map_or(every, |e| e.min(every)));
            Ok(Value::Time(0, vm.now))
        },
        "today" => |vm, _, _| {
            let d = time::date_of(vm.now);
            wake_at_midnight(vm, d);
            Ok(Value::Date(0, d))
        },
        "date" => |_, _, a| {
            let first = time::read_date(&format!("{:04}-01-01", a[0].as_int().clamp(1, 9998))).unwrap_or(0);
            Ok(Value::Date(0, time::plus(first, 0, a[1].as_int().saturating_sub(1), a[2].as_int().saturating_sub(1))))
        },
        "time" | "Date.at" => |_, _, a| Ok(Value::Time(0, time::at(day(&a[0]), a[1].as_int(), a[2].as_int()))),
        "Time.date" => |_, _, a| Ok(Value::Date(0, time::date_of(a[0].as_int()))),
        "Time.hour" => |_, _, a| Ok(Value::int(time::zoned(a[0].as_int()).hour() as i64)),
        "Time.minute" => |_, _, a| Ok(Value::int(time::zoned(a[0].as_int()).minute() as i64)),
        "Time.second" => |_, _, a| Ok(Value::int(time::zoned(a[0].as_int()).second() as i64)),
        "Time.clock" => |_, _, a| Ok(Value::text(time::clock(a[0].as_int()))),
        "Time.show" => |_, _, a| Ok(Value::text(time::show_in(a[0].as_int(), a[1].as_str(), a[2].as_str()))),
        "Time.iso" => |_, _, a| Ok(Value::text(time::iso(a[0].as_int()))),
        "Time.ago" => |vm, _, a| {
            vm.redraw_every = Some(vm.redraw_every.map_or(60_000, |e| e.min(60_000)));
            Ok(Value::text(time::ago(a[0].as_int(), vm.now)))
        },
        "Date.year" => |_, _, a| Ok(Value::int(time::date(day(&a[0])).year() as i64)),
        "Date.month" => |_, _, a| Ok(Value::int(time::date(day(&a[0])).month() as i64)),
        "Date.day" => |_, _, a| Ok(Value::int(time::date(day(&a[0])).day() as i64)),
        "Date.weekday" => |_, _, a| Ok(Value::int(time::weekday(day(&a[0])))),
        "Date.week" => |_, _, a| Ok(Value::int(time::week(day(&a[0])))),
        "Date.start" => |_, _, a| Ok(Value::Time(0, time::start_of(day(&a[0])))),
        "Date.end" => |_, _, a| Ok(Value::Time(0, time::start_of(day(&a[0]).saturating_add(1)))),
        "Date.month_start" => |_, _, a| Ok(Value::Date(0, time::days(time::date(day(&a[0])).first_of_month()))),
        "Date.days_in_month" => |_, _, a| Ok(Value::int(time::date(day(&a[0])).days_in_month() as i64)),
        "Date.plus" => |_, _, a| {
            let days = a[1].as_int().saturating_add(a[2].as_int().saturating_mul(7));
            Ok(Value::Date(0, time::plus(day(&a[0]), a[4].as_int(), a[3].as_int(), days)))
        },
        "Date.days_until" => |_, _, a| Ok(Value::int(day(&a[1]) as i64 - day(&a[0]) as i64)),
        "Date.show" => |_, _, a| Ok(Value::text(time::show_date(day(&a[0]), a[1].as_str()))),
        "Date.iso" => |_, _, a| Ok(Value::text(time::iso_date(day(&a[0])))),
        "Duration.days" => |_, _, a| Ok(Value::num(a[0].as_num() / 86_400_000.0)),
        "Duration.hours" => |_, _, a| Ok(Value::num(a[0].as_num() / 3_600_000.0)),
        "Duration.minutes" => |_, _, a| Ok(Value::num(a[0].as_num() / 60_000.0)),
        "Duration.seconds" => |_, _, a| Ok(Value::num(a[0].as_num() / 1000.0)),
        "Duration.words" => |_, _, a| Ok(Value::text(time::duration_in_words(a[0].as_int()))),
        "Duration.show" => |_, _, a| Ok(Value::text(time::show_duration(a[0].as_int()))),
        "Duration.clock" => |_, _, a| Ok(Value::text(time::duration_clock(a[0].as_int()))),
        "read_time" => |_, _, a| Ok(time::read_time(a[0].as_str()).map_or(Value::None, |t| Value::Time(0, t))),
        "read_date" => |_, _, a| Ok(time::read_date(a[0].as_str()).map_or(Value::None, |t| Value::Date(0, t))),
        "rgb" => |_, _, a| {
            let b = |v: &Value| (v.as_num().clamp(0.0, 1.0) * 255.0).round() as u8;
            Ok(Value::Color(u32::from_be_bytes([b(&a[0]), b(&a[1]), b(&a[2]), b(&a[3])])))
        },

        "hsl" => |_, _, a| {
            let h = a[0].as_num().rem_euclid(360.0) / 30.0;
            let l = a[2].as_num().clamp(0.0, 1.0);
            let amp = a[1].as_num().clamp(0.0, 1.0) * l.min(1.0 - l);
            let part = |offset: f64| {
                let k = (offset + h) % 12.0;
                byte(l - amp * (k - 3.0).min(9.0 - k).clamp(-1.0, 1.0))
            };
            Ok(Value::Color(u32::from_be_bytes([part(0.0), part(8.0), part(4.0), byte(a[3].as_num())])))
        },
        "Color.alpha" => |_, _, a| Ok(Value::Color(color(&a[0]) & !255 | byte(a[1].as_num()) as u32)),
        "Color.mix" => |_, _, a| {
            let x = color(&a[0]).to_be_bytes();
            let y = color(&a[1]).to_be_bytes();
            let part = a[2].as_num().clamp(0.0, 1.0);
            Ok(Value::Color(u32::from_be_bytes(std::array::from_fn(|i| (x[i] as f64 * (1.0 - part) + y[i] as f64 * part).round() as u8))))
        },
        "Color.hue" => |_, _, a| Ok(Value::num(hsl(&a[0]).0)),
        "Color.strong" => |_, _, a| Ok(Value::num(hsl(&a[0]).1)),
        "Color.bright" => |_, _, a| Ok(Value::num(hsl(&a[0]).2)),
        "Color.hex" => |_, _, a| Ok(Value::text(text::hex(color(&a[0])))),
        "read_color" => |_, _, a| Ok(text::read_color(a[0].as_str()).map_or(Value::None, Value::Color)),
        "theme.dark" => |vm, _, _| Ok(Value::bool(vm.dark)),
        "theme.scroll_bar" => |_, _, _| Ok(Value::num(14.0)),
        "theme.text" => |vm, _, _| vm.theme("text"),
        "theme.text2" => |vm, _, _| vm.theme("text2"),
        "theme.text3" => |vm, _, _| vm.theme("text3"),
        "theme.accent" => |vm, _, _| vm.theme("accent"),
        "theme.on_accent" => |vm, _, _| vm.theme("on_accent"),
        "theme.pane" => |vm, _, _| vm.theme("pane"),
        "theme.raised" => |vm, _, _| vm.theme("raised"),
        "theme.sunken" => |vm, _, _| vm.theme("sunken"),
        "theme.side" => |vm, _, _| vm.theme("side"),
        "theme.line" => |vm, _, _| vm.theme("line"),
        "theme.hover" => |vm, _, _| vm.theme("hover"),
        "theme.chosen" => |vm, _, _| vm.theme("chosen"),
        "theme.good" => |vm, _, _| vm.theme("good"),
        "theme.warn" => |vm, _, _| vm.theme("warn"),
        "theme.bad" => |vm, _, _| vm.theme("bad"),
        // Random
        "random.int" => |vm, _, a| {
            let (from, to) = (a[0].as_int(), a[1].as_int());
            let (from, to) = (from.min(to), from.max(to));
            let n = (to as i128 - from as i128 + 1).min(u64::MAX as i128) as u64;
            Ok(Value::int((from as i128 + vm.rng.below(n) as i128) as i64))
        },
        "random.num" => |vm, _, a| {
            let (from, to) = (a[0].as_num(), a[1].as_num());
            Ok(Value::num(from + (to - from) * vm.rng.share()))
        },
        "random.chance" => |vm, _, a| Ok(Value::bool(vm.rng.share() < a[0].as_num())),
        "random.pick" => |vm, _, a| {
            let l = a[0].as_list();
            let i = vm.rng.below(l.len() as u64) as usize;
            Ok(l.get(i).cloned().unwrap_or_default())
        },
        "random.shuffled" => |vm, _, a| {
            let mut l = list(take(a, 0));
            vm.spend(l.len())?;
            for i in (1..l.len()).rev() {
                l.swap(i, vm.rng.below(i as u64 + 1) as usize);
            }
            Ok(Value::list(l))
        },

        "window.width" => |vm, _, _| Ok(Value::num(vm.size.0)),
        "window.height" => |vm, _, _| Ok(Value::num(vm.size.1)),
        "window.narrow" => |vm, _, _| Ok(Value::bool(vm.size.0 < 440.0)),
        "window.short" => |vm, _, _| Ok(Value::bool(vm.size.1 < 340.0)),
        "window.compact" => |vm, _, _| Ok(Value::bool(vm.size.0 < 720.0 && vm.size.1 < 340.0)),
        "window.wide" => |vm, _, _| Ok(Value::bool(vm.size.0 >= 720.0)),
        "window.shallow" => |vm, _, _| Ok(Value::bool(vm.size.1 < 245.0)),
        "window.roomy" => |vm, _, _| Ok(Value::bool(vm.size.0 >= 630.0)),
        // JSON
        "Json.text" => |_, _, a| {
            Ok(match &*json(&a[0]) {
                Json::Text(t) => Value::Text(0, t.clone()),
                _ => Value::None,
            })
        },
        "Json.num" => |_, _, a| {
            Ok(match &*json(&a[0]) {
                Json::Num(n) => Value::num(*n),
                _ => Value::None,
            })
        },
        "Json.int" => |_, _, a| {
            Ok(match &*json(&a[0]) {
                Json::Num(n) if n.fract() == 0.0 => whole(*n),
                _ => Value::None,
            })
        },
        "Json.bool" => |_, _, a| {
            Ok(match &*json(&a[0]) {
                Json::Bool(b) => Value::bool(*b),
                _ => Value::None,
            })
        },
        "Json.list" => |vm, _, a| {
            Ok(match &*json(&a[0]) {
                Json::List(l) => {
                    vm.spend(l.len())?;
                    Value::list(l.iter().map(|j| Value::Json(0, j.clone())).collect())
                }
                _ => Value::list(vec![]),
            })
        },
        "Json.keys" => |vm, _, a| {
            Ok(match &*json(&a[0]) {
                Json::Map(m) => {
                    vm.spend(m.len())?;
                    Value::list(m.keys().map(|k| Value::text(k.clone())).collect())
                }
                _ => Value::list(vec![]),
            })
        },
        "Json.exists" => |_, _, a| Ok(Value::bool(*json(&a[0]) != Json::Null)),

        "keys.down" => |vm, _, a| Ok(Value::bool(vm.keys.contains(a[0].as_str()))),
        "keys.shown" => |_, _, a| Ok(take(a, 0)),
        "to_text" => |vm, _, a| {
            let ty = vm.program.told[a[1].as_int() as usize].clone();
            let j = vm.encode(&a[0], &ty)?;
            Ok(Value::Text(a[0].all_src(), Arc::new(j.to_string())))
        },
        "from_text" => |vm, _, a| {
            let p = vm.program.clone();
            let ty = &p.told[a[1].as_int() as usize];
            let Ok(j) = serde_json::from_str(a[0].as_str()) else { return Ok(Value::None) };
            vm.charge_json(&j)?;
            match vm.read(&p, &j, ty, a[0].src()) {
                Ok(v) => Ok(v.unwrap_or_default()),
                Err(e) if !e.limit => {
                    vm.interrupt()?;
                    Ok(Value::None)
                }
                Err(e) => Err(e),
            }
        },
        "File.name" => |_, _, a| match &a[0] {
            Value::File(s, name) => Ok(Value::Text(*s, Arc::new(file_name(name).into()))),
            _ => stop("This file handle is no longer valid."),
        },
        "choose_files" => |vm, m, _| {
            vm.may_write()?;
            vm.source(m)?;
            vm.choose_files = true;
            Ok(Value::None)
        },
        "tone" => |vm, _, a| vm.tone(a),
        "quiet" => |vm, _, _| vm.quiet(),
        "notify" => |vm, m, a| {
            let reason = a[1].as_str().trim();
            vm.effect(m, Effect::Notice(a[0].as_str().into()), (!reason.is_empty() && a[1].src() == 0).then(|| reason.to_string()))
        },
        "copy" => |vm, m, a| vm.effect(m, Effect::Copy(a[0].as_str().into()), None),
        "clipboard.put" => |vm, m, a| {
            let Some(first) = a[0].as_list().first() else { return stop("The clipboard needs text.") };
            if a[0].as_list().iter().skip(1).any(|v| !v.is_none() && (!v.as_list().is_empty() || !v.as_str().is_empty())) {
                return stop("This host copies only plain text.");
            }
            vm.effect(m, Effect::Copy(first.as_str().into()), None)
        },
        _ => return None,
    };
    Some(f)
}

fn color(value: &Value) -> u32 {
    match value {
        Value::Color(c) => *c,
        _ => 0,
    }
}
fn byte(unit: f64) -> u8 {
    (unit.clamp(0.0, 1.0) * 255.0).round() as u8
}
fn hsl(value: &Value) -> (f64, f64, f64) {
    let [r, g, b, _] = color(value).to_be_bytes().map(|c| c as f64 / 255.0);
    let (lo, hi) = (r.min(g).min(b), r.max(g).max(b));
    let (delta, light) = (hi - lo, (hi + lo) / 2.0);
    if delta == 0.0 {
        return (0.0, 0.0, light);
    }
    let hue = if hi == r {
        (g - b) / delta
    } else if hi == g {
        (b - r) / delta + 2.0
    } else {
        (r - g) / delta + 4.0
    };
    (hue.rem_euclid(6.0) * 60.0, delta / (1.0 - (2.0 * light - 1.0).abs()), light)
}

fn map(v: &Value) -> Option<&Map> {
    match v {
        Value::Map(_, m) => Some(m),
        _ => None,
    }
}

fn nothing(cost: usize) -> Res<(Value, usize)> {
    Ok((Value::None, cost))
}

/// Unwrap a `Value::List` for in-place mutation (cloning if shared).
fn mut_list(v: &mut Value) -> Res<&mut Vec<Value>> {
    match v {
        Value::List(_, l) => Ok(Arc::make_mut(l)),
        _ => stop("There is no list here to change."),
    }
}
pub fn change(key: &str) -> Option<Change> {
    let f: Change = match key {
        "List.add" => |v, a| {
            let l = mut_list(v)?;
            if l.len() >= LONGEST {
                return too_long("A list");
            }
            l.push(take(a, 0));
            nothing(1)
        },
        "List.add_all" => |v, a| {
            let more = list(take(a, 0));
            let (l, n) = (mut_list(v)?, more.len());
            if l.len() + n > LONGEST {
                return too_long("A list");
            }
            l.extend(more);
            nothing(n)
        },
        "List.insert" => |v, a| {
            let l = mut_list(v)?;
            if l.len() >= LONGEST {
                return too_long("A list");
            }
            let at = count(a[1].as_int()).min(l.len());
            let moved = (l.len() - at) / 8;
            l.insert(at, take(a, 0));
            nothing(moved + 1)
        },
        "List.remove" => |v, a| {
            let l = mut_list(v)?;
            let i = a[0].as_int();
            if i < 0 || i as usize >= l.len() {
                return stop(format!("It tried to remove item {i} from a list of {}.", l.len()));
            }
            let moved = (l.len() - i as usize) / 8;
            Ok((l.remove(i as usize), moved))
        },
        "List.pop" => |v, _| Ok((mut_list(v)?.pop().unwrap_or_default(), 1)),
        "List.clear" => |v, _| {
            *v = Value::list(vec![]);
            nothing(1)
        },
        "List.move" => |v, a| {
            let l = mut_list(v)?;
            let (from, to) = (a[0].as_int(), a[1].as_int());
            if from < 0 || from as usize >= l.len() {
                return stop(format!("It tried to move item {from} in a list of {}.", l.len()));
            }
            let item = l.remove(from as usize);
            l.insert(count(to).min(l.len()), item);
            let n = l.len() / 8;
            nothing(n)
        },
        "Map.remove" => |v, a| {
            let Value::Map(_, m) = v else { return stop("There is no map here to change.") };
            let n = m.len() / 8;
            Arc::make_mut(m).shift_remove(&Key(take(a, 0)));
            nothing(n)
        },
        "Map.clear" => |v, _| {
            *v = Value::Map(0, Arc::default());
            nothing(1)
        },
        _ => return None,
    };
    Some(f)
}

/// Implements `list.remove_all(where: ...)`, the only mutating method that invokes a predicate.
pub fn remove_all(vm: &mut Vm, m: &mut Machine, v: &mut Value, test: &Value) -> Res {
    let Value::List(src, l) = v else { return stop("There is no list here to change.") };
    let from = m.stack.len();
    for v in l.iter() {
        if !vm.call(m, test, [v.clone()])?.as_bool() {
            m.stack.push(v.clone());
        }
    }
    if m.stack.len() - from < l.len() {
        *v = Value::List(*src, Arc::new(m.stack.drain(from..).collect()));
    } else {
        m.stack.truncate(from);
    }
    Ok(Value::None)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_entry_has_a_function() {
        let mut missing = Vec::new();
        for e in &otalk_lang::library::library().entries {
            let waits = Known::new(e).waits;
            let has = if e.changes { change(&e.key).is_some() || e.key == "List.remove_all" } else { find(&e.key).is_some() };
            if !waits && !has {
                missing.push(e.key.as_str());
            }
        }
        assert!(missing.is_empty(), "{missing:?}");
    }
}
