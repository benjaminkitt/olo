//! Only expressions over this workbook are valid. There is no external data
//! source or command execution, even when a CSV field starts with '='.

use std::{
    collections::{HashMap, HashSet},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};

mod functions;
pub use crate::references::copied;
pub(crate) use functions::matches;

use crate::{
    references,
    sheet::Cell,
    workbook::{NamedRange, Workbook},
};
use functions::Argument;

const SYNTAX: &str = "#ERROR!";
const NA: &str = "#N/A";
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

#[cfg(test)]
pub fn calculate(sheet: &crate::sheet::Sheet, stop: &AtomicBool, progress: impl FnMut(usize)) -> Results {
    calculate_book(&Workbook::single(sheet.clone()), stop, progress)
}

pub fn calculate_book(book: &Workbook, stop: &AtomicBool, mut progress: impl FnMut(usize)) -> Results {
    let mut calc = Calculation { book, stop, results: HashMap::new(), path: HashSet::new(), remaining: 8_000_000 };
    let mut results = Results::new();
    for (index, &at) in book.sheet().formulas.keys().enumerate() {
        if stop.load(Ordering::Relaxed) {
            break;
        }
        let result = calc.value(book.active, at, 0);
        results.insert(at, result);
        if index % 128 == 0 {
            progress(index);
        }
    }
    results
}

struct Calculation<'a> {
    book: &'a Workbook,
    stop: &'a AtomicBool,
    results: HashMap<(usize, Cell), ResultOf<Value>>,
    path: HashSet<(usize, Cell)>,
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

    fn value(&mut self, sheet: usize, at: Cell, level: usize) -> ResultOf<Value> {
        self.step(level)?;
        let key = (sheet, at);
        if let Some(value) = self.results.get(&key) {
            return value.clone();
        }
        let src = self.book.sheets.get(sheet).ok_or(REF)?;
        let text = src.text(at);
        let Some(rest) = text.strip_prefix('=') else { return Ok(Value::plain(text)) };
        if !self.path.insert(key) {
            return Err(CYCLE);
        }
        let mut parser = Parser { rest, calc: self, sheet };
        let result = if rest.len() > 4096 { Err(LIMIT) } else { parser.expression(0, level + 1, true).and_then(|v| parser.rest.trim().is_empty().then_some(v).ok_or(SYNTAX)) };
        self.path.remove(&key);
        self.results.insert(key, result.clone());
        result
    }
}

struct Parser<'s, 'c, 'a> {
    rest: &'s str,
    sheet: usize,
    calc: &'c mut Calculation<'a>,
}

impl<'s> Parser<'s, '_, '_> {
    fn eat(&mut self, token: &str) -> bool {
        self.rest = self.rest.trim_start();
        let Some(rest) = self.rest.strip_prefix(token) else { return false };
        self.rest = rest;
        true
    }

    fn separator(&mut self) -> bool {
        self.eat(",") || self.eat(";")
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
            let Some((op, precedence)) = [("<>", 1), ("<=", 1), (">=", 1), ("=", 1), (">", 1), ("<", 1), ("&", 2), ("+", 3), ("-", 3), ("*", 4), ("/", 4), ("^", 6)]
                .into_iter()
                .find(|(op, p)| *p >= min && self.rest.starts_with(*op))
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
        if self.rest.trim_start().starts_with('#') {
            for error in [REF, NA, NUMBER, DIV_ZERO, VALUE, NAME] {
                if self.eat(error) {
                    return if active { Err(error) } else { Ok(Value::Empty) };
                }
            }
        }
        if self.eat("(") {
            let result = self.expression(0, level + 1, active)?;
            return self.eat(")").then_some(result).ok_or(SYNTAX);
        }
        if self.eat("-") {
            let n = self.expression(5, level + 1, active)?;
            return Value::finite(-n.number()?);
        }
        if self.eat("+") {
            return self.expression(5, level + 1, active);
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
                    return Ok(if active { Value::Text(text.into()) } else { Value::Empty });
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
            return if active { Value::finite(n) } else { Ok(Value::Empty) };
        }
        if let Some(reference) = self.reference(active)? {
            if !active {
                return Ok(Value::Empty);
            }
            if reference.range.count() != 1 {
                return Err(VALUE);
            }
            return self.calc.value(reference.sheet, reference.range.anchor, level + 1);
        }
        let token = self.read(|c| c.is_alphanumeric() || matches!(c, '_' | '$' | '.'));
        if token.is_empty() {
            return Err(SYNTAX);
        }
        if self.eat("(") {
            return self.call(&token.to_ascii_uppercase(), level + 1, active);
        }
        if token.eq_ignore_ascii_case("TRUE") || token.eq_ignore_ascii_case("FALSE") {
            return Ok(Value::Number(if token.len() == 4 { 1. } else { 0. }));
        }
        if !active {
            return Ok(Value::Empty);
        }
        let at = address(token)?;
        self.calc.value(self.sheet, at, level + 1)
    }

