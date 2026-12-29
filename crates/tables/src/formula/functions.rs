//! Range arguments remain references until a function needs an element.
//! Lookup, matching and aggregation all use the same numeric comparisons.

use chrono::{Datelike, Local, Months, NaiveDate};
use std::{cmp::Ordering, sync::Arc};

use super::{Calculation, DIV_ZERO, LIMIT, NA, NAME, NUMBER, REF, ResultOf, SYNTAX, Summary, VALUE, Value};
use crate::{
    format,
    sheet::{Cell, MAX_CELLS, MAX_FIELD},
    workbook::NamedRange,
};

pub(super) enum Argument {
    Scalar(Value),
    Range(NamedRange),
}
impl Argument {
    fn shape(&self) -> (usize, usize) {
        match self {
            Self::Scalar(_) => (1, 1),
            Self::Range(r) => {
                let (a, b) = r.range.corners();
                (b.row - a.row + 1, b.col - a.col + 1)
            }
        }
    }
    fn count(&self) -> ResultOf<usize> {
        let (r, c) = self.shape();
        let count = r * c;
        (count <= MAX_CELLS).then_some(count).ok_or(LIMIT)
    }
}

pub(super) fn cmp(a: &Value, b: &Value) -> Ordering {
    match (a, b) {
        (Value::Number(a), Value::Number(b)) => a.partial_cmp(b).unwrap_or(Ordering::Equal),
        (Value::Empty, Value::Number(n)) => 0f64.partial_cmp(n).unwrap_or(Ordering::Equal),
        (Value::Number(n), Value::Empty) => n.partial_cmp(&0.).unwrap_or(Ordering::Equal),
        (Value::Number(_), Value::Text(_)) => Ordering::Less,
        (Value::Text(_), Value::Number(_)) => Ordering::Greater,
        (Value::Empty, Value::Empty) => Ordering::Equal,
        _ => a.display().to_lowercase().cmp(&b.display().to_lowercase()),
    }
}

pub(crate) fn matches(value: &Value, expression: &str, contains: bool) -> bool {
    let expression = expression.trim();
    let op = ["<>", ">=", "<=", "!=", ">", "<", "="].into_iter().find(|op| expression.starts_with(op)).unwrap_or("");
    let test = &expression[op.len()..];
    if op.is_empty() && contains {
        return value.display().to_lowercase().contains(&test.to_lowercase());
    }
    let wanted = Value::plain(test.trim());
    if matches!(wanted, Value::Number(_)) && !matches!(value, Value::Number(_)) {
        return matches!(op, "<>" | "!=");
    }
    let order = cmp(value, &wanted);
    match op {
        ">" => order.is_gt(),
        "<" => order.is_lt(),
        ">=" => !order.is_lt(),
        "<=" => !order.is_gt(),
        "<>" | "!=" => !order.is_eq(),
        _ => order.is_eq(),
    }
}

enum Token {
    Many,
    One,
    Letter(char),
}

enum Criterion {
    Exact(Value),
    Comparison(Arc<str>),
    Pattern { tokens: Vec<Token>, negative: bool },
}

impl Criterion {
    fn new(value: Value) -> Self {
        // A display string can round a fraction or turn a text ID into
        // a number. Only parse criteria that contain operators or patterns.
        let Value::Text(expression) = value else { return Self::Exact(value) };
        let raw = expression.trim();
        let (pattern, negative) = if let Some(test) = raw.strip_prefix("<>").or_else(|| raw.strip_prefix("!=")) {
            (test, true)
        } else if raw.starts_with(['<', '>']) {
            return Self::Comparison(expression);
        } else {
            (raw.strip_prefix('=').unwrap_or(raw), false)
        };
        if !pattern.contains(['*', '?', '~']) {
            return if negative || raw.starts_with('=') { Self::Comparison(expression) } else { Self::Exact(Value::Text(expression)) };
        }
        let lower = pattern.to_lowercase();
        let mut chars = lower.chars().peekable();
        let mut tokens = Vec::new();
        while let Some(c) = chars.next() {
            tokens.push(match c {
                '*' => Token::Many,
                '?' => Token::One,
                '~' if matches!(chars.peek().copied(), Some('*' | '?' | '~')) => Token::Letter(chars.next().unwrap()),
                _ => Token::Letter(c),
            });
        }
        Self::Pattern { tokens, negative }
    }

