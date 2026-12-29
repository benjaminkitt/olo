//! Only expressions over this sheet are valid. There is no external data
//! source or command execution, even when a CSV field starts with '='.

use std::{
    collections::{HashMap, HashSet},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};

use crate::sheet::{Cell, Selection, Sheet};

const SYNTAX: &str = "#ERROR!";
const DIV_ZERO: &str = "#DIV/0!";
const REF: &str = "#REF!";
const VALUE: &str = "#VALUE!";
const LIMIT: &str = "#LIMIT!";
const CYCLE: &str = "#CYCLE!";
const NUMBER: &str = "#NUM!";
const NAME: &str = "#NAME?";

#[derive(Clone, Debug, PartialEq)]
pub enum Value {
    Empty,
    Text(Arc<str>),
    Number(f64),
}

type ResultOf<T> = Result<T, &'static str>;
pub type Results = HashMap<Cell, ResultOf<Value>>;

impl Value {
    pub fn plain(text: &str) -> Self {
        if text.is_empty() {
            Self::Empty
        } else if let Some(quoted) = text.strip_prefix('\'') {
            Self::Text(quoted.into())
        } else if let Ok(number) = text.trim().parse::<f64>()
            && number.is_finite()
        {
            Self::Number(number)
        } else {
            Self::Text(text.into())
        }
    }

    pub fn display(&self) -> String {
        match self {
            Self::Empty => String::new(),
            Self::Text(s) => s.to_string(),
            Self::Number(n) if *n == 0.0 => "0".to_owned(),
            Self::Number(n) if n.abs() < 1e-9 || n.abs() >= 1e15 => format!("{n:e}"),
            Self::Number(n) => {
                let decimals = (14 - n.abs().log10().floor() as i32).max(0) as usize;
                let text = format!("{n:.decimals$}");
                if decimals > 0 { text.trim_end_matches('0').trim_end_matches('.').to_owned() } else { text }
            }
        }
    }

    fn number(self) -> ResultOf<f64> {
        match self {
            Self::Empty => Ok(0.0),
            Self::Number(n) => Ok(n),
            Self::Text(_) => Err(VALUE),
        }
    }

    fn finite(n: f64) -> ResultOf<Self> {
        n.is_finite().then_some(Self::Number(n)).ok_or(NUMBER)
    }
}

pub fn calculate(sheet: &Sheet, stop: &AtomicBool, mut progress: impl FnMut(usize)) -> Results {
    let mut calc = Calculation { sheet, stop, results: Results::new(), path: HashSet::new(), remaining: 8_000_000 };
    for (index, &at) in sheet.formulas.keys().enumerate() {
        if stop.load(Ordering::Relaxed) {
            break;
        }
        let result = calc.value(at, 0);
        calc.results.entry(at).or_insert(result);
        if index % 128 == 0 {
            progress(index);
        }
    }
    calc.results
}

struct Calculation<'a> {
    sheet: &'a Sheet,
    stop: &'a AtomicBool,
    results: Results,
    path: HashSet<Cell>,
    remaining: usize,
}

impl Calculation<'_> {
    fn step(&mut self, level: usize) -> ResultOf<()> {
        if level > 64 || self.remaining == 0 || self.stop.load(Ordering::Relaxed) {
            return Err(LIMIT);
        }
        self.remaining -= 1;
        Ok(())
    }

    fn value(&mut self, at: Cell, level: usize) -> ResultOf<Value> {
        self.step(level)?;
        if let Some(cached) = self.results.get(&at) {
            return cached.clone();
        }
        let text = self.sheet.text(at);
        let Some(rest) = text.strip_prefix('=') else { return Ok(Value::plain(text)) };
        if !self.path.insert(at) {
            return Err(CYCLE);
        }
        let mut parser = Parser { rest, calc: self };
        let result = if rest.len() > 4096 { Err(LIMIT) } else { parser.expression(0, level + 1, true).and_then(|value| parser.rest.trim().is_empty().then_some(value).ok_or(SYNTAX)) };
        self.path.remove(&at);
        self.results.insert(at, result.clone());
        result
    }
}

struct Parser<'s, 'c, 'a> {
    rest: &'s str,
    calc: &'c mut Calculation<'a>,
}

impl<'s> Parser<'s, '_, '_> {
    fn eat(&mut self, token: &str) -> bool {
        self.rest = self.rest.trim_start();
        let Some(rest) = self.rest.strip_prefix(token) else { return false };
        self.rest = rest;
        true
    }

