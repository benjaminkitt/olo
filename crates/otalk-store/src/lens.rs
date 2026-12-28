//! Bidirectional lens execution and property testing.
//!
//! Every lens must satisfy two round-trip laws: reading a record and saving it unchanged leaves it
//! untouched, and saving a modified value reads back the same value (otherwise the write is
//! rejected).

use std::sync::Arc;

use jiff::tz::TimeZone;
use otalk_lang::ast::BinOp;
use otalk_lang::lens::{Const, How, Lens, Only, Piece};
use otalk_lang::rules::Rule;
use otalk_lang::types::{Field, Type, Types};
use serde_json::{Map, Value as J, json};

use crate::data::{Find, Is, passes, same};
use crate::repeat::{local, moment};
use crate::rules::broken_by;

const MINUTE: i64 = 60_000;

fn value(c: &Const) -> J {
    match c {
        Const::None => J::Null,
        Const::Bool(b) => json!(b),
        Const::Int(v) => json!(v),
        Const::Num(v) => json!(v),
        Const::Text(t) | Const::Case(t) => json!(&**t),
    }
}

fn text(j: &J) -> &str {
    j.as_str().unwrap_or("")
}

fn number(v: f64, whole: bool) -> J {
    if whole { json!(v.round() as i64) } else { json!(v) }
}

fn is_of(op: BinOp) -> Option<Is> {
    Some(match op {
        BinOp::Eq => Is::Same,
        BinOp::Lt => Is::Less,
        BinOp::Gt => Is::More,
        BinOp::Le => Is::AtMost,
        BinOp::Ge => Is::AtLeast,
        _ => return None,
    })
}

fn holds(o: &Only, body: &J) -> bool {
    let (have, want) = (body.get(&*o.field).unwrap_or(&J::Null), value(&o.value));
    match is_of(o.op) {
        Some(is) => passes(have, is, &want),
        None => !passes(have, Is::Same, &want),
    }
}

// A migration can use a fixed kept value or supply null for an
// optional field. Both the preview and the conversion use this fallback.
pub(crate) fn missing_value(lens: &Lens, field: &Field) -> Option<J> {
    if field.default.is_some()
        && let Some((_, How::Kept(Some(usual)))) = lens.fields.iter().find(|(name, _)| *name == field.name)
    {
        return Some(value(usual));
    }
    (matches!(field.ty, Type::Option(_)) && lens.same_default(&field.name).is_none()).then_some(J::Null)
}

/// A lens bound to a `TimeZone` for reading, writing, and translating queries.
pub struct Glass<'a> {
    pub lens: &'a Lens,
    pub zone: &'a TimeZone,
}