    fn accepts(&self, v: &Value, calc: &mut Calculation<'_>, depth: usize) -> ResultOf<bool> {
        let (tokens, negative) = match self {
            Self::Exact(Value::Number(wanted)) => return Ok(matches!(v, Value::Number(n) if n == wanted)),
            Self::Exact(wanted) => return Ok(cmp(v, wanted).is_eq()),
            Self::Comparison(test) => return Ok(matches(v, test, false)),
            Self::Pattern { tokens, negative } => (tokens, *negative),
        };
        let Value::Text(text) = v else {
            return Ok(negative);
        };
        // Remember only the most recent star. Charge every retry to the
        // workbook calculation, including hostile long repeated strings.
        let text: Vec<_> = text.to_lowercase().chars().collect();
        let (mut input, mut at) = (0, 0);
        let mut star = None;
        while input < text.len() {
            calc.step(depth)?;
            match tokens.get(at) {
                Some(Token::Many) => {
                    at += 1;
                    star = Some((at, input));
                }
                Some(Token::One) => {
                    input += 1;
                    at += 1;
                }
                Some(Token::Letter(c)) if *c == text[input] => {
                    input += 1;
                    at += 1;
                }
                _ => {
                    if let Some((resume, old)) = star {
                        input = old + 1;
                        at = resume;
                        star = Some((resume, input));
                    } else {
                        return Ok(negative);
                    }
                }
            }
        }
        Ok(tokens[at..].iter().all(|t| matches!(t, Token::Many)) != negative)
    }
}

// Split the shortest decimal representation at the requested digit.
// Multiplication by a power of ten can move a halfway value such as
// 1.005 below the threshold before it reaches round().
fn rounded(value: f64, places: f64, mode: &str) -> ResultOf<Value> {
    if places.abs() > 308. {
        return Err(NUMBER);
    }
    if value == 0. {
        return Ok(Value::Number(0.));
    }
    let digits = format!("{:e}", value.abs());
    let (mantissa, exponent) = digits.split_once('e').ok_or(NUMBER)?;
    let take = exponent.parse::<i32>().map_err(|_| NUMBER)? + 1 + places as i32;
    let digits: Vec<_> = mantissa.bytes().filter(u8::is_ascii_digit).collect();
    if take >= digits.len() as i32 {
        return Ok(Value::Number(value));
    }
    let n = take.max(0) as usize;
    let mut prefix = digits[..n].iter().fold(0u64, |out, digit| out * 10 + u64::from(*digit - b'0'));
    if mode == "ROUNDUP" || mode == "ROUND" && take >= 0 && digits[n] >= b'5' {
        prefix += 1;
    }
    let result = format!("{prefix}e{}", -(places as i32)).parse::<f64>().map_err(|_| NUMBER)?;
    Value::finite(result.copysign(value))
}

