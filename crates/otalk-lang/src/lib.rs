//! The `.otalk` compiler: lexer, parser, type checker, access validator, static analyzer, and
//! bytecode emitter.

pub mod access;
pub mod ast;
pub mod bindings;
pub mod check;
pub mod emit;
pub mod facts;
pub mod files;
pub mod guide;
pub mod hir;
pub mod incremental;
pub mod index;
mod validate;
pub use incremental::{BuildStats, COMPILER_VERSION, Compiler, HOST_API};
pub use index::{CheckInfo, Definition, Rule, SourceIndex};
pub mod lens;
pub mod lex;
pub mod library;
mod offers;
pub use offers::OfferChange;
pub mod parse;
mod privacy;
pub mod problem;
pub mod program;
pub mod rules;
pub mod source;
mod symbols;
pub mod types;
pub use source::{Diagnostic, Location, Position, Replacement, SourceMap, format_source};

use std::sync::OnceLock;

pub use check::{Inputs, Interface};
pub use problem::{Fix, Problem, Span, apply_fixes, show_all};
pub use program::{Failed, Program, accesses_of, compile, interface_of, needs_of, uses_apps};

static ICONS: OnceLock<Vec<&'static str>> = OnceLock::new();

/// Registers sorted valid Olo icon names so the compiler catches typos.
pub fn know_icons(names: Vec<&'static str>) {
    let _ = ICONS.set(names);
}

/// Returns true if `name` is a known icon (accepts any name if no icon list was registered).
pub fn is_icon(name: &str) -> bool {
    icon_names().is_empty() || icon_names().contains(&name)
}

pub(crate) fn icon_names() -> &'static [&'static str] {
    ICONS.get().map_or(&[], |v| v)
}

pub(crate) fn parse_count(n: usize) -> String {
    match n {
        0 => "nothing".into(),
        1 => "one value".into(),
        n => format!("{n} values"),
    }
}

pub mod worker;
pub use worker::{Build, Ticket, Worker};