impl Glass<'_> {
    /// Projects a stored record into the app's view, or returns `None` if filtered out by `where`
    /// or unreadable.
    pub fn show(&self, ours: &J) -> Option<J> {
        if !self.lens.only.iter().all(|o| holds(o, ours)) {
            return None;
        }
        let mut out = Map::new();
        for (name, how) in &self.lens.fields {
            // The reader applies a field default only when the key is absent.
            if self.lens.same_default(name) == Some(true) && ours.get(&**name).is_none() {
                continue;
            }
            out.insert(name.to_string(), self.read(name, how, ours)?);
        }
        Some(J::Object(out))
    }

    pub(crate) fn previous(&self, ours: &J) -> Option<J> {
        let mut view = self.show(ours)?;
        for (name, how) in &self.lens.fields {
            if self.lens.same_default(name) == Some(false) && ours.get(&**name).is_none() {
                return None;
            }
            // The compiler stores division as multiplication by a reciprocal.
            // Dividing 42,000 ms by 60,000 recovers 0.7 minutes exactly.
            if let How::Scale { from, times, plus, whole: true, gives_whole: false } = how
                && *plus == 0.0
                && times.abs() < 1.0
                && let Some(value) = ours[&**from].as_i64()
            {
                let unit = (1.0 / times).round();
                if unit.is_finite() && *times == 1.0 / unit {
                    view[&**name] = json!(value as f64 / unit);
                }
            }
        }
        Some(view)
    }

    /// Returns the maximum split count referenced for `field` across all `How::Split` mappings.
    fn parts(&self, field: &str) -> usize {
        let part = |h: &How| match h {
            How::Split { from, part, .. } if **from == *field => part + 1,
            _ => 0,
        };
        self.lens.fields.iter().map(|(_, h)| part(h)).max().unwrap_or(1)
    }

    /// Returns the namespaced storage key (`<lens>.<field>`) for an app-only `kept` field.
    pub(crate) fn kept_as(&self, name: &str) -> String {
        format!("{}.{name}", self.lens.name)
    }

    fn read(&self, name: &str, how: &How, ours: &J) -> Option<J> {
        let get = |f: &str| ours.get(f).unwrap_or(&J::Null);
        Some(match how {
            How::Same(f) => get(f).clone(),
            How::Join(pieces) => {
                let mut out = String::new();
                for p in pieces {
                    match p {
                        Piece::Text(t) => out.push_str(t),
                        Piece::Field(f) => out.push_str(text(get(f))),
                    }
                }
                J::String(out)
            }
            How::Split { from, by, part } => {
                // Use `splitn` so the final segment retains any remaining delimiters and text.
                json!(text(get(from)).splitn(self.parts(from), &**by).nth(*part).unwrap_or(""))
            }
            How::Between { from, to, unit, whole, .. } => number((get(to).as_f64()? - get(from).as_f64()?) / unit, *whole),
            How::Scale { from, times, plus, gives_whole, .. } => match get(from) {
                J::Null => J::Null,
                v => number(v.as_f64()? * times + plus, *gives_whole),
            },
            How::Day(f) => json!(local(get(f).as_i64()?, self.zone).0.to_string()),
            How::Minute(f) => {
                let t = local(get(f).as_i64()?, self.zone).1;
                json!(t.hour() as i64 * 60 + t.minute() as i64)
            }
            How::Match { from, pairs } => {
                let have = get(from);
                value(&pairs.iter().find(|(a, _)| same(&value(a), have))?.1)
            }
            How::Not(f) => json!(!get(f).as_bool().unwrap_or(false)),
            How::Or(f, c) => match get(f) {
                J::Null => value(c),
                v => v.clone(),
            },
            How::Fixed(c) => value(c),
            How::Migrated { original, scoped, usual, direct } => {
                let (first, second) = if *direct { (scoped, original) } else { (original, scoped) };
                ours.get(&**first).or_else(|| ours.get(&**second)).cloned().unwrap_or_else(|| usual.as_deref().map_or(J::Null, value))
            }
            How::Kept(usual) => match ours.get(self.kept_as(name)) {
                Some(v) => v.clone(),
                None => usual.as_ref().map_or(J::Null, value),
            },
        })
    }

    /// Checks round-trip equality between `saved` and `found`, allowing expected floating-point or
    /// unit-rounding tolerance.
    fn near(&self, how: &How, saved: &J, found: &J) -> bool {
        let slack = match how {
            How::Scale { times, whole: true, gives_whole: false, .. } => times.abs() / 2.0,
            How::Between { unit, whole: false, .. } => 0.5 / unit,
            How::Scale { gives_whole: false, .. } => saved.as_f64().unwrap_or(0.0).abs() * 1e-12,
            _ => return same(saved, found),
        };
        match (saved.as_f64(), found.as_f64()) {
            (Some(a), Some(b)) => (a - b).abs() <= slack * 1.000_001,
            _ => same(saved, found),
        }
    }

    fn write(&self, name: &str, how: &How, v: &J, new: &mut J) -> Result<(), String> {
        let cant = |why: &str| Err(format!("`{name}` can't be saved like this. {why}"));
        match how {
            How::Same(f) | How::Or(f, _) => new[&**f] = v.clone(),
            How::Join(pieces) => {
                let mut rest = text(v);
                for piece in pieces {
                    if let Piece::Text(separator) = piece {
                        let expected = pieces.iter().filter(|p| *p == piece).count();
                        if !separator.is_empty() && rest.matches(&**separator).count() > expected {
                            return cant("The separator appears inside a value. Edit the fields separately.");
                        }
                    }
                }
                let mut open: Option<&Arc<str>> = None;
                for p in pieces {
                    match p {
                        Piece::Field(f) => open = Some(f),
                        Piece::Text(t) => {
                            let Some(i) = rest.find(&**t) else {
                                return cant(&format!("It needs “{t}” in it."));
                            };
                            match open.take() {
                                Some(f) => new[&**f] = json!(rest[..i]),
                                None if i > 0 => return cant(&format!("It has to begin with “{t}”.")),
                                None => {}
                            }
                            rest = &rest[i + t.len()..];
                        }
                    }
                }
                match open {
                    Some(f) => new[&**f] = json!(rest),
                    None if !rest.is_empty() => return cant("There is something extra at the end."),
                    None => {}
                }
            }
            How::Split { from, by, part } => {
                let (n, old) = (self.parts(from), text(new.get(&**from).unwrap_or(&J::Null)).to_string());
                let mut parts: Vec<&str> = old.splitn(n, &**by).collect();
                while parts.len() <= *part {
                    parts.push("");
                }
                parts[*part] = text(v);
                new[&**from] = json!(parts.join(by));
            }
            How::Between { from, to, unit, moves_end, .. } => {
                let ms = v.as_f64().map(|v| (v * unit).round() as i64);
                let (Some(ms), Some(at)) = (ms, new[if *moves_end { &**from } else { &**to }].as_i64()) else {
                    return cant("There is no time to count from.");
                };
                if *moves_end {
                    new[&**to] = json!(at.checked_add(ms).ok_or("The duration is out of range.")?);
                } else {
                    new[&**from] = json!(at.checked_sub(ms).ok_or("The duration is out of range.")?);
                }
            }
            How::Scale { from, times, plus, whole, .. } => {
                new[&**from] = match v.as_f64() {
                    Some(v) => number((v - plus) / times, *whole),
                    None => J::Null,
                };
            }
            How::Day(f) => {
                let Some(day) = crate::repeat::read_day(v) else { return cant("It isn't a date.") };
                let time = new[&**f].as_i64().map_or(jiff::civil::Time::midnight(), |t| local(t, self.zone).1);
                new[&**f] = json!(moment(day, time, self.zone));
            }
            How::Minute(f) => {
                let Some(m) = v.as_i64().filter(|m| (0..1440).contains(m)) else {
                    return cant("It isn't a time of day.");
                };
                let Some(at) = new[&**f].as_i64() else { return cant("There is no date to use it with.") };
                let time = jiff::civil::Time::midnight() + jiff::SignedDuration::from_mins(m);
                new[&**f] = json!(moment(local(at, self.zone).0, time, self.zone));
            }
            How::Match { from, pairs } => match pairs.iter().find(|(_, b)| same(&value(b), v)) {
                Some((a, _)) => new[&**from] = value(a),
                None => return cant("Your data has no equivalent for this."),
            },
            How::Not(f) => new[&**f] = json!(!v.as_bool().unwrap_or(false)),
            How::Fixed(c) if same(&value(c), v) => {}
            How::Fixed(_) => return cant("It is the same for every item and can't be changed here."),
            How::Kept(_) => new[self.kept_as(name)] = v.clone(),
            How::Migrated { original, scoped, .. } => match (new.get(&**original), new.get(&**scoped)) {
                (Some(a), Some(b)) if !same(a, b) => return cant("The previous app and the current one saved different values. Review both before changing this field."),
                (Some(_), Some(_)) => {
                    new[&**original] = v.clone();
                    new[&**scoped] = v.clone();
                }
                (None, Some(_)) => new[&**scoped] = v.clone(),
                _ => new[&**original] = v.clone(),
            },
        }
        Ok(())
    }

    /// Applies app-side `saved` fields back onto `old` (or creates a new record if `old` is
    /// `None`), modifying only changed fields and verifying round-trip consistency.
    pub fn save(&self, old: Option<&J>, saved: &Map<String, J>) -> Result<J, String> {
        self.save_fields(old, saved, false)
    }

    // Display rounding is useful for ordinary edits. A schema conversion
    // must recover every saved value when it reads the record back.
    pub(crate) fn convert(&self, saved: &Map<String, J>) -> Result<J, String> {
        self.save_fields(None, saved, true)
    }

    fn save_fields(&self, old: Option<&J>, saved: &Map<String, J>, exact: bool) -> Result<J, String> {
        let lens = self.lens;
        let before = match old {
            Some(o) => self.show(o).ok_or("This is no longer shown here.")?,
            None => json!({}),
        };
        let mut want = before.clone();
        for (k, v) in saved {
            want[k.as_str()] = v.clone();
        }
        let changed = |name: &str| before.get(name).is_none_or(|b| !same(b, want.get(name).unwrap_or(&J::Null)));
        let mut new = old.cloned().unwrap_or_else(|| {
            let fixed = lens.only.iter().filter(|o| o.op == BinOp::Eq);
            J::Object(fixed.map(|o| (o.field.to_string(), value(&o.value))).collect())
        });
        // Write dates before time-of-day minutes, durations after timestamps, and split parts in
        // order.
        let turn = |h: &How| match h {
            How::Minute(_) => 2,
            How::Between { .. } => 3,
            How::Split { part, .. } => 10 + part,
            _ => 1,
        };
        let mut todo: Vec<&(Arc<str>, How)> = lens.fields.iter().collect();
        todo.sort_by_key(|(_, h)| turn(h));
        let day_of = |f: &str| lens.fields.iter().any(|(_, h)| matches!(h, How::Day(d) | How::Same(d) if **d == *f));
        for (name, how) in &todo {
            // When a `minute(f)` field has no `day(f)` of its own, keep its day offset aligned with
            // the lens's primary date field.
            if let How::Minute(f) = how
                && !day_of(f)
                && let Some(lead) = lens.fields.iter().find_map(|(_, h)| if let How::Day(d) = h { Some(d) } else { None })
                && let Some(led) = new[&**lead].as_i64()
            {
                let (day, had) = (local(led, self.zone).0, old.and_then(|o| Some((o[&**lead].as_i64()?, o[&**f].as_i64()?))));
                let (apart, time) = match had {
                    Some((l, t)) => {
                        let ((ld, _), (td, tt)) = (local(l, self.zone), local(t, self.zone));
                        (ld.until(td).map_or(0, |s| s.get_days()), tt)
                    }
                    None => (0, jiff::civil::Time::midnight()),
                };
                if had.is_none() || changed_in(old, &new, lead) {
                    let day = day.checked_add(jiff::Span::new().days(apart)).unwrap_or(day);
                    new[&**f] = json!(moment(day, time, self.zone));
                }
            }
            if changed(name) {
                let Some(v) = want.get(&**name) else {
                    if lens.same_default(name) == Some(true) {
                        continue;
                    }
                    return Err(format!("`{name}` is missing."));
                };
                self.write(name, how, v, &mut new)?;
            } else if let How::Between { from, to, moves_end, .. } = how
                && let Some(o) = old
                && let (Some(a), Some(b)) = (o[&**from].as_i64(), o[&**to].as_i64())
            {
                // Preserve the exact original duration when `from` or `to` moves and the duration
                // field itself was not edited.
                if *moves_end && changed_in(old, &new, from) {
                    new[&**to] = json!(new[&**from].as_i64().unwrap_or(a).checked_add(b.checked_sub(a).ok_or("Invalid duration.")?).ok_or("Invalid end time.")?);
                } else if !*moves_end && changed_in(old, &new, to) {
                    new[&**from] = json!(new[&**to].as_i64().unwrap_or(b).checked_sub(b.checked_sub(a).ok_or("Invalid duration.")?).ok_or("Invalid start time.")?);
                }
            }
        }
        // If an updated end time-of-day falls before `start` and `end` has no explicit date field,
        // advance `end` to the next day.
        let end_by_minute = lens.fields.iter().any(|(n, h)| matches!(h, How::Minute(f) if &**f == "end") && changed(n));
        if end_by_minute
            && !day_of("end")
            && let (Some(a), Some(b)) = (new["start"].as_i64(), new["end"].as_i64())
            && b < a
        {
            let (d, t) = local(b, self.zone);
            new["end"] = json!(moment(d.tomorrow().unwrap_or(d), t, self.zone));
        }
        // Verify the second lens law: re-reading `new` must match every saved field.
        let Some(after) = (if exact { self.previous(&new) } else { self.show(&new) }) else {
            return Err("This app would no longer show it after that change.".into());
        };
        for (name, how) in &lens.fields {
            let (a, b) = (want.get(&**name).unwrap_or(&J::Null), &after[&**name]);
            let matches = if exact { same(a, b) } else { self.near(how, a, b) };
            if !matches {
                return Err(format!("`{name}` would change on save."));
            }
        }
        Ok(new)
    }

    /// Translates an app-side `Find` query into a conservative query on the underlying stored kind,
    /// or `None` if unsatisfiable.
    pub fn ask(&self, find: &Find) -> Option<Find> {
        let mut out = Find { kind: self.lens.from.clone(), id: find.id.clone(), between: None, filters: Vec::new(), each: find.each || self.lens.one_by_one, long: find.long };
        for o in &self.lens.only {
            if let Some(is) = is_of(o.op) {
                out.filters.push((o.field.clone(), is, value(&o.value)));
            }
        }
        let direct = |name: &str| self.lens.fields.iter().any(|(n, h)| &**n == name && *h == How::Same(name.into()));
        if direct("start") && direct("end") {
            out.between = find.between;
        }
        for (name, is, want) in &find.filters {
            if &**name == "id" {
                out.filters.push((name.clone(), *is, want.clone()));
                continue;
            }
            let Some((_, how)) = self.lens.fields.iter().find(|(n, _)| n == name) else { continue };
            match how {
                How::Same(f) | How::Or(f, _) => out.filters.push((f.clone(), *is, want.clone())),
                How::Not(f) if *is == Is::Same => {
                    out.filters.push((f.clone(), Is::Same, json!(!want.as_bool().unwrap_or(false))));
                }
                How::Match { from, pairs } if *is == Is::Same => {
                    let (a, _) = pairs.iter().find(|(_, b)| same(&value(b), want))?;
                    out.filters.push((from.clone(), Is::Same, value(a)));
                }
                How::Fixed(c) if !passes(&value(c), *is, want) => return None,
                How::Scale { from, times, plus, gives_whole, .. } => {
                    let Some(w) = want.as_f64() else { continue };
                    // Widen the scaled filter range by half a unit for integer outputs (or epsilon
                    // for floats) to account for rounding.
                    let slack = if *gives_whole { 0.500_001 } else { w.abs() * 1e-9 + 1e-9 };
                    let at = |w: f64| (w - plus) / times;
                    let (mut low, mut high) = (at(w - slack), at(w + slack));
                    let (mut least, mut most) = (matches!(is, Is::Same | Is::More | Is::AtLeast), matches!(is, Is::Same | Is::Less | Is::AtMost));
                    if *times < 0.0 {
                        (low, high, least, most) = (high, low, most, least);
                    }
                    if least {
                        out.filters.push((from.clone(), Is::AtLeast, json!(low)));
                    }
                    if most {
                        out.filters.push((from.clone(), Is::AtMost, json!(high)));
                    }
                }
                How::Day(f) => {
                    let Some(day) = crate::repeat::read_day(want) else { continue };
                    let midnight = jiff::civil::Time::midnight();
                    let (from, to) = (moment(day, midnight, self.zone), moment(day.tomorrow().unwrap_or(day), midnight, self.zone));
                    if matches!(is, Is::Same | Is::AtLeast) {
                        out.filters.push((f.clone(), Is::AtLeast, json!(from)));
                    }
                    if matches!(is, Is::Same | Is::AtMost) {
                        out.filters.push((f.clone(), Is::Less, json!(to)));
                    }
                    match is {
                        Is::More => out.filters.push((f.clone(), Is::AtLeast, json!(to))),
                        Is::Less => out.filters.push((f.clone(), Is::Less, json!(from))),
                        _ => {}
                    }
                }
                _ => {}
            }
        }
        Some(out)
    }
}

