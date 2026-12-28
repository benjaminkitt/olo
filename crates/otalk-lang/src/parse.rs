//! Recursive-descent parser with error recovery so multiple syntax errors are reported in one pass.

use std::ops::Range;
use std::sync::Arc;

use crate::ast::*;
use crate::lex::{Piece, Tok, Token, lex, lex_from};
use crate::problem::{Problem, Span, closest};

type Res<T> = Result<T, Problem>;

pub fn parse(source: &str) -> (File, Vec<Problem>) {
    parse_files(source, crate::files::beside(source))
}

/// Parses concatenated multi-file source, allowing top-level app members within `beside`.
pub fn parse_files(source: &str, beside: Range<usize>) -> (File, Vec<Problem>) {
    let toks = match lex(source) {
        Ok(t) => t,
        Err(p) => return (File::default(), vec![p]),
    };
    parse_tokens(source, beside, toks, false)
}

pub(crate) fn parse_tokens(source: &str, beside: Range<usize>, toks: Vec<Token>, member_module: bool) -> (File, Vec<Problem>) {
    let mut p = Parser { source, toks, i: 0, problems: Vec::new(), no_block: false, guard: false, deep: 0, beside, parts_for: Vec::new() };
    let file = p.file(member_module);
    (file, p.problems)
}

/// Parses a standalone expression (used for setting effects and query filters).
pub fn parse_expr(source: &str) -> Res<Expr> {
    let mut p = Parser { source, toks: lex(source)?, i: 0, problems: Vec::new(), no_block: false, guard: false, deep: 0, beside: 0..0, parts_for: Vec::new() };
    let e = p.expr()?;
    match p.tok() {
        Tok::End => Ok(e),
        _ => Err(p.unexpected("the end")),
    }
}

/// Parses a standalone type expression from standard library tables.
pub fn parse_type(source: &str) -> Res<TypeExpr> {
    Parser { source, toks: lex(source)?, i: 0, problems: Vec::new(), no_block: false, guard: false, deep: 0, beside: 0..0, parts_for: Vec::new() }.ty()
}

/// Parses parameter list and optional return type from standard library tables.
pub fn parse_params(source: &str) -> Res<(Vec<Param>, Option<TypeExpr>)> {
    let mut p = Parser { source, toks: lex(source)?, i: 0, problems: Vec::new(), no_block: false, guard: false, deep: 0, beside: 0..0, parts_for: Vec::new() };
    p.signature()
}

struct Parser<'a> {
    source: &'a str,
    toks: Vec<Token>,
    i: usize,
    problems: Vec<Problem>,
    /// True inside `if`/`for`/`while` headers where `{` opens the body rather than a trailing
    /// block.
    no_block: bool,
    /// In a pattern or its guard, `=>` starts the arm body.
    guard: bool,
    deep: usize,
    /// Byte range where top-level app declarations are allowed outside `app Name { ... }`.
    beside: Range<usize>,
    /// Spec line IDs attached to UI sub-expressions inside the current view.
    parts_for: Vec<Name>,
}

const MEMBERS: &[&str] = &[
    "needs",
    "setting",
    "keep",
    "state",
    "on",
    "fn",
    "action",
    "task",
    "view",
    "offer",
    "convert",
    "busy",
    "menus",
    "opens",
    "also_opens",
    "record",
    "enum",
    "kind",
    "extend",
    "let",
    "title",
    "icon",
    "width",
    "height",
    "min_width",
    "min_height",
    "category",
    "check",
    "lens",
    "app",
    "static",
];
const ABOUT: &[&str] = &["title", "icon", "width", "height", "min_width", "min_height", "category"];