    fn reference(&mut self, active: bool) -> ResultOf<Option<NamedRange>> {
        self.rest = self.rest.trim_start();
        if let Some((r, len)) = references::parse(self.rest) {
            let sheet = match r.sheet.as_ref() {
                Some(name) if active => self.calc.book.index(name).ok_or(REF)?,
                _ => self.sheet,
            };
            self.rest = &self.rest[len..];
            return Ok(Some(NamedRange { sheet, range: r.selection() }));
        }
        if !self.calc.book.names.is_empty() {
            let saved = self.rest;
            let name = self.read(|c| c.is_alphanumeric() || c == '_');
            if !self.rest.trim_start().starts_with('(')
                && let Some(range) = self.calc.book.names.get(&name.to_ascii_uppercase())
            {
                return Ok(Some(*range));
            }
            self.rest = saved;
        }
        Ok(None)
    }

    fn argument(&mut self, level: usize, active: bool) -> ResultOf<Argument> {
        let saved = self.rest;
        if let Some(r) = self.reference(active)?
            && self.rest.trim_start().starts_with([',', ';', ')'])
        {
            return Ok(Argument::Range(r));
        }
        self.rest = saved;
        self.expression(0, level, active).map(Argument::Scalar)
    }

    fn call(&mut self, name: &str, level: usize, active: bool) -> ResultOf<Value> {
        if name == "IF" {
            let condition = self.expression(0, level, active)?.number()? != 0.;
            if !self.separator() {
                return Err(SYNTAX);
            }
            let yes = self.expression(0, level, active && condition)?;
            if self.eat(")") {
                return Ok(if condition { yes } else { Value::Number(0.) });
            }
            if !self.separator() {
                return Err(SYNTAX);
            }
            let no = self.expression(0, level, active && !condition)?;
            return self.eat(")").then_some(if condition { yes } else { no }).ok_or(SYNTAX);
        }
        if matches!(name, "IFERROR" | "IFNA") {
            let start = self.rest;
            let value = self.expression(0, level, active);
            let fallback = match value.as_ref() {
                Ok(_) => false,
                Err(&error) if error == NA || name == "IFERROR" && matches!(error, REF | NUMBER | DIV_ZERO | VALUE | NAME) => {
                    // An error can occur halfway through the first
                    // expression. Consume its syntax without evaluating
                    // the remaining references or hiding a parse error.
                    self.rest = start;
                    self.expression(0, level, false)?;
                    true
                }
                Err(&error) => return Err(error),
            };
            if !self.separator() {
                return Err(SYNTAX);
            }
            let alternative = self.expression(0, level, active && fallback)?;
            if !self.eat(")") {
                return Err(SYNTAX);
            }
            return if fallback { Ok(alternative) } else { value };
        }
        if name == "XLOOKUP" {
            let needle = self.argument(level, active)?;
            if !self.separator() {
                return Err(SYNTAX);
            }
            let labels = self.argument(level, active)?;
            if !self.separator() {
                return Err(SYNTAX);
            }
            let output = self.argument(level, active)?;
            let found = if active { self.calc.xlookup(&needle, &labels, &output, level)? } else { Some(Value::Empty) };
            let fallback = if self.separator() { Some(self.expression(0, level, active && found.is_none())?) } else { None };
            if !self.eat(")") {
                return Err(SYNTAX);
            }
            return found.or(fallback).ok_or(NA);
        }
        let mut args = Vec::new();
        if !self.eat(")") {
            loop {
                if args.len() >= 255 {
                    return Err(LIMIT);
                }
                args.push(self.argument(level, active)?);
                if self.eat(")") {
                    break;
                }
                if !self.separator() {
                    return Err(SYNTAX);
                }
            }
        }
        if !active {
            return Ok(Value::Empty);
        }
        self.calc.function(name, &args, level)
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

fn binary(op: &str, left: Value, right: Value) -> ResultOf<Value> {
    if op == "&" {
        let s = left.display() + &right.display();
        if s.len() > crate::sheet::MAX_FIELD {
            return Err(LIMIT);
        }
        return Ok(Value::Text(s.into()));
    }
    if matches!(op, "=" | "<>" | "<" | ">" | "<=" | ">=") {
        let order = functions::cmp(&left, &right);
        let matched = match op {
            "=" => order.is_eq(),
            "<>" => !order.is_eq(),
            "<" => order.is_lt(),
            ">" => order.is_gt(),
            "<=" => !order.is_gt(),
            _ => !order.is_lt(),
        };
        return Ok(Value::Number(u8::from(matched) as f64));
    }
    let (a, b) = (left.number()?, right.number()?);
    Value::finite(match op {
        "+" => a + b,
        "-" => a - b,
        "*" => a * b,
        "/" if b == 0. => return Err(DIV_ZERO),
        "/" => a / b,
        "^" => a.powf(b),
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
