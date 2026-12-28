//! Use these enums for exhaustive host dispatch. The numeric indices
//! belong to this build's bytecode. Store source names across upgrades.

use crate::library::{Element, Entry, library};

macro_rules! dispatch {
    ($binding:ident, $descriptor:ident, $item:ident, $table:ident; $($case:ident = $index:literal => $name:literal,)+) => {
        #[derive(Clone,Copy,Debug,PartialEq,Eq,Hash)]
        #[repr(u16)]
        pub enum $binding {
            $($case = $index,)+
        }

        impl $binding {
            pub const ALL: &'static [Self] = &[$(Self::$case,)+];

            pub fn lookup(name: &str) -> Option<Self> {
                match name {
                    $($name => Some(Self::$case),)+
                    _ => None,
                }
            }

            pub const fn from_index(index: u16) -> Option<Self> {
                match index {
                    $($index => Some(Self::$case),)+
                    _ => None,
                }
            }

            pub const fn name(self) -> &'static str {
                match self {
                    $(Self::$case => $name,)+
                }
            }

            pub fn $item(self) -> &'static $descriptor {
                &library().$table[self as usize]
            }
        }
    }
}

include!(concat!(env!("OUT_DIR"), "/bindings.rs"));

use crate::{
    ast::Sort,
    hir::{DataWhat, E},
    types::Type,
};
use std::sync::Arc;

/// The host receives a typed query. Aliases share the same parameter
/// types and lower to the same operation on every provider.
pub struct ProviderMethod {
    pub name: &'static str,
    pub query: Query,
    pub doc: &'static str,
    pub timed: bool,
    pub since: u32,
    pub permission: &'static str,
    pub sort: Sort,
}

impl ProviderMethod {
    pub fn lookup(name: &str) -> Option<&'static Self> {
        QUERIES.iter().find(|op| op.name == name)
    }

    pub fn available(&self, timed: bool) -> bool {
        timed || !self.timed
    }
}

fn predicate(kind: u16) -> Type {
    Type::Fn([Type::Record(kind)].into(), Arc::new(Type::Bool))
}

macro_rules! queries {
    ($(
        $variant:ident, $timed:literal, [$($name:literal => $doc:literal),+];
        |$kind:ident| $params:expr => $result:expr;
        |$next:ident| $emit:expr;
    )+) => {
        #[derive(Clone,Copy,Debug,PartialEq,Eq)]
        pub enum Query { $($variant,)+ }

        pub(crate) const QUERIES: &[ProviderMethod] = &[
            $($(ProviderMethod { name:$name, query: Query::$variant, doc:$doc, timed:$timed, since:1, permission:"Kind read", sort:Sort::Fn },)+)+
        ];

        impl ProviderMethod {
            pub fn arguments(&self, record:u16) -> Vec<(&'static str, Type, bool)> {
                match self.query { $(Query::$variant => { let $kind=record; $params },)+ }
            }
            pub fn result(&self, record:u16) -> Type {
                match self.query { $(Query::$variant => { let $kind=record; $result },)+ }
            }
            pub(crate) fn lower(&self, values:Vec<Option<E>>) -> (DataWhat,Option<E>) {
                let mut values=values.into_iter();
                let mut next=||values.next().flatten();
                match self.query { $(Query::$variant => { let $next=&mut next; $emit },)+ }
            }
        }
    }
}

queries! {
    All, false, ["all" => "Read all visible records."];
    |_k| vec![] => Type::list(Type::Record(_k));
    |_next| (DataWhat::List,None);

    Where, false, ["where" => "Keep records that satisfy the predicate.", "filter" => "Alias of `where`."];
    |k| vec![("test",predicate(k),false)] => Type::list(Type::Record(k));
    |next| (DataWhat::List,next());

    Find, false, ["find" => "Read the first match, or `none`.", "first" => "Alias of `find`."];
    |k| vec![("test",predicate(k),false)] => Type::option(Type::Record(k));
    |next| (DataWhat::First,next());

    Count, false, ["count" => "Count visible records, optionally filtered."];
    |_k| vec![("test",predicate(_k),true)] => Type::Int;
    |next| (DataWhat::Count,next());

    Get, false, ["get" => "Read a record by ID, or return `none`."];
    |k| vec![("id",Type::Id(k),false)] => Type::option(Type::Record(k));
    |next| (DataWhat::Get(next().expect("checked ID")),None);

    Whole, true, ["whole" => "Read the original series for an occurrence. Requires a start time."];
    |k| vec![("id",Type::Id(k),false)] => Type::option(Type::Record(k));
    |next| (DataWhat::Whole(next().expect("checked ID")),None);

    Between, true, ["between" => "Read records overlapping the interval. Requires a start time."];
    |k| vec![("from",Type::Time,false),("to",Type::Time,false),("where",predicate(k),true)] => Type::list(Type::Record(k));
    |next| (DataWhat::Between(next().expect("checked start"),next().expect("checked end")),next());
}