impl Calculation<'_> {
    pub(super) fn xlookup(&mut self, needle: &Argument, labels: &Argument, output: &Argument, depth: usize) -> ResultOf<Option<Value>> {
        let (rows, cols) = labels.shape();
        if needle.shape() != (1, 1) || rows > 1 && cols > 1 || labels.shape() != output.shape() {
            return Err(VALUE);
        }
        let wanted = self.arg_at(needle, 0, depth)?;
        for i in 0..labels.count()? {
            if cmp(&self.arg_at(labels, i, depth)?, &wanted).is_eq() {
                return self.arg_at(output, i, depth).map(Some);
            }
        }
        Ok(None)
    }

    fn arg_at(&mut self, arg: &Argument, index: usize, depth: usize) -> ResultOf<Value> {
        let (h, w) = arg.shape();
        if index >= h * w {
            return Err(REF);
        }
        match arg {
            Argument::Scalar(v) => Ok(v.clone()),
            Argument::Range(r) => {
                let a = r.range.corners().0;
                self.value(r.sheet, Cell { row: a.row + index / w, col: a.col + index % w }, depth)
            }
        }
    }

    fn collect(&mut self, args: &[Argument], depth: usize, mut add: impl FnMut(Value) -> ResultOf<()>) -> ResultOf<()> {
        for arg in args {
            match arg {
                Argument::Scalar(v) => add(v.clone())?,
                Argument::Range(r) => {
                    let sheet = &self.book.sheets[r.sheet];
                    for (at, text) in sheet.range(r.range) {
                        if text.is_empty() {
                            self.step(depth)?;
                            continue;
                        }
                        add(self.value(r.sheet, at, depth)?)?;
                    }
                }
            }
        }
        Ok(())
    }

    pub(super) fn function(&mut self, name: &str, args: &[Argument], depth: usize) -> ResultOf<Value> {
        let arg = |i: usize| args.get(i).ok_or(SYNTAX);
        macro_rules! v {
            ($i:expr) => {{
                let a = arg($i)?;
                if a.shape() != (1, 1) {
                    return Err(VALUE);
                }
                self.arg_at(a, 0, depth)?
            }};
        }
        macro_rules! n {
            ($i:expr) => {
                v!($i).number()?
            };
        }
        macro_rules! s {
            ($i:expr) => {
                v!($i).display()
            };
        }
        macro_rules! optional {
            ($i:expr,$default:expr) => {
                if args.len() > $i { n!($i) } else { $default }
            };
        }
        macro_rules! len {
            ($range:expr) => {
                if !$range.contains(&args.len()) {
                    return Err(SYNTAX);
                }
            };
        }
        let text = |s: String| if s.len() > MAX_FIELD { Err(LIMIT) } else { Ok(Value::Text(s.into())) };
        let num = Value::finite;
        match name {
            "SUM" | "COUNT" | "COUNTA" | "AVERAGE" | "MIN" | "MAX" | "PRODUCT" => {
                if args.is_empty() {
                    return Err(SYNTAX);
                }
                let mut summary = Summary::default();
                self.collect(args, depth, |v| {
                    summary.add(v);
                    Ok(())
                })?;
                summary.finish(name)
            }
            "COUNTBLANK" => {
                len!(1..=1);
                let range = arg(0)?;
                let mut count = 0;
                for i in 0..range.count()? {
                    match self.arg_at(range, i, depth)? {
                        Value::Empty => count += 1,
                        Value::Text(s) if s.is_empty() => count += 1,
                        _ => {}
                    }
                }
                num(count as f64)
            }
            "COUNTIF" | "SUMIF" | "AVERAGEIF" | "COUNTIFS" | "SUMIFS" | "AVERAGEIFS" => {
                let many = name.ends_with('S');
                let count = name.starts_with("COUNT");
                let start = usize::from(many && !count);
                let end = if many { args.len() } else { 2 };
                if many {
                    if end <= start || (end - start) % 2 != 0 {
                        return Err(SYNTAX);
                    }
                } else if !(2..=if count { 2 } else { 3 }).contains(&args.len()) {
                    return Err(SYNTAX);
                }
                let measure = if !many && args.len() == 3 { 2 } else { 0 };
                let target = arg(measure)?;
                let mut filters = Vec::new();
                for index in (start..end).step_by(2) {
                    if arg(index)?.shape() != target.shape() {
                        return Err(VALUE);
                    }
                    filters.push((arg(index)?, Criterion::new(v!(index + 1))));
                }
                let mut summary = Summary::default();
                let mut matched = 0;
                'row: for i in 0..target.count()? {
                    for (range, criterion) in &filters {
                        let value = self.arg_at(range, i, depth)?;
                        if !criterion.accepts(&value, self, depth)? {
                            continue 'row;
                        }
                    }
                    matched += 1;
                    if !count {
                        summary.add(self.arg_at(target, i, depth)?);
                    }
                }
                if count { num(matched as f64) } else { summary.finish(if name.starts_with("AVERAGE") { "AVERAGE" } else { "SUM" }) }
            }
            "INDEX" => {
                len!(2..=3);
                let (height, width) = arg(0)?.shape();
                let row = n!(1) as usize;
                let col = optional!(2, 1.) as usize;
                if row == 0 || col == 0 || row > height || col > width {
                    return Err(REF);
                }
                self.arg_at(arg(0)?, (row - 1) * width + col - 1, depth)
            }
            "MATCH" | "VLOOKUP" | "HLOOKUP" => {
                if name == "MATCH" {
                    len!(2..=3);
                } else {
                    len!(3..=4);
                }
                let needle = v!(0);
                let table = arg(1)?;
                let (h, w) = table.shape();
                if name == "MATCH" && h > 1 && w > 1 {
                    return Err(VALUE);
                }
                let horizontal = name == "HLOOKUP" || name == "MATCH" && h == 1;
                let count = if horizontal { w } else { h };
                let stride = if horizontal { 1 } else { w };
                let approximate = if name == "MATCH" {
                    optional!(2, 0.) as i32
                } else if matches!(name, "VLOOKUP" | "HLOOKUP") {
                    i32::from(optional!(3, 0.) != 0.)
                } else {
                    0
                };
                let mut found = None;
                for i in 0..count {
                    let item = self.arg_at(table, i * stride, depth)?;
                    let order = cmp(&item, &needle);
                    if order.is_eq() {
                        found = Some(i);
                        break;
                    }
                    if approximate > 0 && order.is_lt() || approximate < 0 && order.is_gt() {
                        found = Some(i);
                    }
                }
                let i = found.ok_or(NA)?;
                if name == "MATCH" {
                    return num((i + 1) as f64);
                }
                let k = n!(2) as usize;
                if k == 0 || k > if horizontal { h } else { w } {
                    return Err(REF);
                }
                self.arg_at(table, if horizontal { (k - 1) * w + i } else { i * w + k - 1 }, depth)
            }
            "LEFT" | "RIGHT" | "MID" => {
                len!(1..=3);
                let data = s!(0);
                let (start, count) = if name == "MID" {
                    let first = n!(1);
                    if first < 1. {
                        return Err(VALUE);
                    }
                    (first as usize - 1, n!(2))
                } else {
                    let count = optional!(1, 1.);
                    (if name == "RIGHT" { data.chars().count().saturating_sub(count as usize) } else { 0 }, count)
                };
                if count < 0. {
                    return Err(VALUE);
                }
                text(data.chars().skip(start).take(count as usize).collect())
            }
            "CONCAT" | "CONCATENATE" | "TEXTJOIN" => {
                let joined = name == "TEXTJOIN";
                let sep = if joined { s!(0) } else { String::new() };
                let skip = joined && n!(1) != 0.;
                let mut result = String::new();
                let mut first = true;
                if joined {
                    len!(3..=255);
                }
                let mut append = |v: Value| {
                    let t = v.display();
                    if skip && t.is_empty() {
                        return Ok(());
                    }
                    if !first {
                        result.push_str(&sep);
                    }
                    first = false;
                    result.push_str(&t);
                    if result.len() > MAX_FIELD {
                        return Err(LIMIT);
                    }
                    Ok(())
                };
                if joined && !skip {
                    for arg in &args[2..] {
                        for index in 0..arg.count()? {
                            append(self.arg_at(arg, index, depth)?)?;
                        }
                    }
                } else {
                    self.collect(&args[if joined { 2 } else { 0 }..], depth, append)?;
                }
                text(result)
            }
            "LEN" => num(s!(0).chars().count() as f64),
            "LOWER" => text(s!(0).to_lowercase()),
            "UPPER" => text(s!(0).to_uppercase()),
            "TRIM" => text(s!(0).split_whitespace().collect::<Vec<_>>().join(" ")),
            "SUBSTITUTE" => {
                len!(3..=4);
                let (mut s, old, new) = (s!(0), s!(1), s!(2));
                if old.is_empty() {
                    return text(s);
                }
                if args.len() == 4 {
                    let index = n!(3) as usize;
                    if index == 0 {
                        return Err(VALUE);
                    }
                    if let Some((start, _)) = s.match_indices(&old).nth(index - 1) {
                        s.replace_range(start..start + old.len(), &new);
                    }
                    return text(s);
                }
                if s.matches(&old).count().saturating_mul(new.len()) > MAX_FIELD {
                    return Err(LIMIT);
                }
                text(s.replace(&old, &new))
            }
            "VALUE" => num(s!(0).trim().parse().map_err(|_| VALUE)?),
            "TEXT" => {
                let fmt = s!(1);
                if fmt.len() > 128 {
                    return Err(LIMIT);
                }
                text(crate::format::Style { number: fmt, ..Default::default() }.display(&v!(0)))
            }
            "DATE" => {
                len!(3..=3);
                let (year, month, day) = (n!(0), n!(1), n!(2));
                if !(0.0..10000.).contains(&year) || month.abs() > 120000. || day.abs() > 3652059. {
                    return Err(NUMBER);
                }
                let month = month as i32 - 1;
                let year = year as i32 + (if year < 1900. { 1900 } else { 0 }) + month.div_euclid(12);
                let first = NaiveDate::from_ymd_opt(year, month.rem_euclid(12) as u32 + 1, 1).ok_or(NUMBER)?;
                let date = first.checked_add_signed(chrono::Duration::days(day as i64 - 1)).ok_or(NUMBER)?;
                let serial = format::serial(date);
                if format::date(serial).is_none() {
                    return Err(NUMBER);
                }
                num(serial)
            }
            "TODAY" => {
                len!(0..=0);
                num(format::serial(Local::now().date_naive()))
            }
            "DATEVALUE" => num(format::parse_date(&s!(0)).ok_or(VALUE)?),
            "YEAR" | "MONTH" | "DAY" | "EDATE" | "EOMONTH" => {
                let value = v!(0);
                let serial = match value {
                    Value::Text(t) => format::parse_date(&t).ok_or(VALUE)?,
                    v => v.number()?,
                };
                let d = format::date(serial).ok_or(NUMBER)?;
                match name {
                    "YEAR" => num(d.year() as f64),
                    "MONTH" => num(d.month() as f64),
                    "DAY" => num(d.day() as f64),
                    _ => {
                        let months = n!(1) as i32;
                        let next = if months >= 0 { d.checked_add_months(Months::new(months as u32)) } else { d.checked_sub_months(Months::new(months.unsigned_abs())) }.ok_or(NUMBER)?;
                        let end = if name == "EOMONTH" { next.with_day(1).and_then(|v| v.checked_add_months(Months::new(1))).and_then(|v| v.pred_opt()).ok_or(NUMBER)? } else { next };
                        num(format::serial(end))
                    }
                }
            }
            "PMT" | "PV" | "FV" => {
                len!(3..=5);
                let (rate, periods, amount, other, when) = (n!(0), n!(1), n!(2), optional!(3, 0.), optional!(4, 0.));
                if periods <= 0. || rate <= -1. || (when != 0. && when != 1.) {
                    return Err(NUMBER);
                }
                let growth = (1. + rate).powf(periods);
                let annuity = if rate == 0. { periods } else { (growth - 1.) / rate * (1. + rate * when) };
                num(match name {
                    "PMT" => -(amount * growth + other) / annuity,
                    "PV" => -(amount * annuity + other) / growth,
                    _ => -(other * growth + amount * annuity),
                })
            }
            "NPV" => {
                let rate = n!(0);
                if rate <= -1. {
                    return Err(NUMBER);
                }
                let mut total = 0.;
                let mut factor = 1.;
                self.collect(&args[1..], depth, |v| {
                    if let Value::Number(n) = v {
                        factor *= 1. + rate;
                        total += n / factor;
                    }
                    Ok(())
                })?;
                num(total)
            }
            "ABS" => num(n!(0).abs()),
            "SQRT" => num(n!(0).sqrt()),
            "INT" => num(n!(0).floor()),
            "MOD" => {
                let (a, b) = (n!(0), n!(1));
                if b == 0. {
                    return Err(DIV_ZERO);
                }
                num(a - b * (a / b).floor())
            }
            "ROUND" | "ROUNDUP" | "ROUNDDOWN" => {
                len!(1..=2);
                rounded(n!(0), optional!(1, 0.), name)
            }
            "AND" | "OR" | "NOT" => {
                if args.is_empty() {
                    return Err(SYNTAX);
                }
                let mut matched = name == "AND";
                self.collect(args, depth, |v| {
                    let yes = v.number()? != 0.;
                    matched = match name {
                        "AND" => matched && yes,
                        "OR" => matched || yes,
                        _ => !yes,
                    };
                    Ok(())
                })?;
                num(if matched { 1. } else { 0. })
            }
            _ => Err(NAME),
        }
    }
}