impl Parser<'_> {
    fn tok(&self) -> &Tok {
        &self.toks[self.i].tok
    }
    fn at(&self) -> Span {
        self.toks[self.i].at
    }
    fn first(&self) -> bool {
        self.toks[self.i].first
    }
    fn last(&self) -> Span {
        if self.i == 0 { self.at() } else { self.toks[self.i - 1].at }
    }
    fn peek(&self, n: usize) -> &Token {
        &self.toks[(self.i + n).min(self.toks.len() - 1)]
    }
    fn next(&mut self) -> Token {
        let t = self.toks[self.i].clone();
        if self.i + 1 < self.toks.len() {
            self.i += 1;
        }
        t
    }
    fn is(&self, sign: &str) -> bool {
        matches!(self.tok(), Tok::Sign(s) if *s == sign)
    }
    fn is_word(&self, word: &str) -> bool {
        matches!(self.tok(), Tok::Name(n) if &**n == word)
    }
    fn eat(&mut self, sign: &str) -> bool {
        let yes = self.is(sign);
        if yes {
            self.next();
        }
        yes
    }
    fn eat_word(&mut self, word: &str) -> bool {
        let yes = self.is_word(word);
        if yes {
            self.next();
        }
        yes
    }

    fn here(&self) -> String {
        match self.tok() {
            Tok::End => "the end of the code".into(),
            _ => format!("`{}`", self.at().of(self.source).lines().next().unwrap_or_default()),
        }
    }
    fn unexpected(&self, wanted: &str) -> Problem {
        Problem::new(self.at(), format!("Expected {wanted}, but found {}.", self.here()))
    }
    fn want(&mut self, sign: &'static str) -> Res<Span> {
        if self.is(sign) {
            return Ok(self.next().at);
        }
        let mut p = self.unexpected(&format!("`{sign}`"));
        if matches!(sign, ")" | "]" | "}" | "=" | ":") {
            p = p.fix(format!("add the missing `{sign}`"), self.last().after(), sign);
        }
        Err(p)
    }
    fn name(&mut self, what: &str) -> Res<Name> {
        match self.tok().clone() {
            Tok::Name(text) => Ok(Name { text, at: self.next().at }),
            _ => Err(self.unexpected(what)),
        }
    }
    fn rule_id(&mut self) -> Res<Name> {
        let mut id = self.name("a rule ID, such as `hours.week.totals`")?;
        while self.eat(".") {
            let part = self.name("a name after the dot")?;
            if id.at.end + 1 != part.at.start {
                return Err(Problem::new(id.at.to(part.at), "Keep dots together with the words in a rule ID."));
            }
            id.at = id.at.to(part.at);
        }
        id.text = id.at.of(self.source).into();
        Ok(id)
    }

    fn plain_text(&mut self, what: &str) -> Res<(Arc<str>, Span)> {
        let at = self.at();
        match self.tok().clone() {
            Tok::Text(p) => {
                self.next();
                match p.as_slice() {
                    [Piece::Plain(s)] => Ok((s.as_str().into(), at)),
                    _ => Err(Problem::new(at, format!("{what} is a fixed sentence, without code inside."))),
                }
            }
            _ => Err(self.unexpected(&format!("{what} in quotes"))),
        }
    }

    // ---- the file ----

    fn file(&mut self, member_module: bool) -> File {
        let mut f = File { app: member_module.then(App::default), ..Default::default() };
        while !matches!(self.tok(), Tok::End) {
            let from = self.i;
            let mut app = f.app.take();
            if let Err(p) = self.item(&mut f, &mut app, false) {
                self.problems.push(p);
                self.recover(from);
            }
            f.app = app;
        }
        f
    }

    /// Skips tokens until the next likely top-level declaration after a syntax error.
    fn recover(&mut self, from: usize) {
        self.deep = 0;
        self.no_block = false;
        // Track brace depth from the error site to find the end of the broken block.
        let mut depth = 0i32;
        for t in &self.toks[from..self.i] {
            match t.tok {
                Tok::Sign("{") => depth += 1,
                Tok::Sign("}") => depth -= 1,
                _ => {}
            }
        }
        if self.i == from {
            self.next();
        }
        loop {
            match self.tok() {
                Tok::End => return,
                Tok::Sign("{") => depth += 1,
                Tok::Sign("}") => {
                    depth -= 1;
                    if depth < 0 {
                        return;
                    }
                    if depth == 0 {
                        self.next();
                        return;
                    }
                }
                Tok::Name(n) if depth == 0 && self.first() && MEMBERS.contains(&&**n) => return,
                Tok::Doc(_) if depth == 0 => return,
                _ => {}
            }
            self.next();
        }
    }

    fn item(&mut self, f: &mut File, app: &mut Option<App>, inside: bool) -> Res<()> {
        let mut doc: Option<Arc<str>> = None;
        while let Tok::Doc(d) = self.tok().clone() {
            doc = Some(match doc {
                Some(old) => format!("{old} {d}").into(),
                None => d,
            });
            self.next();
        }
        let at = self.at();
        let word = match self.tok().clone() {
            Tok::Name(n) => n,
            Tok::End => return Ok(()),
            Tok::Sign("}") => {
                self.next();
                return Err(Problem::new(at, "This `}` has no matching `{`.").fix("take it out", at, ""));
            }
            _ => return Err(self.unexpected("a part of an app, such as `state`, `fn` or `view`")),
        };
        match &*word {
            "app" => {
                if inside || app.is_some() {
                    return Err(Problem::new(at, "There is only one `app { … }` block, and it goes in `app.otalk`.").help("In other files, write parts such as `state` and `fn` at the top level."));
                }
                self.next();
                let name = self.name("the app's name")?;
                *app = Some(App { name: name.clone(), at: name.at, ..Default::default() });
                self.want("{")?;
                while !self.is("}") {
                    if matches!(self.tok(), Tok::End) {
                        return Err(Problem::new(name.at, format!("`app {}` is never closed.", &*name)).fix("add the missing `}`", self.at(), "}\n"));
                    }
                    let from = self.i;
                    if let Err(p) = self.item(f, app, true) {
                        self.problems.push(p);
                        self.recover(from);
                    }
                }
                self.next();
            }
            "record" => {
                self.next();
                let r = self.record(doc, false)?;
                f.records.push(r);
            }
            "kind" => {
                self.next();
                let r = self.record(doc, true)?;
                f.kinds.push(r);
            }
            "extend" => {
                self.next();
                let r = self.record(doc, true)?;
                f.extends.push(r);
            }
            "enum" => {
                self.next();
                let e = self.enumeration(doc)?;
                f.enums.push(e);
            }
            "fn" | "action" | "task" | "offer" => {
                let func = self.function(doc)?;
                f.fns.push(func);
            }
            "view" if matches!(self.peek(1).tok, Tok::Name(_)) && !matches!(&self.peek(1).tok, Tok::Name(n) if &**n == "for") => {
                let func = self.function(doc)?;
                f.fns.push(func);
            }
            "let" => {
                self.next();
                let name = self.name("a name")?;
                let ty = if self.eat(":") { Some(self.ty()?) } else { None };
                self.want("=")?;
                let value = self.expr()?;
                f.lets.push((name, ty, value));
            }
            "check" => {
                self.next();
                let line = self.rule_id()?;
                let (how, _) = self.plain_text("how it was checked")?;
                let body = self.block()?;
                f.checks.push(Check { line, how, body, at: at.to(self.last()) });
            }
            "lens" => {
                let l = self.lens()?;
                f.lenses.push(l);
            }
            _ => {
                let inside = inside || self.beside.contains(&(at.start as usize));
                let Some(app) = app.as_mut().filter(|_| inside) else {
                    if MEMBERS.contains(&&*word) {
                        return Err(Problem::new(at, format!("`{word}` belongs inside `app Name {{ … }}`, or in another file of the app.")));
                    }
                    return Err(self.not_a_member(&word, at));
                };
                self.member(app, &word, at)?;
            }
        }
        Ok(())
    }

    fn not_a_member(&self, word: &str, at: Span) -> Problem {
        let p = Problem::new(at, format!("An app has no part called `{word}`."));
        if matches!(word, "const" | "final" | "static" | "let") {
            return p.help(
                "Put constants outside `app { … }`, as in `let sizes = [1, 1.5, 2]`. If the user should be able \
             to change it, use a `setting`.",
            );
        }
        let meant = match word {
            "func" | "function" | "def" => Some("fn"),
            "var" => Some("state"),
            "struct" | "class" | "type" | "data" => Some("record"),
            "import" | "use" | "uses" | "need" => Some("needs"),
            "render" | "body" => Some("view"),
            _ => closest(word, MEMBERS.iter().copied()),
        };
        let p = p.help("The parts are needs, setting, keep, state, on, fn, action, task, view, busy, record, enum, kind, extend, offer, convert, check and lens.");
        match meant {
            Some(m) => p.fix(format!("did you mean `{m}`"), at, m),
            None => p,
        }
    }

    fn member(&mut self, app: &mut App, word: &str, at: Span) -> Res<()> {
        match word {
            w if ABOUT.contains(&w) => {
                let name = self.name("a name")?;
                self.eat("=");
                self.eat(":");
                let value = self.expr()?;
                app.about.push((name, value));
            }
            "needs" => {
                self.next();
                let need = self.need(at)?;
                app.needs.push(need);
            }
            "setting" => {
                self.next();
                let name = self.name("the setting's name")?;
                if !self.is(":") {
                    return Err(Problem::new(name.at.after(), "A setting needs a type.").help("For example: `setting max_rows: Int in 3...8 = 5 { for line w1 }`"));
                }
                self.next();
                let ty = self.ty()?;
                let choices = if self.eat_word("in") { Some(self.head()?) } else { None };
                self.want("=")?;
                let default = self.head()?;
                let mut s = Setting { name, ty, choices, default, lines: Vec::new(), effect: None, reads: None, step: None, at };
                s.lines = self.for_line()?;
                if self.eat("{") {
                    while !self.eat("}") {
                        if self.is_word("for") {
                            s.lines.extend(self.for_line()?);
                        } else if self.eat_word("effect") {
                            s.effect = Some(self.expr()?);
                        } else if self.eat_word("reads") {
                            s.reads = Some(self.expr()?);
                        } else if self.eat_word("step") {
                            s.step = Some(self.expr()?);
                        } else {
                            return Err(self.unexpected("`for line …`, `effect \"…\"`, `reads \"…\"`, `step` or `}`"));
                        }
                    }
                }
                s.at = at.to(self.last());
                app.settings.push(s);
            }
            "keep" => {
                self.next();
                let name = self.name("the name of what is kept")?;
                let ty = if self.is("=") {
                    None
                } else {
                    self.want(":")?;
                    Some(self.ty()?)
                };
                let mut default = if self.eat("=") { Some(self.expr()?) } else { None };
                let limit = if self.eat_word("limit") { Some(self.expr()?) } else { None };
                // Allow `=` default value and `limit` in either order.
                if default.is_none() && self.eat("=") {
                    default = Some(self.expr()?);
                }
                let about = if matches!(self.tok(), Tok::Text(_)) && !self.first() { Some(self.plain_text("what is kept")?) } else { None };
                app.keeps.push(Keep { name, ty, default, limit, about, at: at.to(self.last()) });
            }
            "state" => {
                self.next();
                let name = self.name("a name")?;
                let ty = if self.eat(":") { Some(self.ty()?) } else { None };
                self.want("=")?;
                let value = self.expr()?;
                let lines = self.for_line()?;
                app.states.push(State { name, ty, value, lines, at: at.to(self.last()) });
            }
            "busy" => {
                self.next();
                self.eat_word("when");
                let braces = self.eat("{");
                let e = self.expr()?;
                if braces {
                    self.want("}")?;
                }
                app.busy = Some(e);
            }
            "opens" | "also_opens" => {
                self.next();
                let also = word == "also_opens";
                loop {
                    let at = self.at();
                    match self.expr()?.kind {
                        ExprKind::Text(parts) if matches!(parts.as_slice(), [Part::Plain(_)]) => {
                            let [Part::Plain(t)] = parts.as_slice() else { unreachable!() };
                            let sort: Arc<str> = t.trim_start_matches('.').to_lowercase().into();
                            if also {
                                app.also.push(sort.clone());
                            }
                            app.opens.push((sort, at));
                        }
                        _ => {
                            return Err(Problem::new(at, "Put the file extension in quotes, as in `opens \"txt\", \"md\"`."));
                        }
                    }
                    if !self.eat(",") {
                        break;
                    }
                }
            }
            "menus" => {
                self.next();
                let lines = self.for_line()?;
                let b = self.block()?;
                let all = Some((b, lines, at.to(self.last())));
                app.menus = all;
            }
            "on" => {
                self.next();
                let event = self.name("an event, such as `key`, `frame` or `every`")?;
                let mut on = On { event, params: Vec::new(), every: None, hotkeys: Vec::new(), of: None, when: None, lines: Vec::new(), body: Block { body: Vec::new(), at }, at };
                if &*on.event == "every" {
                    on.every = Some(self.head()?);
                } else if &*on.event == "hotkey" {
                    loop {
                        let at = self.at();
                        match self.head()?.kind {
                            ExprKind::Text(parts) if matches!(parts.as_slice(), [Part::Plain(_)]) => {
                                let [Part::Plain(t)] = parts.as_slice() else { unreachable!() };
                                on.hotkeys.push((t.as_str().into(), at));
                            }
                            _ => {
                                let say = "The keys go in quotes, as in `on hotkey \"Print\", \"Ctrl+Alt+P\" { … }`.";
                                return Err(Problem::new(at, say));
                            }
                        }
                        if !self.eat(",") {
                            break;
                        }
                    }
                } else if matches!(self.tok(), Tok::Name(n) if n.starts_with(|c: char| c.is_uppercase())) {
                    on.of = Some(self.name("a kind")?);
                }
                if self.eat("(") {
                    while !self.is(")") {
                        on.params.push(self.name("a name for what the event brings")?);
                        if self.eat(":") {
                            self.ty()?;
                        }
                        if !self.eat(",") {
                            break;
                        }
                    }
                    self.want(")")?;
                }
                loop {
                    if self.is_word("for") {
                        on.lines.extend(self.for_line()?);
                    } else if self.eat_word("when") || self.eat_word("while") {
                        on.when = Some(self.head()?);
                    } else {
                        break;
                    }
                }
                on.body = self.block()?;
                on.at = at.to(self.last());
                app.ons.push(on);
            }
            "view" => {
                self.next();
                let mut lines = self.for_line()?;
                let b = self.block()?;
                lines.append(&mut self.parts_for);
                if app.view.is_some() {
                    return Err(Problem::new(at, "An app has one `view`.").help("Name the others, as in `view card(t: Task) { … }`, and use them inside it."));
                }
                app.view = Some((b, lines));
            }
            "convert" => {
                self.next();
                let name = self.name("the name of what is kept")?;
                self.want("(")?;
                let param = self.param()?;
                self.want(")")?;
                if self.eat("->") {
                    self.ty()?;
                }
                let body = self.block()?;
                app.converts.push(Convert { name, param, body, at: at.to(self.last()) });
            }
            _ => return Err(self.not_a_member(word, at)),
        }
        Ok(())
    }

    fn for_line(&mut self) -> Res<Vec<Name>> {
        let mut out = Vec::new();
        while self.eat_word("for") {
            if !self.eat_word("line") && !self.eat_word("lines") {
                return Err(self.unexpected("`line`, as in `for line w1`"));
            }
            loop {
                out.push(self.rule_id()?);
                if !self.eat(",") {
                    break;
                }
            }
        }
        Ok(out)
    }

    fn need(&mut self, at: Span) -> Res<Need> {
        let name = self.name("what the app needs")?;
        let what = match &*name.text {
            "web" => return Err(Problem::new(name.at, "This version of otalk has no web access.")),
            "folder" => return Err(Problem::new(name.at, "Use `choose_files()` or `choose_place(name)` to ask for a file.")),
            n if n.starts_with(|c: char| c.is_uppercase()) => {
                if self.eat(".") {
                    NeedWhat::App(name, self.name("what that app offers")?)
                } else {
                    let mut fields = Vec::new();
                    if self.eat("(") {
                        if self.is(")") {
                            return Err(Problem::new(self.at(), "Name the fields to read. An empty list cannot grant access."));
                        }
                        while !self.is(")") {
                            fields.push(self.name("a field")?);
                            if !self.eat(",") {
                                break;
                            }
                        }
                        self.want(")")?;
                    }
                    NeedWhat::Data { kind: name, fields, verbs: self.verbs()? }
                }
            }
            _ => NeedWhat::Plain(name),
        };
        let because = if self.eat_word("because") { Some(self.plain_text("a reason")?) } else { None };
        Ok(Need { what, because, at: at.to(self.last()) })
    }

    fn verbs(&mut self) -> Res<Vec<Name>> {
        let mut out = Vec::new();
        while matches!(self.tok(), Tok::Name(n) if &**n != "because") && !self.first() {
            out.push(self.name("read, add, change or delete")?);
            if !self.eat(",") {
                self.eat_word("and");
            }
        }
        Ok(out)
    }

    fn record(&mut self, doc: Option<Arc<str>>, shared: bool) -> Res<Record> {
        let start = self.last();
        let name = self.name("a name")?;
        let mut r = Record { at: start, name, fields: Vec::new(), rules: Vec::new(), fns: Vec::new(), doc };
        self.want("{")?;
        loop {
            let mut doc = None;
            while let Tok::Doc(d) = self.tok().clone() {
                doc = Some(d);
                self.next();
            }
            if self.eat("}") {
                r.at = start.to(self.last());
                return Ok(r);
            }
            if self.starts_function() {
                let f = self.function(doc)?;
                r.fns.push(f);
            } else if (self.is_word("must") || self.is_word("unique")) && !matches!(&self.peek(1).tok, Tok::Sign(s) if *s == ":") {
                let rule = self.rule()?;
                if !shared {
                    let says = "Only a kind can have rules, because only shared data is stored.";
                    return Err(Problem::new(rule.at, says).help("Write it in `kind … { … }`, or check the value yourself where it is created."));
                }
                r.rules.push(rule);
            } else {
                self.eat_word("var");
                self.eat_word("let");
                let name = self.name("a field, a function or `}`")?;
                self.want(":")?;
                let ty = self.ty()?;
                let default = if self.eat("=") { Some(self.expr()?) } else { None };
                let about = if shared && matches!(self.tok(), Tok::Text(_)) && !self.first() { Some(self.plain_text("what the field is")?.0) } else { None };
                self.eat(",");
                r.fields.push(FieldDef { name, ty, default, about });
            }
        }
    }

    /// `must end >= start because "An event can't end before it starts"`
    fn rule(&mut self) -> Res<Rule> {
        let at = self.at();
        let what = if self.eat_word("unique") {
            let mut names = vec![self.name("a field")?];
            while self.eat(",") {
                names.push(self.name("a field")?);
            }
            RuleWhat::Unique(names)
        } else {
            self.next();
            RuleWhat::Must(self.expr()?)
        };
        if !self.eat_word("because") {
            return Err(
                Problem::new(at.to(self.last()), "This rule has no explanation.").help("Users see it when they break the rule: `must end >= start because \"An event can't end before it starts\"`.")
            );
        }
        let (because, _) = self.plain_text("what the rule means")?;
        Ok(Rule { what, because, at: at.to(self.last()) })
    }

    fn starts_function(&self) -> bool {
        let mut n = 0;
        while matches!(&self.peek(n).tok, Tok::Name(w) if &**w == "static" || &**w == "offer") {
            n += 1;
        }
        matches!(&self.peek(n).tok, Tok::Name(w) if ["fn", "action", "task", "view"].contains(&&**w)) && matches!(self.peek(n + 1).tok, Tok::Name(_))
    }

    fn enumeration(&mut self, doc: Option<Arc<str>>) -> Res<Enum> {
        let start = self.last();
        let name = self.name("a name")?;
        let mut e = Enum { at: start, name, cases: Vec::new(), fns: Vec::new(), doc };
        self.want("{")?;
        loop {
            while matches!(self.tok(), Tok::Doc(_)) {
                self.next();
            }
            if self.eat("}") {
                e.at = start.to(self.last());
                return Ok(e);
            }
            if self.starts_function() {
                let f = self.function(None)?;
                e.fns.push(f);
                continue;
            }
            self.eat_word("case");
            self.eat(".");
            let name = self.name("a case or `}`")?;
            let mut fields = Vec::new();
            if self.eat("(") {
                while !self.is(")") {
                    let named = matches!(self.peek(1).tok, Tok::Sign(":"));
                    let name = if named {
                        let n = self.name("a name")?;
                        self.next();
                        n
                    } else {
                        Name { text: format!("_{}", fields.len()).into(), at: self.at() }
                    };
                    let ty = self.ty()?;
                    fields.push(FieldDef { name, ty, default: None, about: None });
                    if !self.eat(",") {
                        break;
                    }
                }
                self.want(")")?;
            }
            self.eat(",");
            e.cases.push((name, fields));
        }
    }

    fn function(&mut self, doc: Option<Arc<str>>) -> Res<Fn> {
        let at = self.at();
        let mut offer = None;
        let mut fixed = false;
        loop {
            if self.eat_word("offer") {
                offer = Some(Arc::<str>::from(""));
            } else if self.eat_word("static") {
                fixed = true;
            } else {
                break;
            }
        }
        let word = self.name("`fn`, `action` or `task`")?;
        let sort = match &*word {
            "fn" => Sort::Fn,
            "action" => Sort::Action,
            "task" => Sort::Task,
            "view" => Sort::View,
            _ => return Err(Problem::new(word.at, "Expected `fn`, `action`, `task` or `view`.")),
        };
        let name = self.name("a name")?;
        let (params, result) = self.signature()?;
        let mut lines = self.for_line()?;
        if offer.is_some() && matches!(self.tok(), Tok::Text(_)) {
            offer = Some(self.plain_text("what is offered")?.0);
        }
        lines.extend(self.for_line()?);
        let body = self.block()?;
        lines.append(&mut self.parts_for);
        Ok(Fn { sort, name, fixed, params, result, lines, body, doc, at: at.to(self.last()), offer })
    }

    fn signature(&mut self) -> Res<(Vec<Param>, Option<TypeExpr>)> {
        let mut params = Vec::new();
        self.want("(")?;
        while !self.is(")") {
            params.push(self.param()?);
            if !self.eat(",") {
                break;
            }
        }
        self.want(")")?;
        let result = if self.eat("->") { Some(self.ty()?) } else { None };
        Ok((params, result))
    }

    fn param(&mut self) -> Res<Param> {
        let name = self.name("a name")?;
        if !self.is(":") {
            return Err(Problem::new(name.at.after(), format!("`{}` needs a type.", &*name)).help("For example: `fn area(width: Num, height: Num) -> Num { … }`"));
        }
        self.next();
        let ty = self.ty()?;
        let default = if self.eat("=") { Some(self.expr()?) } else { None };
        Ok(Param { name, ty, default })
    }

    fn lens(&mut self) -> Res<Lens> {
        let at = self.next().at;
        let name = self.name("the app's own name for it")?;
        if !self.eat_word("from") {
            return Err(self.unexpected("`from` and one of your kinds"));
        }
        let from = self.name("a kind, such as `Event`")?;
        let mut steps = Vec::new();
        self.want("{")?;
        while !self.eat("}") {
            let at = self.at();
            let (to, how) = if self.eat_word("where") {
                (Vec::new(), LensHow::Only(self.expr()?))
            } else if self.is_word("hide") && !matches!(self.peek(1).tok, Tok::Sign("=")) {
                self.next();
                let mut hidden = Vec::new();
                loop {
                    hidden.push(self.name("a field to hide")?);
                    if !self.eat(",") {
                        break;
                    }
                }
                (hidden, LensHow::Hide)
            } else {
                let field = self.name("a field")?;
                if self.eat_word("shown") {
                    for w in ["one", "by", "one"] {
                        if !self.eat_word(w) {
                            return Err(self.unexpected("`shown one by one`"));
                        }
                    }
                    (vec![field], LensHow::OneByOne)
                } else {
                    self.want("=")?;
                    let e = self.expr()?;
                    let mut writes = Vec::new();
                    if self.eat_word("writes") {
                        loop {
                            writes.push(self.name("the field that is written")?);
                            if !self.eat(",") {
                                break;
                            }
                        }
                    }
                    (vec![field], LensHow::From(e, writes))
                }
            };
            steps.push(LensStep { to, how, at: at.to(self.last()) });
        }
        Ok(Lens { name, from, steps, at: at.to(self.last()) })
    }

    // ---- types ----

    fn ty(&mut self) -> Res<TypeExpr> {
        if self.deep >= 40 {
            return Err(Problem::new(self.at(), "This type is nested too deeply."));
        }
        self.deep += 1;
        let ty = self.inner_type();
        self.deep -= 1;
        ty
    }
    fn inner_type(&mut self) -> Res<TypeExpr> {
        let at = self.at();
        let mut t = if self.eat("(") {
            let mut params = Vec::new();
            while !self.is(")") {
                params.push(self.ty()?);
                if !self.eat(",") {
                    break;
                }
            }
            self.want(")")?;
            if params.len() > 1 && !self.is("->") {
                let mut t = TypeExpr { kind: TypeKind::Pair(params), at: at.to(self.last()) };
                if self.is("?") {
                    let end = self.next().at;
                    t = TypeExpr { at: at.to(end), kind: TypeKind::Option(Box::new(t)) };
                }
                return Ok(t);
            }
            let result = if self.eat("->") { self.ty()? } else { TypeExpr { kind: TypeKind::Named(Name { text: "Nothing".into(), at }, vec![]), at } };
            TypeExpr { kind: TypeKind::Fn(params, Box::new(result)), at: at.to(self.last()) }
        } else if self.eat("[") {
            // Swift-style `[T]` list or `[K: V]` map shorthand.
            let first = self.ty()?;
            let (name, args) = if self.eat(":") { ("Map", vec![first, self.ty()?]) } else { ("List", vec![first]) };
            self.want("]")?;
            TypeExpr { kind: TypeKind::Named(Name { text: name.into(), at }, args), at: at.to(self.last()) }
        } else {
            let mut name = self.name("a type")?;
            // Qualified record type exported by another app (`Sprites.Character`).
            if self.is(".") && matches!(self.peek(1).tok, Tok::Name(_)) {
                self.next();
                let inner = self.name("a type")?;
                name = Name { text: format!("{}.{}", &*name, &*inner).into(), at: name.at.to(inner.at) };
            }
            let mut args = Vec::new();
            if self.eat("<") {
                loop {
                    args.push(self.ty()?);
                    if !self.eat(",") {
                        break;
                    }
                }
                self.want(">")?;
            }
            TypeExpr { kind: TypeKind::Named(name, args), at: at.to(self.last()) }
        };
        if self.is("?") {
            let end = self.next().at;
            t = TypeExpr { at: at.to(end), kind: TypeKind::Option(Box::new(t)) };
        }
        Ok(t)
    }

    // ---- statements ----

    /// Returns true if the current tokens start a tuple destructuring `let (a, b) = ...`.
    fn takes_apart(&self) -> bool {
        (self.is_word("let") || self.is_word("var")) && matches!(self.peek(1).tok, Tok::Sign("("))
    }

    fn apart(&mut self, body: &mut Vec<Stmt>) -> Res<()> {
        let at = self.at();
        let var = self.is_word("var");
        self.next();
        self.want("(")?;
        let mut names = Vec::new();
        while !self.is(")") {
            names.push(self.name("a name")?);
            if !self.eat(",") {
                break;
            }
        }
        self.want(")")?;
        self.want("=")?;
        let value = self.expr()?;
        let at = at.to(self.last());
        // Bind the tuple to an unnameable temp variable, then unpack each component into its own
        // binding.
        let whole = Name { text: format!("({})", at.start).into(), at: value.at };
        let kind = StmtKind::Let { name: whole.clone(), ty: None, value, var: false };
        body.push(Stmt { kind, at });
        body.extend(each_apart(&whole, names, var));
        Ok(())
    }

    fn block(&mut self) -> Res<Block> {
        let at = self.want("{")?;
        let old = std::mem::replace(&mut self.no_block, false);
        let mut body = Vec::new();
        self.deep += 1;
        if self.deep > 60 {
            return Err(Problem::new(at, "This is nested too deeply. Move part of it to a function."));
        }
        while !self.is("}") {
            if matches!(self.tok(), Tok::End) {
                return Err(Problem::new(at, "This `{` is never closed.").fix("add the missing `}`", self.at(), "}\n"));
            }
            if matches!(self.tok(), Tok::Doc(_)) || self.eat(";") {
                if matches!(self.tok(), Tok::Doc(_)) {
                    self.next();
                }
                continue;
            }
            if self.takes_apart() {
                self.apart(&mut body)?;
            } else {
                let s = self.stmt()?;
                body.push(s);
            }
            if self.eat_word("because") {
                // Guide users who put `because` after a function call instead of inside its named
                // arguments.
                let says = "Put the reason inside the call, as in `notify(text, because: \"…\")`.";
                return Err(Problem::new(self.last(), says));
            }
            if !self.is("}") && !self.first() && !self.is(";") {
                return Err(self.unexpected("a new line").fix("separate the statements", self.last().after(), ";"));
            }
        }
        self.deep -= 1;
        let end = self.next().at;
        self.no_block = old;
        Ok(Block { body, at: at.to(end) })
    }

    fn word_then_value(&self, word: &str) -> bool {
        // Treat contextual keywords like `add` as ordinary identifiers unless followed by an
        // argument on the same line.
        let n = self.peek(1);
        self.is_word(word)
            && !n.first
            && match &n.tok {
                Tok::Name(w) => !["in", "is"].contains(&&**w) || matches!(self.peek(2).tok, Tok::Sign("=" | ":")),
                Tok::Text(_) | Tok::Int(_) => true,
                _ => false,
            }
    }

    fn stmt(&mut self) -> Res<Stmt> {
        let at = self.at();
        let kind = if self.word_then_value("let") || self.word_then_value("var") {
            let var = self.is_word("var");
            self.next();
            let name = self.name("a name")?;
            let ty = if self.eat(":") { Some(self.ty()?) } else { None };
            self.want("=")?;
            let value = self.expr()?;
            if self.is_word("else") && !self.first() {
                self.next();
                let other = self.block()?;
                StmtKind::LetElse { name, value, other }
            } else {
                StmtKind::Let { name, ty, value, var }
            }
        } else if self.word_then_value("state") {
            self.next();
            let name = self.name("a name")?;
            let ty = if self.eat(":") { Some(self.ty()?) } else { None };
            self.want("=")?;
            StmtKind::State { name, ty, value: self.expr()? }
        } else if self.is_word("for") {
            self.next();
            let var = self.eat_word("var");
            let (mut names, mut apart) = (Vec::new(), Vec::new());
            loop {
                if self.eat("(") {
                    while !self.is(")") {
                        apart.push(self.name("a name")?);
                        if !self.eat(",") {
                            break;
                        }
                    }
                    self.want(")")?;
                    break;
                }
                names.push(self.name("a name for each item")?);
                if !self.eat(",") {
                    break;
                }
            }
            if !self.eat_word("in") {
                return Err(self.unexpected("`in`"));
            }
            let over = self.head()?;
            let body = self.block()?;
            StmtKind::For { names, apart, var, over, body }
        } else if self.is_word("while") {
            self.next();
            let test = self.test()?;
            StmtKind::While(test, self.block()?)
        } else if self.is_word("return") {
            self.next();
            StmtKind::Return(if self.first() || self.is("}") || self.is(";") { None } else { Some(self.expr()?) })
        } else if self.is_word("break") && !matches!(self.peek(1).tok, Tok::Sign("." | "(" | "=")) {
            self.next();
            StmtKind::Break
        } else if self.is_word("continue") && !matches!(self.peek(1).tok, Tok::Sign("." | "(" | "=")) {
            self.next();
            StmtKind::Continue
        } else if self.word_then_value("given") {
            self.next();
            if matches!(self.peek(1).tok, Tok::Sign("(")) {
                let kind = StmtKind::GivenThing(self.expr()?);
                return Ok(Stmt { kind, at: at.to(self.last()) });
            }
            let name = self.name("a `state` or `keep` of the app")?;
            self.want("=")?;
            StmtKind::Given(name, self.expr()?)
        } else if self.is_word("expect") && !matches!(self.peek(1).tok, Tok::Sign("=" | ".")) {
            self.next();
            let test = self.expr()?;
            // Accept `because` in place of a comma here for consistency with `change`/`delete`.
            let _ = self.eat(",") || self.eat_word("because");
            let say = if matches!(self.tok(), Tok::Text(_)) && !self.first() { Some(self.expr()?) } else { None };
            StmtKind::Expect(test, say)
        } else {
            return self.simple();
        };
        Ok(Stmt { kind, at: at.to(self.last()) })
    }

    fn because(&mut self) -> Res<Option<Expr>> {
        if self.eat_word("because") { Ok(Some(self.expr()?)) } else { Ok(None) }
    }

    /// Parses a single-line statement allowed after `=>` in a match arm.
    fn simple(&mut self) -> Res<Stmt> {
        let at = self.at();
        let kind = if self.word_then_value("delete") {
            self.next();
            let thing = self.expr()?;
            let for_good = self.eat_word("for");
            if for_good && !self.eat_word("good") {
                return Err(self.unexpected("`good`, as in `delete v for good`"));
            }
            StmtKind::Delete { for_good, thing, because: self.because()? }
        } else if self.word_then_value("change") {
            self.next();
            let thing = self.head()?;
            let mut set = Vec::new();
            self.want("{")?;
            let old = std::mem::replace(&mut self.no_block, false);
            while !self.eat("}") {
                let field = self.name("a field")?;
                let op = self.assign_op();
                let Some(op) = op else { return Err(self.unexpected("`=`")) };
                set.push((field, op, self.expr()?));
                if !self.eat(",") {
                    self.eat(";");
                }
            }
            self.no_block = old;
            StmtKind::Change { thing, set, because: self.because()? }
        } else if self.word_then_value("start") {
            self.next();
            StmtKind::Start(self.expr()?)
        } else {
            let e = self.expr()?;
            match self.assign_op() {
                Some(op) => StmtKind::Set { to: e, op, value: self.expr()? },
                None => StmtKind::Expr(e),
            }
        };
        Ok(Stmt { kind, at: at.to(self.last()) })
    }

    fn assign_op(&mut self) -> Option<Option<BinOp>> {
        let op = match self.tok() {
            Tok::Sign("=") => None,
            Tok::Sign("+=") => Some(BinOp::Add),
            Tok::Sign("-=") => Some(BinOp::Sub),
            Tok::Sign("*=") => Some(BinOp::Mul),
            Tok::Sign("/=") => Some(BinOp::Div),
            Tok::Sign("%=") => Some(BinOp::Rem),
            _ => return None,
        };
        self.next();
        Some(op)
    }

    // ---- expressions ----

    /// Parses a header expression whose terminating `{` belongs to the enclosing
    /// `if`/`for`/`while`.
    fn head(&mut self) -> Res<Expr> {
        let old = std::mem::replace(&mut self.no_block, true);
        let e = self.expr();
        self.no_block = old;
        e
    }

    fn inner<T>(&mut self, f: impl FnOnce(&mut Self) -> Res<T>) -> Res<T> {
        let old = (self.no_block, self.guard);
        (self.no_block, self.guard) = (false, false);
        let out = f(self);
        (self.no_block, self.guard) = old;
        out
    }

    fn expr(&mut self) -> Res<Expr> {
        self.deep += 1;
        if self.deep > 120 {
            return Err(Problem::new(self.at(), "This is nested too deeply. Split it up."));
        }
        let e = self.range();
        self.deep -= 1;
        e
    }

    fn range(&mut self) -> Res<Expr> {
        if self.word_then_value("add") {
            let at = self.next().at;
            let thing = self.expr()?;
            let because = self.because()?.map(Box::new);
            return Ok(Expr { at: at.to(self.last()), kind: ExprKind::Add(Box::new(thing), because) });
        }
        let from = self.binary(0)?;
        let closed = self.is("...");
        if !closed && !self.is("..<") {
            return Ok(from);
        }
        self.next();
        let to = self.binary(0)?;
        Ok(Expr { at: from.at.to(to.at), kind: ExprKind::Range { from: Box::new(from), to: Box::new(to), closed } })
    }

    fn binary(&mut self, level: u8) -> Res<Expr> {
        let mut left = self.unary()?;
        let mut links = 0;
        loop {
            links += 1;
            if links > 96 {
                return Err(Problem::new(self.at(), "Split this expression into shorter steps."));
            }
            // Treat `-1` at the start of a new line as unary negation rather than binary
            // subtraction.
            if self.first() && self.is("-") && self.peek(1).at.start == self.at().end {
                return Ok(left);
            }
            let (op, prec) = match self.tok() {
                Tok::Sign("||") => (BinOp::Or, 1),
                Tok::Sign("&&") => (BinOp::And, 2),
                Tok::Sign("==") => (BinOp::Eq, 3),
                Tok::Sign("!=") => (BinOp::Ne, 3),
                Tok::Sign("<") => (BinOp::Lt, 3),
                Tok::Sign("<=") => (BinOp::Le, 3),
                Tok::Sign(">") => (BinOp::Gt, 3),
                Tok::Sign(">=") => (BinOp::Ge, 3),
                Tok::Name(n) if &**n == "in" && !self.no_block => (BinOp::In, 3),
                Tok::Name(n) if &**n == "in" && self.no_block && level > 0 => (BinOp::In, 3),
                Tok::Name(n) if (&**n == "and" || &**n == "or") && !self.first() => {
                    let (sign, op) = if &**n == "and" { ("&&", BinOp::And) } else { ("||", BinOp::Or) };
                    let at = self.at();
                    self.problems.push(Problem::new(at, format!("Write `{sign}` here.")).fix(format!("use `{sign}`"), at, sign));
                    (op, if op == BinOp::And { 2 } else { 1 })
                }
                Tok::Sign("??") => (BinOp::Else, 4),
                Tok::Sign("+") => (BinOp::Add, 5),
                Tok::Sign("-") => (BinOp::Sub, 5),
                Tok::Sign("*") => (BinOp::Mul, 6),
                Tok::Sign("/") => (BinOp::Div, 6),
                Tok::Sign("%") => (BinOp::Rem, 6),
                _ => return Ok(left),
            };
            if prec <= level {
                return Ok(left);
            }
            self.next();
            let right = self.binary(prec)?;
            if prec == 3 && matches!(self.tok(), Tok::Sign("<" | "<=" | ">" | ">=")) {
                return Err(Problem::new(self.at(), "Comparisons can't be chained.").help("Write `a < b && b < c`."));
            }
            left = Expr { at: left.at.to(right.at), kind: ExprKind::Binary(op, Box::new(left), Box::new(right)) };
        }
    }

    fn unary(&mut self) -> Res<Expr> {
        if self.deep >= 64 {
            return Err(Problem::new(self.at(), "This expression is nested too deeply."));
        }
        self.deep += 1;
        let value = self.unary_value();
        self.deep -= 1;
        value
    }
    fn unary_value(&mut self) -> Res<Expr> {
        let at = self.at();
        if self.is("!") || (self.is_word("not") && !matches!(self.peek(1).tok, Tok::Sign("(" | "=" | "."))) {
            if self.is_word("not") {
                self.problems.push(Problem::new(at, "Write `!` here.").fix("use `!`", at.to(self.peek(1).at.before()), "!"));
            }
            self.next();
            let e = self.unary()?;
            return Ok(Expr { at: at.to(e.at), kind: ExprKind::Not(Box::new(e)) });
        }
        if self.eat("-") {
            let e = self.unary()?;
            let at = at.to(e.at);
            return Ok(match e.kind {
                ExprKind::Int(v) => Expr { at, kind: ExprKind::Int(-v) },
                ExprKind::Num(v) => Expr { at, kind: ExprKind::Num(-v) },
                ExprKind::Time(v) => Expr { at, kind: ExprKind::Time(-v) },
                _ => Expr { at, kind: ExprKind::Minus(Box::new(e)) },
            });
        }
        self.postfix()
    }

    fn postfix(&mut self) -> Res<Expr> {
        let mut e = self.primary()?;
        let mut links = 0;
        loop {
            links += 1;
            if links > 64 {
                return Err(Problem::new(self.at(), "Split this chain into shorter steps."));
            }
            let at = e.at;
            if self.is(".") && matches!(self.peek(1).tok, Tok::Name(_)) && !(self.first() && (self.case_ahead() || self.begins_anew(e.at))) {
                self.next();
                let n = self.name("a name")?;
                e = Expr { at: at.to(n.at), kind: ExprKind::Field(Box::new(e), n) };
            } else if self.is(".") && !self.first() && matches!(self.peek(1).tok, Tok::Int(0..=9)) {
                self.next();
                let n = Name { text: self.at().of(self.source).into(), at: self.next().at };
                e = Expr { at: at.to(n.at), kind: ExprKind::Field(Box::new(e), n) };
            } else if self.is("?.") {
                self.next();
                let n = self.name("a name")?;
                e = Expr { at: at.to(n.at), kind: ExprKind::Maybe(Box::new(e), n) };
            } else if self.is("(") && !self.first() {
                let args = self.args()?;
                // Allow `for line <id>` tags on view elements, attributing them to the enclosing
                // view.
                let named = |n: usize| if let Tok::Name(t) = &self.peek(n).tok { Some(&**t) } else { None };
                if self.is_word("for") && !self.first() && matches!(named(1), Some("line" | "lines")) && named(2).is_some_and(|n| n != "in") && self.is_element(&e) {
                    let more = self.for_line()?;
                    self.parts_for.extend(more);
                }
                let block = self.children(&e)?;
                e = Expr { at: at.to(self.last()), kind: ExprKind::Call(Box::new(e), args, block) };
            } else if self.is("[") && !self.first() {
                self.next();
                let i = self.inner(|p| p.expr())?;
                self.want("]")?;
                e = Expr { at: at.to(self.last()), kind: ExprKind::Index(Box::new(e), Box::new(i)) };
            } else if self.is("{") && !self.first() && self.is_element(&e) {
                let block = self.children(&e)?;
                e = Expr { at: at.to(self.last()), kind: ExprKind::Call(Box::new(e), Vec::new(), block) };
            } else if self.is("!") && !self.first() && !matches!(self.peek(1).tok, Tok::Sign("=")) {
                return Err(Problem::new(self.at(), "You can't unwrap a missing value with `!`.").help("Use `x ?? other`, `if let x = maybe { … }` or `let x = maybe else { return }`."));
            } else {
                return Ok(e);
            }
        }
    }

    /// Returns true if a leading `.` on a new line starts a fresh `.case` rather than continuing a
    /// method chain.
    fn begins_anew(&self, value: Span) -> bool {
        let margin = |at: usize| {
            let line = &self.source[self.source[..at].rfind('\n').map_or(0, |n| n + 1)..];
            line.len() - line.trim_start_matches([' ', '\t']).len()
        };
        let here = self.at().start as usize;
        here < self.source.len() && margin(here) <= margin(value.start as usize)
    }

    /// Returns true if the next line begins a new match arm (`.playing => ...`) rather than
    /// continuing the previous expression.
    fn case_ahead(&self) -> bool {
        let mut n = 2;
        if matches!(self.peek(n).tok, Tok::Sign("(")) {
            let mut depth = 0;
            loop {
                match self.peek(n).tok {
                    Tok::Sign("(") => depth += 1,
                    Tok::Sign(")") => depth -= 1,
                    Tok::End => return false,
                    _ => {}
                }
                n += 1;
                if depth == 0 {
                    break;
                }
            }
        }
        match &self.peek(n).tok {
            Tok::Sign("=>" | "|") => true,
            Tok::Sign(",") => matches!(self.peek(n + 1).tok, Tok::Sign(".")) && !self.peek(n + 1).first,
            Tok::Name(w) => matches!(&**w, "if" | "when") && !self.peek(n).first,
            _ => false,
        }
    }

    fn is_element(&self, e: &Expr) -> bool {
        !self.no_block && matches!(&e.kind, ExprKind::Name(n) if n.starts_with(|c: char| c.is_uppercase()))
    }

    fn children(&mut self, e: &Expr) -> Res<Option<Block>> {
        if self.is("{") && !self.first() && self.is_element(e) { Ok(Some(self.block()?)) } else { Ok(None) }
    }

    fn args(&mut self) -> Res<Vec<Arg>> {
        self.want("(")?;
        let args = self.inner(|p| {
            let mut args = Vec::new();
            while !p.is(")") {
                let name = if matches!(p.tok(), Tok::Name(_)) && matches!(p.peek(1).tok, Tok::Sign(":")) {
                    let n = p.name("a name")?;
                    p.next();
                    Some(n)
                } else {
                    None
                };
                args.push(Arg { name, value: p.expr()? });
                if !p.eat(",") {
                    break;
                }
            }
            Ok(args)
        })?;
        self.want(")")?;
        Ok(args)
    }

    fn lambda_ahead(&self) -> bool {
        if self.guard {
            return false;
        }
        if matches!(self.tok(), Tok::Name(_)) {
            return matches!(self.peek(1).tok, Tok::Sign("=>"));
        }
        let mut n = 1;
        loop {
            match &self.peek(n).tok {
                Tok::Name(_) | Tok::Sign("," | ":" | "<" | ">" | "?") => n += 1,
                Tok::Sign(")") => return matches!(self.peek(n + 1).tok, Tok::Sign("=>")),
                _ => return false,
            }
        }
    }

    fn body(&mut self) -> Res<Block> {
        if self.is("{") {
            return self.block();
        }
        let s = match self.tok() {
            Tok::Name(n) if ["return", "break", "continue", "for", "while"].contains(&&**n) => self.stmt()?,
            _ => self.simple()?,
        };
        Ok(Block { at: s.at, body: vec![s] })
    }

    fn lambda(&mut self) -> Res<Expr> {
        let at = self.at();
        let mut names = Vec::new();
        if self.eat("(") {
            while !self.is(")") {
                names.push(self.name("a name")?);
                if self.eat(":") {
                    self.ty()?;
                }
                if !self.eat(",") {
                    break;
                }
            }
            self.want(")")?;
        } else {
            names.push(self.name("a name")?);
        }
        self.want("=>")?;
        let body = self.inner(|p| p.body())?;
        Ok(Expr { at: at.to(self.last()), kind: ExprKind::Lambda(names, Box::new(body)) })
    }

    fn primary(&mut self) -> Res<Expr> {
        let at = self.at();
        if (matches!(self.tok(), Tok::Name(_)) || self.is("(")) && self.lambda_ahead() {
            return self.lambda();
        }
        let kind = match self.tok().clone() {
            Tok::Int(v) => {
                self.next();
                ExprKind::Int(v)
            }
            Tok::Num(v) => {
                self.next();
                ExprKind::Num(v)
            }
            Tok::Time(v) => {
                self.next();
                ExprKind::Time(v)
            }
            Tok::Color(v) => {
                self.next();
                ExprKind::Color(v)
            }
            Tok::Text(pieces) => {
                self.next();
                let mut parts = Vec::new();
                for p in pieces {
                    parts.push(match p {
                        Piece::Plain(s) => Part::Plain(s),
                        Piece::Code { at, source } => Part::Code(self.inside(at, &source)?),
                    });
                }
                ExprKind::Text(parts)
            }
            Tok::Sign("(") => {
                self.next();
                let e = self.inner(|p| p.expr())?;
                if self.is(",") {
                    let mut all = vec![e];
                    while self.eat(",") && !self.is(")") {
                        all.push(self.inner(|p| p.expr())?);
                    }
                    self.want(")")?;
                    return Ok(Expr { at: at.to(self.last()), kind: ExprKind::Pair(all) });
                }
                self.want(")")?;
                return Ok(Expr { at: at.to(self.last()), kind: e.kind });
            }
            Tok::Sign("[") => {
                self.next();
                return self.inner(|p| p.list(at));
            }
            Tok::Sign(".") => {
                self.next();
                let n = self.name("a case, as in `.playing`")?;
                ExprKind::Dot(n)
            }
            // Stop parsing the broken member when the next top-level keyword appears.
            Tok::Name(n) if self.first() && MEMBERS.contains(&&*n) && matches!(self.peek(1).tok, Tok::Name(_) | Tok::Sign("{")) && !self.peek(1).first => {
                return Err(self.unexpected("a value"));
            }
            Tok::Name(n) => match &*n {
                "true" | "false" => {
                    self.next();
                    ExprKind::Bool(&*n == "true")
                }
                "none" => {
                    self.next();
                    ExprKind::None
                }
                "null" | "nil" | "None" | "undefined" => {
                    return Err(Problem::new(at, format!("There is no `{n}`. A missing value is `none`.")).fix("use `none`", at, "none"));
                }
                "if" => {
                    self.next();
                    let i = self.inner(Self::if_rest)?;
                    ExprKind::If(Box::new(i))
                }
                "match" | "switch" if !matches!(self.peek(1).tok, Tok::Sign("(" | "." | "=" | ",")) || self.match_ahead() => {
                    if &*n == "switch" {
                        self.problems.push(Problem::new(at, "Write `match` here.").fix("use `match`", at, "match"));
                    }
                    self.next();
                    let what = self.inner(Self::head)?;
                    self.want("{")?;
                    let arms = self.inner(|p| p.arms())?;
                    ExprKind::Match(Box::new(what), arms)
                }
                _ => {
                    let name = self.name("a value")?;
                    ExprKind::Name(name)
                }
            },
            _ => return Err(self.unexpected("a value")),
        };
        Ok(Expr { kind, at: at.to(self.last()) })
    }

    /// Returns true if `match (x, y) {` is a tuple scrutinee rather than a call expression.
    fn match_ahead(&self) -> bool {
        if !matches!(self.peek(1).tok, Tok::Sign("(")) {
            return false;
        }
        let (mut n, mut depth) = (1, 0);
        loop {
            match self.peek(n).tok {
                Tok::Sign("(") => depth += 1,
                Tok::Sign(")") => {
                    depth -= 1;
                    if depth == 0 {
                        return matches!(self.peek(n + 1).tok, Tok::Sign("{" | "."));
                    }
                }
                Tok::End => return false,
                _ => {}
            }
            n += 1;
        }
    }

    /// Parses an interpolated expression inside a string literal (`"Wave {wave}"`).
    fn inside(&mut self, at: usize, source: &str) -> Res<Expr> {
        let toks = lex_from(source, at)?;
        if toks.len() == 1 {
            return Err(Problem::new(Span::new(at - 1, at + 1), "These braces are empty.").help("For a brace itself, write \\{."));
        }
        let mut p = Parser { source: self.source, toks, i: 0, problems: Vec::new(), no_block: false, guard: false, deep: self.deep, beside: 0..0, parts_for: Vec::new() };
        let e = p.expr()?;
        if !matches!(p.tok(), Tok::End) {
            return Err(p.unexpected("`}`").help("There is no format after a colon. Use a function, as in `{price.fixed(2)}` or `{start.show(\"%H:%M\")}`."));
        }
        self.problems.append(&mut p.problems);
        Ok(e)
    }

    fn list(&mut self, at: Span) -> Res<Expr> {
        // An empty map is `[:]`.
        if self.is(":") && matches!(self.peek(1).tok, Tok::Sign("]")) {
            self.next();
            self.next();
            return Ok(Expr { at: at.to(self.last()), kind: ExprKind::Map(Vec::new()) });
        }
        let mut items = Vec::new();
        let mut pairs = Vec::new();
        while !self.is("]") {
            let e = self.expr()?;
            if self.eat(":") {
                pairs.push((e, self.expr()?));
            } else {
                items.push(e);
            }
            if !self.eat(",") {
                break;
            }
        }
        self.want("]")?;
        let at = at.to(self.last());
        if !pairs.is_empty() && !items.is_empty() {
            return Err(Problem::new(at, "This mixes a list and a map. In a map, every item has a key: `[\"a\": 1]`."));
        }
        let kind = if pairs.is_empty() { ExprKind::List(items) } else { ExprKind::Map(pairs) };
        Ok(Expr { at, kind })
    }

    /// Returns true if a `let` binding precedes the `{` opening a block.
    fn let_ahead(&self) -> bool {
        let (mut n, mut depth) = (0, 0);
        loop {
            match &self.peek(n).tok {
                Tok::Sign("(" | "[") => depth += 1,
                Tok::Sign(")" | "]") => depth -= 1,
                Tok::Sign("{") if depth == 0 => return false,
                Tok::Name(w) if depth == 0 && matches!(&**w, "let" | "var") => return true,
                Tok::End => return false,
                _ => {}
            }
            n += 1;
        }
    }

    /// Parses an `if` or `while` condition (boolean expression or `let` chain).
    fn test(&mut self) -> Res<Test> {
        if !self.let_ahead() {
            return Ok(Test::Is(self.head()?));
        }
        let mut all = Vec::new();
        while self.let_ahead() {
            let part = |p: &mut Self| {
                let old = std::mem::replace(&mut p.no_block, true);
                let v = p.binary(2);
                p.no_block = old;
                v
            };
            let var = self.is_word("var");
            if self.eat_word("let") || self.eat_word("var") {
                let name = self.name("a name")?;
                // `if let x { … }` is short for `if let x = x { … }`.
                let value = if self.eat("=") { part(self)? } else { Expr { at: name.at, kind: ExprKind::Name(name.clone()) } };
                all.push(Cond::Let(name, value, var));
            } else {
                all.push(Cond::Is(part(self)?));
            }
            if !(self.eat("&&") || self.eat(",")) {
                if self.is("||") {
                    return Err(Problem::new(self.at(), "`||` can't be combined with `if let`.").help(
                        "The name would exist in only one of the two cases. Use two `if`s, or put the part with `||` in \
                         parentheses after `&&`.",
                    ));
                }
                return Ok(Test::All(all));
            }
        }
        all.push(Cond::Is(self.head()?));
        Ok(Test::All(all))
    }

    fn if_rest(&mut self) -> Res<If> {
        let test = self.test()?;
        let then = self.block()?;
        let other = if self.eat_word("else") {
            if self.is_word("if") {
                let at = self.next().at;
                let i = self.if_rest()?;
                let at = at.to(self.last());
                let e = Expr { at, kind: ExprKind::If(Box::new(i)) };
                Some(Block { at, body: vec![Stmt { at, kind: StmtKind::Expr(e) }] })
            } else {
                Some(self.block()?)
            }
        } else {
            None
        };
        Ok(If { test, then, other })
    }

    fn arms(&mut self) -> Res<Vec<Arm>> {
        let mut arms = Vec::new();
        while !self.eat("}") {
            if matches!(self.tok(), Tok::End) {
                return Err(self.unexpected("`}`"));
            }
            let at = self.at();
            self.eat_word("case");
            self.guard = true;
            let mut pattern = Vec::new();
            loop {
                pattern.push(self.pattern()?);
                if !self.eat("|") && !(self.is(",") && self.pattern_after_comma()) {
                    break;
                }
                self.eat(",");
            }
            let when = if self.eat_word("if") || self.eat_word("when") { Some(self.head()?) } else { None };
            self.guard = false;
            if self.is(":") || self.is("->") {
                let at = self.at();
                self.problems.push(Problem::new(at, "Write `=>` here.").fix("use `=>`", at, " =>"));
                self.next();
            } else {
                self.want("=>")?;
            }
            let body = self.body()?;
            self.eat(",");
            arms.push(Arm { pattern, when, body, at: at.to(self.last()) });
        }
        Ok(arms)
    }

    /// Returns true when a comma separates multiple patterns in one match arm (`.a, .b => ...`).
    fn pattern_after_comma(&self) -> bool {
        !self.peek(1).first
    }

    fn pattern(&mut self) -> Res<Pattern> {
        let at = self.at();
        if self.eat_word("_") || self.eat_word("else") || self.eat_word("default") {
            return Ok(Pattern::Else(at));
        }
        // Wildcard binding `n => ...` captures any unmatched value.
        let names = |n: &str| n.starts_with(|c: char| c.is_lowercase()) && !matches!(n, "none" | "true" | "false" | "nil");
        if matches!(self.tok(), Tok::Name(n) if names(n))
            && match &self.peek(1).tok {
                Tok::Sign("=>") => true,
                Tok::Name(w) => matches!(&**w, "if" | "when") && !self.peek(1).first,
                _ => false,
            }
        {
            return Ok(Pattern::Any(self.name("a name")?));
        }
        let case = if self.is(".") {
            self.next();
            Some(self.name("a case")?)
        } else if matches!(self.tok(), Tok::Name(n) if n.starts_with(|c: char| c.is_uppercase())) && matches!(self.peek(1).tok, Tok::Sign(".")) {
            self.next();
            self.next();
            Some(self.name("a case")?)
        } else {
            None
        };
        let Some(case) = case else {
            let old = std::mem::replace(&mut self.no_block, true);
            let v = self.range();
            self.no_block = old;
            return Ok(Pattern::Value(v?));
        };
        let mut names = Vec::new();
        if self.eat("(") {
            while !self.is(")") {
                self.eat_word("let");
                let mut n = self.name("a name")?;
                // Skip optional field label in `.over(score: s)` patterns.
                if self.eat(":") {
                    self.eat_word("let");
                    n = self.name("a name")?;
                }
                names.push(n);
                if !self.eat(",") {
                    break;
                }
            }
            self.want(")")?;
        }
        let reference = at.to(case.at);
        Ok(Pattern::Case(case, names, reference))
    }
}

