//! Untyped abstract syntax tree matching source code structure.

use std::sync::Arc;

use crate::problem::Span;

#[derive(Clone, Debug, PartialEq, Default)]
pub struct Name {
    pub text: Arc<str>,
    pub at: Span,
}

impl std::ops::Deref for Name {
    type Target = str;
    fn deref(&self) -> &str {
        &self.text
    }
}

#[derive(Clone, Debug)]
pub struct TypeExpr {
    pub kind: TypeKind,
    pub at: Span,
}

#[derive(Clone, Debug)]
pub enum TypeKind {
    Named(Name, Vec<TypeExpr>),
    Option(Box<TypeExpr>),
    Fn(Vec<TypeExpr>, Box<TypeExpr>),
    /// Tuple type such as `(Int, Text)`.
    Pair(Vec<TypeExpr>),
}

#[derive(Clone, Debug)]
pub struct Expr {
    pub kind: ExprKind,
    pub at: Span,
}

#[derive(Clone, Debug)]
pub enum ExprKind {
    Int(i64),
    Num(f64),
    Bool(bool),
    None,
    Time(i64),
    Color(u32),
    Text(Vec<Part>),
    Name(Name),
    /// Inferred enum case such as `.menu`, resolved from context.
    Dot(Name),
    Field(Box<Expr>, Name),
    /// `a?.b`
    Maybe(Box<Expr>, Name),
    Index(Box<Expr>, Box<Expr>),
    Call(Box<Expr>, Vec<Arg>, Option<Block>),
    Not(Box<Expr>),
    Minus(Box<Expr>),
    Binary(BinOp, Box<Expr>, Box<Expr>),
    Range {
        from: Box<Expr>,
        to: Box<Expr>,
        /// `...` is inclusive and `..<` is exclusive.
        closed: bool,
    },
    List(Vec<Expr>),
    /// Tuple literal `(a, b)`, destructured with `let (x, y) = ...` or indexed with `p.0`.
    Pair(Vec<Expr>),
    Map(Vec<(Expr, Expr)>),
    Lambda(Vec<Name>, Box<Block>),
    If(Box<If>),
    Match(Box<Expr>, Vec<Arm>),
    /// `add Event(...) because "..."`, returning the created record.
    Add(Box<Expr>, Option<Box<Expr>>),
}

#[derive(Clone, Debug)]
pub enum Part {
    Plain(String),
    Code(Expr),
}

#[derive(Clone, Debug)]
pub struct Arg {
    pub name: Option<Name>,
    pub value: Expr,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum BinOp {
    Add,
    Sub,
    Mul,
    Div,
    Rem,
    Eq,
    Ne,
    Lt,
    Le,
    Gt,
    Ge,
    And,
    Or,
    /// `??`
    Else,
    In,
}

impl BinOp {
    pub fn sign(self) -> &'static str {
        match self {
            BinOp::Add => "+",
            BinOp::Sub => "-",
            BinOp::Mul => "*",
            BinOp::Div => "/",
            BinOp::Rem => "%",
            BinOp::Eq => "==",
            BinOp::Ne => "!=",
            BinOp::Lt => "<",
            BinOp::Le => "<=",
            BinOp::Gt => ">",
            BinOp::Ge => ">=",
            BinOp::And => "&&",
            BinOp::Or => "||",
            BinOp::Else => "??",
            BinOp::In => "in",
        }
    }
}

#[derive(Clone, Debug)]
pub struct If {
    pub test: Test,
    pub then: Block,
    pub other: Option<Block>,
}

#[derive(Clone, Debug)]
pub enum Test {
    Is(Expr),
    /// Chained `if let` conditions (`if let x = maybe && let y = other && x > y`) evaluated in
    /// order.
    All(Vec<Cond>),
}

#[derive(Clone, Debug)]
pub enum Cond {
    Is(Expr),
    /// Binding name, initializer expression, and mutability flag (`var` vs `let`).
    Let(Name, Expr, bool),
}

#[derive(Clone, Debug)]
pub struct Arm {
    pub pattern: Vec<Pattern>,
    pub when: Option<Expr>,
    pub body: Block,
    pub at: Span,
}