fn changed_in(old: Option<&J>, new: &J, field: &str) -> bool {
    old.is_none_or(|o| o[field] != new[field])
}

// ---- trying a lens before it is used ----

// A value stored on this date overrides either spelling on the
// series. When both are explicit, each view keeps its own value.
pub(crate) fn prefer_date(lens: &Lens, base: &mut Map<String, J>, fields: &Map<String, J>) {
    for (_, how) in &lens.fields {
        if let How::Migrated { original, scoped, .. } = how
            && (fields.contains_key(&**original) || fields.contains_key(&**scoped))
        {
            base.remove(&**original);
            base.remove(&**scoped);
        }
    }
}

/// Deterministic xorshift PRNG for reproducible lens fuzz testing.
pub struct Dice(u64);

impl Dice {
    pub fn new(seed: u64) -> Dice {
        Dice(seed | 1)
    }
    fn roll(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0.wrapping_mul(0x2545_f491_4f6c_dd1d) >> 16
    }
    pub fn below(&mut self, n: u64) -> u64 {
        self.roll() % n.max(1)
    }
}

/// Generates a deterministic pseudo-random JSON value matching `ty`.
pub fn random(types: &Types, ty: &Type, d: &mut Dice, depth: usize) -> J {
    const WORDS: &[&str] = &["Dentist", "Ann", "de Vries", "", "Søndagstur", "a, b", "8:30", "“tea”", "x", "  ", "日本", "Mary Ann", "-", "new\nline"];
    match ty {
        Type::Bool => json!(d.below(2) == 1),
        Type::Int => json!(d.below(4000) as i64 - 1000),
        Type::Num => json!((d.below(400_000) as f64 - 100_000.0) / 64.0),
        Type::Duration => json!(d.below(30_000_000) as i64),
        // Generate timestamps roughly between 2001 and 2033, mostly minute-aligned with occasional
        // millisecond precision.
        Type::Time => {
            let t = 1_000_000_000_000 + d.below(1_000_000_000_000) as i64;
            json!(if d.below(4) == 0 { t } else { t - t % MINUTE })
        }
        Type::Date => json!(local(1_000_000_000_000 + d.below(1_000_000_000_000) as i64, &TimeZone::UTC).0.to_string()),
        Type::Text => {
            let n = d.below(4);
            let words: Vec<&str> = (0..n).map(|_| WORDS[d.below(WORDS.len() as u64) as usize]).collect();
            json!(words.join(" "))
        }
        Type::Color => json!(format!("#{:06x}", d.below(1 << 24))),
        Type::Option(t) => match d.below(3) {
            0 => J::Null,
            _ => random(types, t, d, depth),
        },
        Type::List(t) => {
            let n = if depth > 3 { 0 } else { d.below(4) };
            (0..n).map(|_| random(types, t, d, depth + 1)).collect()
        }
        Type::Map(k, v) => {
            let n = if depth > 3 { 0 } else { d.below(3) };
            if matches!(**k, Type::Text | Type::Id(_)) {
                J::Object((0..n).map(|i| (format!("k{i}"), random(types, v, d, depth + 1))).collect())
            } else {
                (0..n).map(|_| json!([random(types, k, d, depth + 1), random(types, v, d, depth + 1)])).collect()
            }
        }
        Type::Record(r) => {
            let r = &types.records[*r as usize];
            let f = r.fields[..r.declared()].iter();
            J::Object(f.map(|f| (f.name.to_string(), random(types, &f.ty, d, depth + 1))).collect())
        }
        Type::Enum(e) => {
            let cases = &types.enums[*e as usize].cases;
            let Some((name, fields)) = cases.get(d.below(cases.len() as u64) as usize) else { return J::Null };
            if fields.is_empty() {
                return json!(&**name);
            }
            let mut m = Map::from_iter([("case".to_string(), json!(&**name))]);
            for f in fields {
                m.insert(f.name.to_string(), random(types, &f.ty, d, depth + 1));
            }
            J::Object(m)
        }
        Type::Id(_) => json!(format!("id{}", d.below(100))),
        Type::File => json!({ "file": format!("/music/{}.flac", d.below(100)) }),
        Type::Picture => json!({ "picture": format!("p{}", d.below(100)) }),
        _ => J::Null,
    }
}