    fn read(&mut self, keep: impl Fn(char) -> bool) -> &'s str {
        let (word, rest) = self.rest.split_at(self.rest.find(|c| !keep(c)).unwrap_or(self.rest.len()));
        self.rest = rest;
        word
    }

    fn expression(&mut self, min: u8, level: usize, active: bool) -> ResultOf<Value> {
        self.calc.step(level)?;
        let mut value = self.atom(level, active)?;
        loop {
            self.rest = self.rest.trim_start();
            if self.eat("%") {
                value = Value::Number(value.number()? / 100.0);
                continue;
            }
            let Some((op, precedence)) =
                [("<>", 1), ("<=", 1), (">=", 1), ("=", 1), (">", 1), ("<", 1), ("+", 2), ("-", 2), ("*", 3), ("/", 3), ("^", 5)].into_iter().find(|(op, p)| *p >= min && self.rest.starts_with(*op))
            else {
                return Ok(value);
            };
            self.rest = &self.rest[op.len()..];
            let right = self.expression(if op == "^" { precedence } else { precedence + 1 }, level + 1, active)?;
            if active {
                value = binary(op, value, right)?;
            }
        }
    }

    fn atom(&mut self, level: usize, active: bool) -> ResultOf<Value> {
        if self.eat("#REF!") {
            return if active { Err(REF) } else { Ok(Value::Empty) };
        }
        if self.eat("(") {
            let result = self.expression(0, level + 1, active)?;
            return self.eat(")").then_some(result).ok_or(SYNTAX);
        }
        if self.eat("-") {
            let n = self.expression(4, level + 1, active)?;
            return Value::finite(-n.number()?);
        }
        if self.eat("+") {
            return self.expression(4, level + 1, active);
        }
        if self.eat("\"") {
            let mut text = String::new();
            loop {
                text.push_str(self.read(|c| c != '"'));
                if !self.rest.starts_with('"') {
                    return Err(SYNTAX);
                }
                self.rest = &self.rest[1..];
                if !self.rest.starts_with('"') {
                    return Ok(Value::Text(text.into()));
                }
                text.push('"');
                self.rest = &self.rest[1..];
            }
        }
        if self.rest.starts_with(|c: char| c.is_ascii_digit() || c == '.') {
            let before = self.rest;
            self.read(|c| c.is_ascii_digit() || c == '.');
            if self.rest.starts_with(['e', 'E']) {
                self.rest = &self.rest[1..];
                if self.rest.starts_with(['-', '+']) {
                    self.rest = &self.rest[1..];
                }
                self.read(|c| c.is_ascii_digit());
            }
            let n = before[..before.len() - self.rest.len()].parse().map_err(|_| SYNTAX)?;
            return Value::finite(n);
        }
        let token = self.read(|c| c.is_ascii_alphanumeric() || c == '$');
        if token.is_empty() {
            return Err(SYNTAX);
        }
        if self.eat("(") {
            return self.call(&token.to_ascii_uppercase(), level + 1, active);
        }
        if token.eq_ignore_ascii_case("TRUE") || token.eq_ignore_ascii_case("FALSE") {
            return Ok(Value::Number(if token.len() == 4 { 1. } else { 0. }));
        }
        let at = address(token)?;
        if active { self.calc.value(at, level + 1) } else { Ok(Value::Empty) }
    }

    // A range is a function argument. Walk only the occupied rows and skip
    // empty columns beyond their ends, including in a reversed range.
    fn range(&mut self) -> ResultOf<Option<Selection>> {
        let saved = self.rest;
        self.rest = self.rest.trim_start();
        let left = self.read(|c| c.is_ascii_alphanumeric() || c == '$');
        if !self.eat(":") {
            self.rest = saved;
            return Ok(None);
        }
        self.rest = self.rest.trim_start();
        let right = self.read(|c| c.is_ascii_alphanumeric() || c == '$');
        Ok(Some(Selection { anchor: address(left)?, cursor: address(right)? }))
    }

    fn call(&mut self, name: &str, level: usize, active: bool) -> ResultOf<Value> {
        if name == "IF" {
            let condition = self.expression(0, level, active)?.number()? != 0.;
            if !self.eat(",") {
                return Err(SYNTAX);
            }
            let yes = self.expression(0, level, active && condition)?;
            if !self.eat(",") {
                return Err(SYNTAX);
            }
            let no = self.expression(0, level, active && !condition)?;
            return self.eat(")").then_some(if condition { yes } else { no }).ok_or(SYNTAX);
        }
        if matches!(name, "ABS" | "SQRT" | "ROUND") {
            let arg = self.expression(0, level, active)?.number()?;
            let places = if name == "ROUND" && self.eat(",") { self.expression(0, level, active)?.number()? } else { 0. };
            if !self.eat(")") {
                return Err(SYNTAX);
            }
            if !active {
                return Ok(Value::Empty);
            }
            return match name {
                "ABS" => Value::finite(arg.abs()),
                "SQRT" => Value::finite(arg.sqrt()),
                _ => {
                    let factor = 10f64.powf(places.trunc());
                    Value::finite((arg * factor).round() / factor)
                }
            };
        }
        let mut summary = Summary::default();
        loop {
            if let Some(range) = self.range()? {
                if active {
                    for (at, text) in self.calc.sheet.range(range) {
                        if text.is_empty() {
                            self.calc.step(level)?;
                        } else {
                            summary.add(self.calc.value(at, level)?);
                        }
                    }
                }
            } else {
                summary.add(self.expression(0, level, active)?);
            }
            if self.eat(")") {
                break;
            }
            if !self.eat(",") {
                return Err(SYNTAX);
            }
        }
        if active { summary.finish(name) } else { Ok(Value::Empty) }
    }
}