#[derive(Clone, Debug)]
pub enum Pattern {
    /// Keep the qualifier in the reference span and the case name
    /// separate so a spelling fix leaves the qualifier intact.
    Case(Name, Vec<Name>, Span),
    Value(Expr),
    Else(Span),
    /// Wildcard binding pattern `n => ...`.
    Any(Name),
}

#[derive(Clone, Debug)]
pub struct Block {
    pub body: Vec<Stmt>,
    pub at: Span,
}

#[derive(Clone, Debug)]
pub struct Stmt {
    pub kind: StmtKind,
    pub at: Span,
}

#[derive(Clone, Debug)]
pub enum StmtKind {
    /// `state open = false` inside a view: local state retained per view instance.
    State {
        name: Name,
        ty: Option<TypeExpr>,
        value: Expr,
    },
    Let {
        name: Name,
        ty: Option<TypeExpr>,
        value: Expr,
        var: bool,
    },
    /// `let x = maybe else { return }`
    LetElse {
        name: Name,
        value: Expr,
        other: Block,
    },
    Set {
        to: Expr,
        op: Option<BinOp>,
        value: Expr,
    },
    For {
        names: Vec<Name>,
        /// Tuple destructuring names in `for (a, b) in ...`.
        apart: Vec<Name>,
        var: bool,
        over: Expr,
        body: Block,
    },
    While(Test, Block),
    Return(Option<Expr>),
    Break,
    Continue,
    Expr(Expr),
    Change {
        thing: Expr,
        set: Vec<(Name, Option<BinOp>, Expr)>,
        because: Option<Expr>,
    },
    Delete {
        /// Permanent deletion flag (`for_good`), requiring explicit user confirmation.
        for_good: bool,
        thing: Expr,
        because: Option<Expr>,
    },
    /// Starts a background task without awaiting it.
    Start(Expr),
    // Only in checks.
    Given(Name, Expr),
    /// Shared record seeded into the store before a check runs.
    GivenThing(Expr),
    Expect(Expr, Option<Expr>),
}

#[derive(Clone, Debug)]
pub struct Param {
    pub name: Name,
    pub ty: TypeExpr,
    pub default: Option<Expr>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Sort {
    /// Pure function.
    Fn,
    /// Handler allowed to mutate app state and shared data.
    Action,
    /// A task can wait for timers and files.
    Task,
    /// Pure view builder returning UI elements.
    View,
    /// Automated check interacting with the app like a user.
    Check,
}

impl Sort {
    pub fn word(self) -> &'static str {
        match self {
            Sort::Fn => "fn",
            Sort::Action => "action",
            Sort::Task => "task",
            Sort::View => "view",
            Sort::Check => "check",
        }
    }
}

#[derive(Clone, Debug)]
pub struct Fn {
    pub sort: Sort,
    pub name: Name,
    pub fixed: bool,
    pub params: Vec<Param>,
    pub result: Option<TypeExpr>,
    pub lines: Vec<Name>,
    pub body: Block,
    pub doc: Option<Arc<str>>,
    pub at: Span,
    /// Plain-English description when this item is offered to other apps.
    pub offer: Option<Arc<str>>,
}

#[derive(Clone, Debug)]
pub struct FieldDef {
    pub name: Name,
    pub ty: TypeExpr,
    pub default: Option<Expr>,
    /// Plain-English description for an extra field added to a shared kind.
    pub about: Option<Arc<str>>,
}

#[derive(Clone, Debug)]
pub struct Record {
    pub at: Span,
    pub name: Name,
    pub fields: Vec<FieldDef>,
    /// Invariants that every record of this kind must satisfy.
    pub rules: Vec<Rule>,
    pub fns: Vec<Fn>,
    pub doc: Option<Arc<str>>,
}

/// `must end >= start because "..."` or `unique name because "..."`.
#[derive(Clone, Debug)]
pub struct Rule {
    pub what: RuleWhat,
    pub because: Arc<str>,
    pub at: Span,
}

#[derive(Clone, Debug)]
pub enum RuleWhat {
    Must(Expr),
    Unique(Vec<Name>),
}

#[derive(Clone, Debug)]
pub struct Enum {
    pub at: Span,
    pub name: Name,
    pub cases: Vec<(Name, Vec<FieldDef>)>,
    pub fns: Vec<Fn>,
    pub doc: Option<Arc<str>>,
}