/// Generates individual `let` statements unpacking tuple `whole` into `names`.
pub fn each_apart(whole: &Name, names: Vec<Name>, var: bool) -> impl Iterator<Item = Stmt> {
    let whole = whole.clone();
    names.into_iter().enumerate().filter(|(_, n)| &**n != "_").map(move |(i, name)| {
        let from = Box::new(Expr { at: whole.at, kind: ExprKind::Name(whole.clone()) });
        let field = Name { text: i.to_string().into(), at: name.at };
        let value = Expr { at: name.at, kind: ExprKind::Field(from, field) };
        Stmt { at: name.at, kind: StmtKind::Let { name, ty: None, value, var } }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const STARFALL: &str = r#"
app Starfall {
    needs notices because "To show your score"
    needs Sprites.characters because "To draw the ships and enemies you made there"
    needs Task read because "To show your tasks"
    needs Event(start, end) read, change because "To move the walk"

    setting max_rows: Int in 3...8 = 5 {
        for line w1
        effect "You'd first see {n} rows on wave {1 + (n - 2) * 2}."
    }
    keep scores: List<Score> limit 10 "The ten best scores, with names and dates"
    state game = Game.new(players: 1)

    /// How many rows of enemies a wave starts with.
    fn rows(wave: Int) -> Int for line w1 {
        min(2 + (wave - 1) / 2, max_rows)
    }
    on key(k) { game.press(k) }
    on frame(dt) when game.running { game.step(dt) }
    on every 5s { start refresh() }
    on changed Event(e) { change walk.event { start = e.start, end += 5min } because "The walk now starts at {e.start}" }

    view {
        Text("Score")
        if let s = scores.first && s.points > 3 { Text("Best: {s.points}") } else { Text("None") }
        for (i, s) in scores.enumerated() { row(s, press: () => count += 1) }
    }
}

record Score { name: Text, points: Int = 0
    fn better(than: Score) -> Bool { points > than.points }
    static fn zero() -> Score { Score(name: "", points: 0) }
}
enum Phase { menu, playing, over(score: Int) }

lens Appointment from Event {
    name    = title
    minutes = minutes(from: start, to: end) writes end
    repeat  shown one by one
    where start > now()
    hide place
}

check w1 "Played to wave 12 and counted the rows" {
    for wave in 1...12 {
        given game = Game.at(wave: wave)
        expect screen.count("row of enemies") == min(2 + (wave - 1) / 2, max_rows)
    }
}
"#;

    #[test]
    fn reads_a_whole_app() {
        let (f, p) = parse(STARFALL);
        assert!(p.is_empty(), "{}", crate::problem::show_all(&p, STARFALL));
        let app = f.app.unwrap();
        assert_eq!(app.needs.len(), 4);
        assert_eq!(app.ons.len(), 4);
        assert_eq!(app.settings[0].lines[0].text, "w1".into());
        assert_eq!(f.fns[0].doc.as_deref(), Some("How many rows of enemies a wave starts with."));
        assert_eq!(f.records[0].fns.len(), 2);
        assert_eq!(f.lenses[0].steps.len(), 5);
        assert_eq!(f.checks.len(), 1);
    }

    #[test]
    fn carries_on_after_a_mistake() {
        let src = "app A {\n  state a = \n  fn b() -> Int { 1 + }\n  func c() {}\n  state d = 1\n  on key(k) { a = = }\n  state e = 2\n}\n";
        let (f, p) = parse(src);
        assert!(p.len() >= 3, "{}", crate::problem::show_all(&p, src));
        let app = f.app.unwrap();
        assert!(app.states.iter().any(|s| &*s.name == "d"));
        assert!(app.states.iter().any(|s| &*s.name == "e"));
    }

    #[test]
    fn precedence() {
        let show = |s: &str| {
            fn go(e: &Expr) -> String {
                match &e.kind {
                    ExprKind::Int(v) => v.to_string(),
                    ExprKind::Name(n) => n.to_string(),
                    ExprKind::Binary(op, a, b) => format!("({} {} {})", go(a), op.sign(), go(b)),
                    ExprKind::Not(a) => format!("!{}", go(a)),
                    ExprKind::Field(a, n) => format!("{}.{}", go(a), &**n),
                    _ => "?".into(),
                }
            }
            go(&parse_expr(s).unwrap())
        };
        assert_eq!(show("a + b * 2 == c && !d || e"), "((((a + (b * 2)) == c) && !d) || e)");
        assert_eq!(show("a ?? 1 + 2"), "(a ?? (1 + 2))");
        assert_eq!(show("a - b - c"), "((a - b) - c)");
        assert_eq!(show("x.y in z"), "(x.y in z)");
    }

    #[test]
    fn never_panics_on_nonsense() {
        // Fuzz the parser by slicing and shuffling tokens from Starfall.
        let toks: Vec<&str> = STARFALL.split_inclusive([' ', '\n', '(', ')', '{', '}']).collect();
        let mut seed = 7usize;
        for _ in 0..2000 {
            let mut t = toks.clone();
            for _ in 0..3 {
                seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
                let a = (seed >> 20) % t.len();
                let b = (seed >> 40) % t.len();
                if seed & 1 == 0 { t.swap(a, b) } else { t.truncate(a.max(1)) }
            }
            let _ = parse(&t.concat());
        }
    }
}
