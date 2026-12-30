//! Pure counterpart of DeskCalc's evaluator in apps/deskcalc/src/expr.rs.
//! The parity test runs both versions. The runtime bounds parser depth
//! and work before entering recursive branches.

pub(super) const MAX_BYTES: usize = 4096;
const MAX_DEPTH: usize = 32;

#[derive(Debug, Clone, PartialEq)]
enum Tok {
    Num(f64),
    Ident(String),
    Op(char),
}

fn lex(s: &str) -> Result<Vec<Tok>, String> {
    let chars: Vec<char> = s.chars().collect();
    let mut out = Vec::new();
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        if c.is_whitespace() {
            i += 1;
        } else if c.is_ascii_digit() || c == '.' {
            let start = i;
            while i < chars.len() && (chars[i].is_ascii_digit() || chars[i] == '.') {
                i += 1;
            }
            // Exponents start with E or e, an optional sign, then digits.
            if i < chars.len() && (chars[i] == 'e' || chars[i] == 'E') {
                let mut j = i + 1;
                if j < chars.len() && (chars[j] == '+' || chars[j] == '-') {
                    j += 1;
                }
                if j < chars.len() && chars[j].is_ascii_digit() {
                    while j < chars.len() && chars[j].is_ascii_digit() {
                        j += 1;
                    }
                    i = j;
                }
            }
            let text: String = chars[start..i].iter().collect();
            let n = text.parse::<f64>().map_err(|_| format!(/* words */ "“{text}” isn’t a number"))?;
            out.push(Tok::Num(n));
        } else if c.is_alphabetic() || c == 'π' {
            if c == 'π' {
                out.push(Tok::Ident("pi".into()));
                i += 1;
                continue;
            }
            let start = i;
            while i < chars.len() && chars[i].is_alphanumeric() && chars[i] != 'π' {
                i += 1;
            }
            out.push(Tok::Ident(chars[start..i].iter().collect::<String>().to_lowercase()));
        } else {
            let op = match c {
                '×' | '*' => '*',
                '÷' | '/' => '/',
                '−' | '-' => '-',
                '+' | '%' | '^' | '!' | '(' | ')' => c,
                ',' => return Err(/* words */ "use . for decimals".into()),
                _ => return Err(format!(/* words */ "“{c}” isn’t understood")),
            };
            out.push(Tok::Op(op));
            i += 1;
        }
    }
    Ok(out)
}

const FUNCTIONS: &[&str] = &["sin", "cos", "tan", "asin", "acos", "atan", "sinh", "cosh", "tanh", "ln", "log", "exp", "sqrt", "cbrt", "ceil", "floor", "abs", "round"];

struct Parser<'a> {
    toks: &'a [Tok],
    at: usize,
    degrees: bool,
}