#[derive(Clone, Debug)]
pub struct Need {
    pub what: NeedWhat,
    pub because: Option<(Arc<str>, Span)>,
    pub at: Span,
}

#[derive(Clone, Debug)]
pub enum NeedWhat {
    /// `notices`
    Plain(Name),
    /// `Event(start, end) read, change`
    Data { kind: Name, fields: Vec<Name>, verbs: Vec<Name> },
    /// `Sprites.characters`
    App(Name, Name),
}

#[derive(Clone, Debug)]
pub struct Setting {
    pub name: Name,
    pub ty: TypeExpr,
    pub choices: Option<Expr>,
    pub default: Expr,
    pub lines: Vec<Name>,
    pub effect: Option<Expr>,
    pub reads: Option<Expr>,
    pub step: Option<Expr>,
    pub at: Span,
}

#[derive(Clone, Debug)]
pub struct Keep {
    pub name: Name,
    pub ty: Option<TypeExpr>,
    pub default: Option<Expr>,
    pub limit: Option<Expr>,
    pub about: Option<(Arc<str>, Span)>,
    pub at: Span,
}

#[derive(Clone, Debug)]
pub struct State {
    pub name: Name,
    pub ty: Option<TypeExpr>,
    pub value: Expr,
    pub lines: Vec<Name>,
    pub at: Span,
}

#[derive(Clone, Debug)]
pub struct On {
    pub event: Name,
    pub params: Vec<Name>,
    /// `on every 5s`, or `on changed Event(e)`
    pub every: Option<Expr>,
    /// `on hotkey "Print", "Ctrl+Alt+S"`
    pub hotkeys: Vec<(Arc<str>, Span)>,
    pub of: Option<Name>,
    /// Only while this holds.
    pub when: Option<Expr>,
    pub lines: Vec<Name>,
    pub body: Block,
    pub at: Span,
}

/// Migration block converting stored private data from an older type.
#[derive(Clone, Debug)]
pub struct Convert {
    pub name: Name,
    pub param: Param,
    pub body: Block,
    pub at: Span,
}

#[derive(Clone, Debug, Default)]
pub struct App {
    pub name: Name,
    /// `title`, `icon`, `width` and so on.
    pub about: Vec<(Name, Expr)>,
    pub needs: Vec<Need>,
    pub settings: Vec<Setting>,
    pub keeps: Vec<Keep>,
    pub states: Vec<State>,
    pub ons: Vec<On>,
    pub fns: Vec<Fn>,
    pub converts: Vec<Convert>,
    pub view: Option<(Block, Vec<Name>)>,
    /// Expression returning true while the app is busy and should defer version swaps.
    pub busy: Option<Expr>,
    /// File extensions this app handles by default (such as `"txt"`).
    pub opens: Vec<(Arc<str>, Span)>,
    /// Additional file extensions this app can open via "Open with".
    pub also: Vec<Arc<str>>,
    /// Declarative app menu block and the spec line IDs it implements.
    pub menus: Option<(Block, Vec<Name>, Span)>,
    pub at: Span,
}

#[derive(Clone, Debug)]
pub struct Check {
    pub line: Name,
    pub how: Arc<str>,
    pub body: Block,
    pub at: Span,
}

#[derive(Clone, Debug)]
pub struct Lens {
    pub name: Name,
    pub from: Name,
    pub steps: Vec<LensStep>,
    pub at: Span,
}

#[derive(Clone, Debug)]
pub struct LensStep {
    pub to: Vec<Name>,
    pub how: LensHow,
    pub at: Span,
}

#[derive(Clone, Debug)]
pub enum LensHow {
    /// Derived lens field computed from the source side; `writes` names the writable target field.
    From(Expr, Vec<Name>),
    /// `where …`
    Only(Expr),
    /// `hide title`
    Hide,
    /// `repeat shown one by one`
    OneByOne,
}

#[derive(Clone, Debug, Default)]
pub struct File {
    pub app: Option<App>,
    pub records: Vec<Record>,
    /// New shared kinds, and extra fields on kinds that exist.
    pub kinds: Vec<Record>,
    pub extends: Vec<Record>,
    pub enums: Vec<Enum>,
    pub fns: Vec<Fn>,
    pub checks: Vec<Check>,
    pub lenses: Vec<Lens>,
    pub lets: Vec<(Name, Option<TypeExpr>, Expr)>,
}