/// Generates a random record of `kind`, keeping `end >= start` and valid `repeat` fields when
/// present.
pub fn random_thing(types: &Types, kind: &str, d: &mut Dice) -> J {
    let Some(r) = types.record(kind) else { return J::Null };
    let mut b = random(types, &Type::Record(r), d, 0);
    if let Some(start) = b.get("start").and_then(J::as_i64)
        && b.get("end").is_some_and(J::is_i64)
    {
        b["end"] = json!(start + d.below(600) as i64 * MINUTE);
    }
    if b.get("repeat").is_some_and(J::is_object) {
        b["repeat"]["interval"] = json!(1 + d.below(4));
        b["repeat"]["days"] = json!([1 + d.below(7)]);
    }
    b
}

/// Summary statistics and failures from testing a lens.
#[derive(Debug, Default)]
pub struct Tried {
    pub yours: usize,
    pub made_up: usize,
    /// Count of user records that failed to project despite passing `where` filters.
    pub not_shown: usize,
    /// Number of synthetic edits attempted (with `refused` counting how many were rejected).
    pub changes: usize,
    pub refused: usize,
    /// Validation errors found; empty means the lens passed.
    pub faults: Vec<String>,
}

/// Tests a lens against real user records (`yours`) and 400 generated records, checking both
/// stored-kind rules (`rules`) and app-kind rules (`theirs`).
pub fn try_out(lens: &Lens, types: &Types, zone: &TimeZone, yours: &[Arc<J>], (rules, theirs): (&[Rule], &[Rule]), seed: u64) -> Tried {
    let glass = Glass { lens, zone };
    let mut d = Dice::new(seed);
    // Generate synthetic records that satisfy the stored kind's rules.
    let mut right = || (0..60).map(|_| random_thing(types, &lens.from, &mut d)).find(|b| broken_by(rules, b).next().is_none());
    let made: Vec<Arc<J>> = (0..400).filter_map(|_| right().map(Arc::new)).collect();
    let mut out = Tried { yours: yours.len(), made_up: made.len(), ..Tried::default() };
    let views: Vec<J> = made.iter().filter_map(|b| glass.show(b)).collect();
    let mut told: Vec<(Arc<str>, usize, usize)> = lens.fields.iter().map(|(n, _)| (n.clone(), 0, 0)).collect();
    let fault = |faults: &mut Vec<String>, say: String| {
        if faults.len() < 5 && !faults.contains(&say) {
            faults.push(say);
        }
    };
    let writes: Vec<Arc<str>> = lens.fields.iter().flat_map(|(_, h)| h.writes()).collect();
    for (i, body) in yours.iter().chain(&made).enumerate() {
        let Some(view) = glass.show(body) else {
            let filtered = !lens.only.iter().all(|o| holds(o, body));
            if i < yours.len() && !filtered {
                out.not_shown += 1;
                let (field, _) = lens.fields.iter().find(|(n, h)| glass.read(n, h, body).is_none()).expect("one can't be read");
                fault(&mut out.faults, format!("One of your items can't be shown, because the lens has no value for its `{field}`."));
            }
            continue;
        };
        let J::Object(whole) = &view else { continue };
        if let Some(r) = broken_by(theirs, &view).next() {
            let such = if i < yours.len() { "One of your items" } else { "A possible item" };
            fault(
                &mut out.faults,
                format!(
                    "{such} is shown in a way that breaks the app's own rule `{}`. Filter such items out with \
                     `where`, or show them differently.",
                    r.code
                ),
            );
        }
        match glass.save(Some(body), whole) {
            Ok(b) if b == **body => {}
            _ => fault(&mut out.faults, "Reading an item and saving it unchanged altered it.".into()),
        }
        // Fuzz single-field and multi-field edits using field values sampled from other projected
        // views.
        if views.is_empty() || lens.fields.is_empty() {
            continue;
        }
        let other = &views[d.below(views.len() as u64) as usize];
        let one = d.below(lens.fields.len() as u64) as usize;
        for all in [false, true] {
            let change: Map<String, J> =
                lens.fields.iter().enumerate().filter(|(n, _)| if all { d.below(2) == 0 } else { *n == one }).map(|(_, (n, _))| (n.to_string(), other[&**n].clone())).collect();
            out.changes += 1;
            let saved = glass.save(Some(body), &change);
            if !all {
                told[one].1 += 1;
                told[one].2 += saved.is_err() as usize;
            }
            match saved {
                Err(_) => out.refused += 1,
                // Edits that introduce a new violation of a user-data rule will be rejected at
                // runtime with an explanation.
                Ok(new) if broken_by(rules, &new).any(|r| broken_by(std::slice::from_ref(r), body).next().is_none()) => {
                    out.refused += 1;
                    if !all {
                        told[one].2 += 1;
                    }
                }
                Ok(new) => {
                    // Check that edits did not unexpectedly corrupt unmapped fields on the stored
                    // record.
                    let old = body.as_object().expect("a thing has fields");
                    let lost = old.iter().find(|(f, v)| !writes.iter().any(|w| **w == **f) && !f.starts_with(&format!("{}.", lens.name)) && new.get(f) != Some(v));
                    if let Some((f, _)) = lost {
                        fault(&mut out.faults, format!("Changing {} also altered `{f}`.", change.keys().next().map_or("nothing", |k| k)));
                    }
                }
            }
        }
    }
    // Test creating new records from scratch via `save(None, ...)` on generated views.
    for v in &views {
        let J::Object(m) = v else { continue };
        out.changes += 1;
        match glass.save(None, m) {
            // Verify newly created records satisfy all stored-kind rules.
            Ok(new) => {
                if let Some(r) = broken_by(rules, &new).next() {
                    out.refused += 1;
                    fault(
                        &mut out.faults,
                        format!(
                            "An item created in the app would break a rule of the user's data, `{}`. The lens must give {} a \
                             value that fits.",
                            r.code,
                            r.must.fields().iter().map(|f| format!("`{f}`")).collect::<Vec<_>>().join(" and ")
                        ),
                    );
                }
            }
            Err(e) => {
                out.refused += 1;
                if m.values().all(|v| *v != json!("")) {
                    fault(&mut out.faults, format!("An item created in the app couldn't be saved: {e}"));
                }
            }
        }
    }
    for (name, tried, refused) in told {
        let fixed = lens.fields.iter().any(|(n, h)| *n == name && matches!(h, How::Fixed(_)));
        if tried > 10 && refused * 2 > tried && !fixed {
            fault(&mut out.faults, format!("Most changes to `{name}` can't be saved."));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use otalk_lang::{Inputs, compile};

    fn oslo() -> TimeZone {
        TimeZone::get("Europe/Oslo").expect("a zone")
    }

    /// Compiles a minimal test app declaring a single lensed kind.
    fn app(kind: &str, from: &str, lens: &str) -> otalk_lang::Program {
        let code = format!(
            "app Test {{\n  needs Mine read because \"To show them to you\"\n  view {{ for m in Mine.all() {{ Text(\"one\") }} }}\n}}\nkind Mine {{\n{kind}\n}}\nlens Mine from {from} {{\n{lens}\n}}\n"
        );
        let code = if from == "Song" { format!("{code}kind Song {{\n artist: Text\n title: Text\n length: Duration\n}}") } else { code };
        match compile(Inputs { app: &code, ..Inputs::default() }) {
            Ok(p) => p,
            Err(e) => panic!("{}", e.show()),
        }
    }

    const LENSES: &[(&str, &str, &str)] = &[
        ("name: Text\nbegins: Time\nminutes: Int", "Event", "name = title\nbegins = start\nminutes = minutes(from: start, to: end) writes end\nrepeat shown one by one"),
        (
            "what: Text\non: Date\nfrom: Int\nto: Int\nwhere_at: Text\ncolor: Text",
            "Event",
            "what = title\non = day(start)\nfrom = minute(start)\nto = minute(end)\nwhere_at = place\ncolor = kept(\"blue\")\nrepeat shown one by one",
        ),
        ("label: Text\nopen: Bool\nowner: Text\nsoon: Bool", "Task", "label = text\nopen = !done\nowner = who ?? \"\"\nsoon = false"),
        ("first: Text\nlast: Text", "Person", "first = split(name, by: \" \", part: 0)\nlast = split(name, by: \" \", part: 1)"),
        ("name: Text\nseconds: Num", "Song", "name = \"{artist}: {title}\"\nseconds = length / 1s"),
    ];

    /// Returns `(source_kind_rules, app_kind_rules)` for the test app's lens.
    fn rules_in(p: &otalk_lang::Program) -> (&[Rule], &[Rule]) {
        let of = |k: &str| p.types.record(k).map_or(&[][..], |r| &p.types.records[r as usize].rules);
        (of(&p.lenses[0].from), of(&p.lenses[0].name))
    }

    /// Verifies that lenses preserve both stored-kind and app-kind validation rules.
    #[test]
    fn a_lens_keeps_to_the_rules_of_both_sides() {
        let faults = |fields: &str, from: &str, lens: &str| {
            let p = app(fields, from, lens);
            try_out(&p.lenses[0], &p.types, &oslo(), &[], rules_in(&p), 3).faults
        };
        // Check a valid event lens that computes `end` from `start + minutes`.
        let good = "name: Text\nbegins: Time\nminutes: Int";
        let good_lens = "name = title\nbegins = start\nminutes = minutes(from: start, to: end) writes end\nrepeat shown one by one";
        assert_eq!(faults(good, "Event", good_lens), Vec::<String>::new());
        // An app rule stricter than stored events (`minutes >= 30`) must be flagged as a lens
        // fault.
        let strict = format!("{good}\nmust minutes >= 30 because \"It takes half an hour at least\"");
        let f = faults(&strict, "Event", good_lens);
        assert!(f.iter().any(|f| f.contains("breaks the app's own rule `must minutes >= 30")), "{f:?}");
        // Check a lens with a `kept` field and string interpolation.
        let f = faults("note: Text\nname: Text", "Person", "note = kept(\"\")\nname = \"{name}\"");
        assert_eq!(f, Vec::<String>::new());
    }

    fn try_one((kind, from, lens): &(&str, &str, &str)) -> (Tried, otalk_lang::Program) {
        let p = app(kind, from, lens);
        let mut d = Dice::new(77);
        let yours: Vec<Arc<J>> = (0..500).map(|_| Arc::new(random_thing(&p.types, from, &mut d))).collect();
        (try_out(&p.lenses[0], &p.types, &oslo(), &yours, rules_in(&p), 5), p)
    }

    #[test]
    fn both_rules_hold_on_many_things() {
        for l in LENSES {
            let (t, _) = try_one(l);
            assert_eq!(t.faults, Vec::<String>::new(), "{}", l.2);
            assert!(t.changes > 1500 && t.refused * 10 < t.changes, "{} of {} refused: {}", t.refused, t.changes, l.2);
        }
    }

    #[test]
    fn an_appointment_moves_with_its_length() {
        let p = app(LENSES[0].0, LENSES[0].1, LENSES[0].2);
        let zone = oslo();
        let g = Glass { lens: &p.lenses[0], zone: &zone };
        let repeat = json!({ "every": "week" });
        // 50.5 minutes (3,030,000 ms), which the app views rounded to 51 whole minutes.
        let e = json!({ "title": "Dentist", "start": 0, "end": 3_030_000, "travel": 5, "repeat": repeat });
        let change = |c: J| g.save(Some(&e), c.as_object().expect("fields"));
        assert_eq!(g.show(&e), Some(json!({ "name": "Dentist", "begins": 0, "minutes": 51 })));
        let moved = change(json!({ "begins": 3_600_000 })).expect("saved");
        assert_eq!((&moved["start"], &moved["end"]), (&json!(3_600_000), &json!(6_630_000)), "the half minute stays");
        let named = change(json!({ "name": "Tooth", "begins": 0, "minutes": 51 })).expect("saved");
        assert_eq!(named, json!({ "title": "Tooth", "start": 0, "end": 3_030_000, "travel": 5, "repeat": repeat }));
        assert_eq!(change(json!({ "minutes": 30 })).expect("saved")["end"], json!(1_800_000));
    }

    #[test]
    fn times_of_day_follow_the_day() {
        let p = app(LENSES[1].0, LENSES[1].1, LENSES[1].2);
        let zone = oslo();
        let g = Glass { lens: &p.lenses[0], zone: &zone };
        let new = json!({ "what": "Party", "on": "2026-12-31", "from": 1320, "to": 60, "where_at": "", "color": "red" });
        let e = g.save(None, new.as_object().expect("fields")).expect("saved");
        assert_eq!(e["end"].as_i64().expect("an end") - e["start"].as_i64().expect("a start"), 3 * 3_600_000);
        assert_eq!(e["Mine.color"], "red", "what an event has no place for is kept with it");
        let moved = g.save(Some(&e), json!({ "on": "2027-07-01" }).as_object().expect("fields")).expect("saved");
        assert_eq!(moved["end"].as_i64().expect("an end") - moved["start"].as_i64().expect("a start"), 3 * 3_600_000);
        assert_eq!(g.show(&moved).expect("shown")["to"], 60);
    }

    #[test]
    fn what_cant_be_brought_back_is_refused() {
        let p = app(LENSES[4].0, LENSES[4].1, LENSES[4].2);
        let zone = TimeZone::UTC;
        let g = Glass { lens: &p.lenses[0], zone: &zone };
        let song = json!({ "title": "Lune", "artist": "Debussy", "length": 300_000 });
        let save = |c: J| g.save(Some(&song), c.as_object().expect("fields"));
        assert!(save(json!({ "name": "no colon" })).is_err());
        assert!(save(json!({"name":"Rae: East: West"})).is_err());
        let s = save(json!({ "name": "Satie: Gymnopédie", "seconds": 200.5 })).expect("saved");
        assert_eq!(s, json!({ "title": "Gymnopédie", "artist": "Satie", "length": 200_500 }));
        let only = app("text: Text", "Task", "text = text\nwhere done == false");
        let g = Glass { lens: &only.lenses[0], zone: &zone };
        assert_eq!(g.show(&json!({ "text": "a", "done": true })), None);
        assert_eq!(g.save(None, json!({ "text": "b" }).as_object().expect("fields")), Ok(json!({ "done": false, "text": "b" })));
    }

    #[test]
    fn a_faulty_lens_is_found() {
        // A match mapping missing a value present in stored data ("garden") must fail validation.
        let p = app("text: Text\nlist: Text", "Task", "text = text\nlist = match list { \"home\" => \"A\", \"work\" => \"B\" }");
        let yours = [Arc::new(json!({ "text": "x", "list": "garden" }))];
        let t = try_out(&p.lenses[0], &p.types, &TimeZone::UTC, &yours, rules_in(&p), 1);
        assert!(t.faults[0].contains("can't be shown"), "{:?}", t.faults);
    }

    #[test]
    fn questions_go_through_without_losing_anything() {
        let zone = oslo();
        let mut d = Dice::new(9);
        for l in LENSES {
            let (_, p) = try_one(l);
            let lens = &p.lenses[0];
            let g = Glass { lens, zone: &zone };
            let mine = &p.types.records[p.types.record("Mine").expect("the kind") as usize];
            for _ in 0..300 {
                let f = &mine.fields[d.below(mine.declared() as u64) as usize];
                let other = g.show(&random_thing(&p.types, l.1, &mut d)).expect("shown");
                let is = [Is::Same, Is::Less, Is::More, Is::AtMost, Is::AtLeast][d.below(5) as usize];
                let find = Find { filters: vec![(f.name.clone(), is, other[&*f.name].clone())], ..Find::default() };
                for _ in 0..20 {
                    let mut thing = random_thing(&p.types, l.1, &mut d);
                    if d.below(3) == 0 {
                        // Periodically copy `other`'s fields into `thing` so the test exercises
                        // matching records.
                        thing = g.save(Some(&thing), other.as_object().expect("fields")).unwrap_or(thing);
                    }
                    let view = g.show(&thing).expect("shown");
                    if !passes(&view[&*f.name], is, &other[&*f.name]) {
                        continue;
                    }
                    let asked = g.ask(&find).expect("something can pass");
                    for (field, is, want) in &asked.filters {
                        let have = thing.get(&**field).unwrap_or(&J::Null);
                        assert!(have.is_null() || passes(have, *is, want), "{field} {is:?} {want} for {thing}, asked {find:?}");
                    }
                }
            }
        }
    }
}