impl Parser<'_> {
    fn peek(&self) -> Option<&Tok> {
        self.toks.get(self.at)
    }

    fn eat(&mut self, op: char) -> bool {
        if self.peek() == Some(&Tok::Op(op)) {
            self.at += 1;
            true
        } else {
            false
        }
    }

    fn expr(&mut self, depth: usize) -> Result<f64, String> {
        let mut v = self.term(depth)?;
        loop {
            if self.eat('+') {
                v += self.term(depth)?;
            } else if self.eat('-') {
                v -= self.term(depth)?;
            } else {
                return Ok(v);
            }
        }
    }

    // Implicit multiplication accepts identifiers and parentheses.
    // Two numbers separated by spaces still signal a typo.
    fn starts_factor(&self) -> bool {
        matches!(self.peek(), Some(Tok::Ident(_) | Tok::Op('(')))
    }

    fn term(&mut self, depth: usize) -> Result<f64, String> {
        let mut v = self.unary(depth)?;
        loop {
            if self.eat('*') {
                v *= self.unary(depth)?;
            } else if self.eat('/') {
                let d = self.unary(depth)?;
                if d == 0.0 {
                    return Err(/* words */ "Can’t divide by zero".into());
                }
                v /= d;
            } else if self.eat('%') {
                let d = self.unary(depth)?;
                if d == 0.0 {
                    return Err(/* words */ "Can’t divide by zero".into());
                }
                v %= d;
            } else if self.starts_factor() {
                v *= self.power(depth)?;
            } else {
                return Ok(v);
            }
        }
    }

    fn unary(&mut self, depth: usize) -> Result<f64, String> {
        let mut negative = false;
        loop {
            if self.eat('-') {
                negative = !negative;
            } else if !self.eat('+') {
                break;
            }
        }
        let v = self.power(depth)?;
        Ok(if negative { -v } else { v })
    }

    fn power(&mut self, depth: usize) -> Result<f64, String> {
        // Every recursive path comes through power, including a chain
        // of functions without parentheses such as sin cos tan 1.
        if depth >= MAX_DEPTH {
            return Err(/* words */ "Expression is nested too deeply".into());
        }
        let base = self.postfix(depth)?;
        if self.eat('^') {
            // Powers associate to the right. DeskCalc accepts a signed
            // exponent in 2^-1 and evaluates -2^2 as -(2^2).
            let exp = self.unary(depth + 1)?;
            return Ok(base.powf(exp));
        }
        Ok(base)
    }

    fn postfix(&mut self, depth: usize) -> Result<f64, String> {
        let mut v = self.primary(depth)?;
        while self.eat('!') {
            v = factorial(v)?;
        }
        Ok(v)
    }

    fn primary(&mut self, depth: usize) -> Result<f64, String> {
        match self.peek().cloned() {
            Some(Tok::Num(n)) => {
                self.at += 1;
                Ok(n)
            }
            Some(Tok::Op('(')) => {
                self.at += 1;
                let v = self.expr(depth + 1)?;
                // DeskCalc accepts a missing final parenthesis in "sin(30".
                if !self.eat(')') && self.peek().is_some() {
                    return Err(/* words */ "Missing )".into());
                }
                Ok(v)
            }
            Some(Tok::Ident(name)) => {
                self.at += 1;
                match name.as_str() {
                    "pi" => Ok(std::f64::consts::PI),
                    "e" => Ok(std::f64::consts::E),
                    f if FUNCTIONS.contains(&f) => {
                        if self.peek().is_none() {
                            return Err(format!(/* words */ "{f} of what?"));
                        }
                        let x = self.power(depth + 1)?;
                        self.apply(f, x)
                    }
                    other => Err(format!(/* words */ "“{other}” isn’t known")),
                }
            }
            Some(Tok::Op(c)) => Err(format!(/* words */ "Unexpected “{c}”")),
            None => Err(/* words */ "Incomplete expression".into()),
        }
    }

    fn apply(&self, f: &str, x: f64) -> Result<f64, String> {
        let (to_rad, from_rad) = if self.degrees { (std::f64::consts::PI / 180.0, 180.0 / std::f64::consts::PI) } else { (1.0, 1.0) };
        let v = match f {
            "sin" => exact_trig((x * to_rad).sin()),
            "cos" => exact_trig((x * to_rad).cos()),
            "tan" => {
                let c = exact_trig((x * to_rad).cos());
                if c == 0.0 {
                    return Err(/* words */ "tan is undefined there".into());
                }
                exact_trig((x * to_rad).sin()) / c
            }
            "asin" => x.asin() * from_rad,
            "acos" => x.acos() * from_rad,
            "atan" => x.atan() * from_rad,
            "sinh" => x.sinh(),
            "cosh" => x.cosh(),
            "tanh" => x.tanh(),
            "ln" => x.ln(),
            "log" => x.log10(),
            "exp" => x.exp(),
            "sqrt" => x.sqrt(),
            "cbrt" => x.cbrt(),
            "ceil" => x.ceil(),
            "floor" => x.floor(),
            "abs" => x.abs(),
            "round" => x.round(),
            _ => unreachable!(),
        };
        if v.is_nan() {
            return Err(format!(/* words */ "{f} is undefined there"));
        }
        Ok(v)
    }
}

// Round tiny trigonometric residues such as sin(180°) to zero.
fn exact_trig(v: f64) -> f64 {
    if v.abs() < 1e-15 { 0.0 } else { v }
}

fn factorial(v: f64) -> Result<f64, String> {
    if v < 0.0 || v.fract() != 0.0 {
        return Err(/* words */ "! needs a whole number".into());
    }
    if v > 170.0 {
        return Ok(f64::INFINITY);
    }
    Ok((1..=v as u32).fold(1.0, |a, k| a * k as f64))
}

pub(super) fn eval(text: &str, degrees: bool) -> Result<f64, String> {
    if text.len() > MAX_BYTES {
        return Err(/* words */ "Expression is too long".into());
    }
    let toks = lex(text)?;
    if toks.is_empty() {
        return Err(/* words */ "Nothing to calculate".into());
    }
    let mut p = Parser { toks: &toks, at: 0, degrees };
    let v = p.expr(0)?;
    // DeskCalc ignores extra trailing closing parentheses.
    while p.eat(')') {}
    if p.at < toks.len() {
        return Err(/* words */ "Unexpected input".into());
    }
    if v.is_nan() {
        return Err(/* words */ "Not a number".into());
    }
    Ok(v)
}

/// DeskCalc displays up to 15 significant digits, using exponent
/// notation outside its fixed-point range.
pub(super) fn format(v: f64) -> String {
    if v.is_infinite() {
        return if v > 0.0 { "inf".into() } else { "-inf".into() };
    }
    if v == 0.0 {
        return "0".into();
    }
    let mag = v.abs().log10().floor() as i32;
    if !(-6..15).contains(&mag) {
        let s = format!("{v:.14e}");
        let (m, e) = s.split_once('e').unwrap_or((&s, "0"));
        let m = m.trim_end_matches('0').trim_end_matches('.');
        let e: i32 = e.parse().unwrap_or(0);
        return format!("{m}E{e}");
    }
    let decimals = (14 - mag).clamp(0, 20) as usize;
    let s = format!("{v:.decimals$}");
    let s = if s.contains('.') { s.trim_end_matches('0').trim_end_matches('.').to_owned() } else { s };
    if s == "-0" { "0".into() } else { s }
}