pub fn address(token: &str) -> ResultOf<Cell> {
    let token = token.strip_prefix('$').unwrap_or(token);
    let split = token.find(|c: char| !c.is_ascii_alphabetic()).ok_or(NAME)?;
    if split == 0 {
        return Err(REF);
    }
    let mut col = 0usize;
    for letter in token[..split].bytes() {
        col = col.checked_mul(26).and_then(|n| n.checked_add(usize::from(letter.to_ascii_uppercase() - b'A' + 1))).ok_or(REF)?;
    }
    let row = token[split..].strip_prefix('$').unwrap_or(&token[split..]).parse::<usize>().map_err(|_| REF)?;
    let at = Cell { row: row.checked_sub(1).ok_or(REF)?, col: col - 1 };
    at.valid().then_some(at).ok_or(REF)
}

/// Shift only references, including both ends of ranges. A dollar sign
/// fixes one coordinate. Text inside double quotes is never a reference.
pub fn copied(text: &str, from: Cell, to: Cell) -> Arc<str> {
    if !text.starts_with('=') || from == to {
        return text.into();
    }
    let mut result = String::with_capacity(text.len());
    let mut quoted = false;
    let mut rest = text;
    while let Some(first) = rest.chars().next() {
        let token = |c: char| c.is_ascii_alphanumeric() || c == '$';
        if quoted || !token(first) {
            quoted ^= first == '"';
            result.push(first);
            rest = &rest[first.len_utf8()..];
            continue;
        }
        let (word, tail) = rest.split_at(rest.find(|c| !token(c)).unwrap_or(rest.len()));
        rest = tail;
        let Ok(cell) = address(word) else {
            result.push_str(word);
            continue;
        };
        let fixed_col = word.starts_with('$');
        let fixed_row = word[1..].contains('$');
        let row = if fixed_row { Some(cell.row) } else { (cell.row + to.row).checked_sub(from.row) };
        let col = if fixed_col { Some(cell.col) } else { (cell.col + to.col).checked_sub(from.col) };
        if let (Some(row), Some(col)) = (row, col)
            && (Cell { row, col }).valid()
        {
            if fixed_col {
                result.push('$');
            }
            result.push_str(&crate::sheet::column(col));
            if fixed_row {
                result.push('$');
            }
            result.push_str(&(row + 1).to_string());
        } else {
            result.push_str(REF);
        }
    }
    result.into()
}

fn binary(op: &str, left: Value, right: Value) -> ResultOf<Value> {
    if op == "=" || op == "<>" {
        let same = match (&left, &right) {
            (Value::Text(a), Value::Text(b)) => a.eq_ignore_ascii_case(b),
            _ => left == right,
        };
        return Ok(Value::Number(if same == (op == "=") { 1. } else { 0. }));
    }
    let (a, b) = (left.number()?, right.number()?);
    Value::finite(match op {
        "+" => a + b,
        "-" => a - b,
        "*" => a * b,
        "/" if b == 0. => return Err(DIV_ZERO),
        "/" => a / b,
        "^" => a.powf(b),
        "<" => u8::from(a < b) as f64,
        ">" => u8::from(a > b) as f64,
        "<=" => u8::from(a <= b) as f64,
        ">=" => u8::from(a >= b) as f64,
        _ => return Err(SYNTAX),
    })
}

#[derive(Default)]
pub struct Summary {
    pub sum: f64,
    pub count: usize,
    filled: usize,
    min: f64,
    max: f64,
    product: f64,
}

impl Summary {
    pub fn add(&mut self, value: Value) {
        if !matches!(value, Value::Empty) {
            self.filled += 1;
        }
        if let Value::Number(n) = value {
            self.sum += n;
            if self.count == 0 {
                self.min = n;
                self.max = n;
                self.product = n;
            } else {
                self.min = self.min.min(n);
                self.max = self.max.max(n);
                self.product *= n;
            }
            self.count += 1;
        }
    }

    fn finish(&self, name: &str) -> ResultOf<Value> {
        Value::finite(match name {
            "SUM" => self.sum,
            "AVERAGE" if self.count == 0 => return Err(DIV_ZERO),
            "AVERAGE" => self.sum / self.count as f64,
            "MIN" => self.min,
            "MAX" => self.max,
            "COUNT" => self.count as f64,
            "COUNTA" => self.filled as f64,
            "PRODUCT" => self.product,
            _ => return Err(NAME),
        })
    }
}
