//! Source code coloured by syntax, in process: tree-sitter's grammars for
//! every major language and the formats met beside them (each a parser
//! compiled in) and their highlight queries, the captures they make
//! mapped to the token classes the palette colours ([`Class`],
//! `olo_theme::Palette::syntax`). One table ([`LANGUAGES`]) for every
//! place Olo shows code: StyledEdit, Quick Look, the palette's answers.
//!
//! A [`Highlighter`] keeps one text's syntax tree. Parsing is the slow
//! part (a second for 100,000 lines of Rust, 16 ms to take in one
//! keystroke there), so it never happens on the caller's thread: the
//! highlighter hands out a [`Job`] (the text as it is and the tree as it
//! was) for a worker to [`run`](Job::run), and takes the new tree back
//! with [`Highlighter::done`]. Edits made meanwhile are applied to both
//! trees, so the colours stay on the characters they belong to until the
//! new tree comes. Colouring is quick and done where it's asked for:
//! [`Highlighter::classes`] runs the query over just the bytes asked
//! for (a line of what shows: a screenful in a third of a millisecond).
//! A text shown whole and never edited (a preview, a snippet) is
//! coloured in one call, on a worker: [`colour`].
//!
//! Which language a file is in: [`detect`] (its name, its extension, where
//! it is, its first line); what a Markdown code block's fence names:
//! [`by_name`].
//!
//! Where two rules of a query colour the same node, the later one wins,
//! as in tree-sitter's own highlighter and Neovim's (a query begins with
//! the rule for any name and goes on to the particular). A few grammars'
//! queries were written when the first won: the table says which
//! ([`Language::first_wins`]).

use std::{
    ops::{ControlFlow, Range},
    path::Path,
    sync::{
        OnceLock,
        atomic::{AtomicBool, Ordering},
    },
};

pub use olo_theme::Syntax as Class;
use streaming_iterator::StreamingIterator;
use tree_sitter::{InputEdit, ParseOptions, ParseState, Parser, Point, Query, QueryCursor, QueryMatch, QueryPredicate, QueryPredicateArg, Tree};

/// The grammars kept in this crate (`grammars/README.md`: Olo's own, and
/// one whose crate can't be used), compiled in by `build.rs`.
mod kept {
    use tree_sitter_language::LanguageFn;

    unsafe extern "C" {
        fn tree_sitter_alloy() -> *const ();
        fn tree_sitter_crumpet() -> *const ();
        fn tree_sitter_dotenv() -> *const ();
        fn tree_sitter_ebnf() -> *const ();
        fn tree_sitter_gherkin() -> *const ();
        fn tree_sitter_gitattributes() -> *const ();
        fn tree_sitter_gitignore() -> *const ();
        fn tree_sitter_just() -> *const ();
        fn tree_sitter_ply() -> *const ();
        fn tree_sitter_udev() -> *const ();
    }

    pub const ALLOY: LanguageFn = unsafe { LanguageFn::from_raw(tree_sitter_alloy) };
    pub const CRUMPET: LanguageFn = unsafe { LanguageFn::from_raw(tree_sitter_crumpet) };
    pub const DOTENV: LanguageFn = unsafe { LanguageFn::from_raw(tree_sitter_dotenv) };
    pub const EBNF: LanguageFn = unsafe { LanguageFn::from_raw(tree_sitter_ebnf) };
    pub const GHERKIN: LanguageFn = unsafe { LanguageFn::from_raw(tree_sitter_gherkin) };
    pub const GITATTRIBUTES: LanguageFn = unsafe { LanguageFn::from_raw(tree_sitter_gitattributes) };
    pub const GITIGNORE: LanguageFn = unsafe { LanguageFn::from_raw(tree_sitter_gitignore) };
    pub const JUST: LanguageFn = unsafe { LanguageFn::from_raw(tree_sitter_just) };
    pub const PLY: LanguageFn = unsafe { LanguageFn::from_raw(tree_sitter_ply) };
    pub const UDEV: LanguageFn = unsafe { LanguageFn::from_raw(tree_sitter_udev) };
}

/// A language Olo colours.
pub struct Language {
    /// Short and stable: what's saved, what a code block's fence says.
    pub id: &'static str,
    /// As a menu or the status line says it.
    pub name: &'static str,
    /// Other names a fence gives it (`rs`, `py`, `sh`).
    pub aliases: &'static [&'static str],
    /// Its files' extensions, lower case, without the dot: the last part
    /// of a name (`rs`) or more of it (`nuget.cache`).
    pub extensions: &'static [&'static str],
    /// Its files' whole names (`Makefile`, `.gitignore`), a `*` in one
    /// standing for anything (`Dockerfile.*`, `requirements*.txt`).
    pub file_names: &'static [&'static str],
    /// What a `#!` line runs it with.
    pub interpreters: &'static [&'static str],
    /// Its query was written for a highlighter in which the first of two
    /// rules for a node won (the rule for any name comes last in it).
    pub first_wins: bool,
    grammar: fn() -> tree_sitter::Language,
    query: fn() -> String,
    /// Its grammar and compiled query, made the first time a job needs
    /// them (a query takes up to half a second to compile: on a worker).
    ready: OnceLock<Option<Ready>>,
}

impl std::fmt::Debug for Language {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.id)
    }
}

impl PartialEq for Language {
    fn eq(&self, other: &Language) -> bool {
        self.id == other.id
    }
}

/// A language made ready to parse and colour.
struct Ready {
    grammar: tree_sitter::Language,
    query: Query,
    /// Each capture's class (None: not a colour, `@spell` say).
    classes: Vec<Option<Class>>,
    /// Each pattern's own conditions and standing.
    rules: Vec<Rule>,
}

/// What a query's pattern asks beyond its shape: the conditions
/// tree-sitter leaves to whoever runs the query (`#lua-match?`,
/// `#has-ancestor?`: Neovim's, which many grammars' queries are written
/// with), and how it stands among the patterns for the same text
/// (`#set! priority`, 100 unless it says).
struct Rule {
    tests: Vec<Test>,
    priority: u32,
}

enum Test {
    /// The capture's text matches (or must not).
    Text { capture: u32, re: regex::Regex, want: bool },
    /// A node of one of these kinds is above the capture's (its parent
    /// only, or anywhere above), or must not be.
    Above { capture: u32, kinds: Vec<Box<str>>, parent: bool, want: bool },
    /// A condition Olo doesn't know: its pattern colours nothing, rather
    /// than everything it would without the condition.
    Never,
}

impl Rule {
    fn of(query: &Query, pattern: usize) -> Rule {
        let tests = query.general_predicates(pattern).iter().filter_map(Test::of).collect();
        let priority = query.property_settings(pattern).iter().find(|p| &*p.key == "priority").and_then(|p| p.value.as_deref()?.parse().ok()).unwrap_or(100);
        Rule { tests, priority }
    }
}

impl Test {
    /// None: not a condition (`#offset!` and the like change what a
    /// capture covers; Olo colours the node).
    fn of(p: &QueryPredicate) -> Option<Test> {
        let op = &*p.operator;
        if op.ends_with('!') {
            return None;
        }
        let Some(QueryPredicateArg::Capture(capture)) = p.args.first() else { return Some(Test::Never) };
        let capture = *capture;
        let words = || {
            p.args[1..].iter().filter_map(|a| match a {
                QueryPredicateArg::String(s) => Some(s.clone()),
                QueryPredicateArg::Capture(_) => None,
            })
        };
        Some(match op {
            "lua-match?" | "not-lua-match?" => match words().next().and_then(|w| lua_pattern(&w)) {
                Some(re) => Test::Text { capture, re, want: op == "lua-match?" },
                None => Test::Never,
            },
            "has-ancestor?" | "not-has-ancestor?" | "has-parent?" | "not-has-parent?" => {
                Test::Above { capture, kinds: words().collect(), parent: op.contains("parent"), want: !op.starts_with("not-") }
            }
            _ => Test::Never,
        })
    }

    fn holds(&self, m: &QueryMatch, text: &str) -> bool {
        let nodes = |capture: u32| m.captures().iter().filter(move |c| c.index == capture).map(|c| c.node);
        match self {
            Test::Never => false,
            Test::Text { capture, re, want } => nodes(*capture).all(|n| text.get(n.byte_range()).is_some_and(|t| re.is_match(t)) == *want),
            Test::Above { capture, kinds, parent, want } => nodes(*capture).all(|n| {
                let mut up = n.parent();
                let mut found = false;
                while let Some(n) = up {
                    if kinds.iter().any(|k| k.as_ref() == n.kind()) {
                        found = true;
                        break;
                    }
                    if *parent {
                        break;
                    }
                    up = n.parent();
                }
                found == *want
            }),
        }
    }
}

/// A Lua pattern (what `#lua-match?` is given) as a regular expression.
/// None: it has what a regular expression can't say (`%b()`, `%f[…]`).
fn lua_pattern(pattern: &str) -> Option<regex::Regex> {
    let mut out = String::from("(?s)");
    let mut chars = pattern.chars().peekable();
    // Inside `[…]`; and whether what was just written is something a
    // `*`, `+`, `-` or `?` can repeat (else the character is itself).
    let (mut in_set, mut item, mut first) = (false, false, true);
    while let Some(c) = chars.next() {
        let was_first = std::mem::replace(&mut first, false);
        match c {
            '%' => {
                let e = chars.next()?;
                let class = match e.to_ascii_lowercase() {
                    'a' => "A-Za-z",
                    'd' => "0-9",
                    'l' => "a-z",
                    'u' => "A-Z",
                    'w' => "A-Za-z0-9",
                    's' => r"\s",
                    'x' => "0-9A-Fa-f",
                    'p' => "[:punct:]",
                    'c' => "[:cntrl:]",
                    'b' | 'f' => return None,
                    // (A class this doesn't know: `%g`. Not the letter.)
                    _ if e.is_ascii_alphabetic() => return None,
                    _ => "",
                };
                match () {
                    // (An escaped character: itself.)
                    _ if class.is_empty() => out.push_str(&regex::escape(&e.to_string())),
                    _ if in_set && e.is_ascii_uppercase() => return None,
                    _ if in_set => out.push_str(class),
                    _ if e.is_ascii_uppercase() => out.push_str(&format!("[^{class}]")),
                    _ => out.push_str(&format!("[{class}]")),
                }
                item = true;
            }
            '[' if !in_set => {
                in_set = true;
                out.push('[');
                if chars.peek() == Some(&'^') {
                    chars.next();
                    out.push('^');
                }
            }
            ']' if in_set => {
                in_set = false;
                out.push(']');
                item = true;
            }
            _ if in_set => {
                if matches!(c, '[' | '\\' | '&' | '~') {
                    out.push('\\');
                }
                out.push(c);
            }
            '-' if item => {
                out.push_str("*?");
                item = false;
            }
            '*' | '+' | '?' if item => {
                out.push(c);
                item = false;
            }
            '.' => {
                out.push('.');
                item = true;
            }
            '^' if was_first => out.push('^'),
            '$' if chars.peek().is_none() => out.push('$'),
            '(' => {
                out.push('(');
                item = false;
            }
            ')' => {
                out.push(')');
                item = true;
            }
            _ => {
                out.push_str(&regex::escape(&c.to_string()));
                item = true;
            }
        }
    }
    if in_set {
        return None;
    }
    regex::Regex::new(&out).ok()
}

impl Language {
    fn ready(&self) -> Option<&Ready> {
        self.ready
            .get_or_init(|| {
                let grammar = (self.grammar)();
                let query = Query::new(&grammar, &(self.query)()).ok()?;
                let classes = query.capture_names().iter().map(|n| class_of(n)).collect();
                let rules = (0..query.pattern_count()).map(|i| Rule::of(&query, i)).collect();
                Some(Ready { grammar, query, classes, rules })
            })
            .as_ref()
    }

    /// Whether it's ready to colour (its first job has run).
    pub fn is_ready(&self) -> bool {
        self.ready.get().is_some_and(Option::is_some)
    }
}

/// The class a capture's name colours as: the first of its dotted parts
/// that says (`function.method.call` is a function, `string.special.uri`
/// a link). None: it isn't a colour at all; `Plain`: it takes the colour
/// of what it's in away (a variable in a string's interpolation).
pub fn class_of(capture: &str) -> Option<Class> {
    let full = capture.trim_start_matches('_');
    let class = match full {
        "string.special.uri" | "text.uri" | "markup.link" | "markup.link.url" | "string.special.url" => Class::Link,
        // (A key of a data format: JSON's.)
        "string.special.key" => Class::Attribute,
        "string.special.symbol" | "string.escape" | "escape" | "character.special" | "constant.character.escape" | "symbol" => Class::Constant,
        "variable.builtin" | "variable.language" | "constant.builtin" | "boolean" | "constant.macro" => Class::Constant,
        // (`type.qualifier`: what Neovim's queries called `const`, `uniform`, `static`.)
        "keyword.operator" | "keyword.conditional.ternary" | "type.qualifier" => Class::Keyword,
        "punctuation.special" | "embedded" => Class::Plain,
        "tag.attribute" | "attribute" | "attribute.builtin" | "decorator" | "annotation" => Class::Attribute,
        "constructor" => Class::Type,
        "markup.raw" => Class::String,
        _ => {
            let first = full.split('.').next().unwrap_or(full);
            match first {
                "comment" => Class::Comment,
                "string" | "character" | "regex" => Class::String,
                "number" | "float" | "integer" => Class::Number,
                "constant" => Class::Constant,
                "keyword" | "conditional" | "repeat" | "include" | "exception" | "storageclass" | "preproc" | "define" | "import" | "directive" | "label" => Class::Keyword,
                "function" | "method" | "macro" => Class::Function,
                "type" | "class" | "interface" | "struct" | "enum" => Class::Type,
                "tag" => Class::Tag,
                "markup" if full.starts_with("markup.heading") || full.starts_with("markup.title") => Class::Heading,
                "text" if full.starts_with("text.title") => Class::Heading,
                "variable" | "parameter" | "property" | "field" | "punctuation" | "operator" | "delimiter" | "none" | "module" | "namespace" | "identifier" | "local" => Class::Plain,
                _ => return None,
            }
        }
    };
    Some(class)
}

macro_rules! lang {
    (first_wins $($rest:tt)*) => {
        lang!(@ true, $($rest)*)
    };
    (@ $first:literal, $id:literal, $name:literal, $grammar:expr, $query:expr, aliases: [$($a:literal),*], ext: [$($e:literal),*], files: [$($f:literal),*], run: [$($r:literal),*]) => {
        Language {
            id: $id,
            name: $name,
            aliases: &[$($a),*],
            extensions: &[$($e),*],
            file_names: &[$($f),*],
            interpreters: &[$($r),*],
            first_wins: $first,
            grammar: || $grammar.into(),
            query: || $query.into(),
            ready: OnceLock::new(),
        }
    };
    ($id:literal, $($rest:tt)*) => {
        lang!(@ false, $id, $($rest)*)
    };
}

/// Queries one after another: the base language's first, then what the
/// one made from it adds (C's, then C++'s), a later rule winning.
fn joined(parts: &[&str]) -> String {
    parts.join("\n")
}

/// What a query adds to the language it is made from, where its file has
/// that language's rules of some earlier day pasted above the line that
/// names it (`; inherits: c`): what follows the line.
fn added_to<'a>(query: &'a str, inherits: &str) -> &'a str {
    query.split_once(inherits).map_or(query, |(_, added)| added)
}

/// Olo's additions to the data formats' queries, so that they read alike:
/// a key is an attribute and a section a heading in each (their own
/// queries call a key a property, a type or a string).
const TOML_KEYS: &str = "
(bare_key) @attribute
(quoted_key) @attribute
(table [(bare_key) (quoted_key)] @markup.heading)
(table (dotted_key [(bare_key) (quoted_key)] @markup.heading))
(table (dotted_key (dotted_key [(bare_key) (quoted_key)] @markup.heading)))
(table_array_element [(bare_key) (quoted_key)] @markup.heading)
(table_array_element (dotted_key [(bare_key) (quoted_key)] @markup.heading))
(table_array_element (dotted_key (dotted_key [(bare_key) (quoted_key)] @markup.heading)))
";
const YAML_KEYS: &str = "
(block_mapping_pair key: (flow_node [(double_quote_scalar) (single_quote_scalar)] @attribute))
(block_mapping_pair key: (flow_node (plain_scalar (string_scalar) @attribute)))
(flow_mapping (_ key: (flow_node [(double_quote_scalar) (single_quote_scalar)] @attribute)))
(flow_mapping (_ key: (flow_node (plain_scalar (string_scalar) @attribute))))
";
const INI_KEYS: &str = "
(setting (setting_name) @attribute)
(section_name (text) @markup.heading)
";
const PROPERTIES_KEYS: &str = "
(property (key) @attribute)
";
/// (An attribute's name, as HTML's query has it.)
const XML_KEYS: &str = "
(Attribute (Name) @attribute)
";
/// Device Tree's query has no rule for a value: its strings and numbers.
const DEVICETREE_VALUES: &str = "
[(string_literal) (system_lib_string)] @string
(integer_literal) @number
";

/// Every language Olo colours, by its id.
pub static LANGUAGES: [Language; 82] = [
    lang!("alloy", "Alloy", kept::ALLOY, include_str!("../queries/alloy.scm"),
        aliases: [], ext: ["al"], files: [], run: []),
    lang!("apex", "Apex", tree_sitter_sfapex::apex::LANGUAGE, tree_sitter_sfapex::apex::HIGHLIGHTS_QUERY,
        aliases: [], ext: ["cls", "apex", "trigger"], files: [], run: []),
    lang!("asm", "Assembly", tree_sitter_asm::LANGUAGE, tree_sitter_asm::HIGHLIGHTS_QUERY,
        aliases: ["assembly", "nasm", "gas"], ext: ["s", "asm", "nasm"], files: [], run: []),
    lang!("bash", "Shell", tree_sitter_bash::LANGUAGE, tree_sitter_bash::HIGHLIGHT_QUERY,
        aliases: ["sh", "shell", "shellscript", "zsh", "ksh", "console"],
        ext: ["sh", "bash", "zsh", "ksh", "ebuild", "eclass", "bats", "zsh-theme"],
        files: [".bashrc", ".bash_profile", ".bash_logout", ".bash_aliases", ".bash_functions", ".zshrc", ".zprofile", ".zshenv", ".zlogin", ".zlogout", ".kshrc", ".profile", ".xprofile", ".xinitrc", ".xsession", ".xsessionrc", ".envrc", "bashrc", "zshrc", "PKGBUILD", "APKBUILD"],
        run: ["sh", "bash", "zsh", "ksh", "dash", "ash"]),
    lang!(first_wins "batch", "Batch", tree_sitter_batch::LANGUAGE, tree_sitter_batch::HIGHLIGHTS_QUERY,
        aliases: ["bat", "cmd", "dosbatch"], ext: ["bat", "cmd"], files: [], run: []),
    lang!("c", "C", tree_sitter_c::LANGUAGE, tree_sitter_c::HIGHLIGHT_QUERY,
        aliases: [], ext: ["c", "h"], files: [], run: []),
    lang!("clojure", "Clojure", tree_sitter_clojure_orchard::LANGUAGE, tree_sitter_clojure_orchard::HIGHLIGHTS_QUERY,
        aliases: ["clj", "edn"], ext: ["clj", "cljs", "cljc", "cljx", "edn", "bb"], files: [], run: ["clojure", "clj", "bb"]),
    lang!("cmake", "CMake", tree_sitter_cmake::LANGUAGE, tree_sitter_cmake::HIGHLIGHTS_QUERY,
        aliases: [], ext: ["cmake", "cmake.in"], files: ["CMakeLists.txt"], run: []),
    lang!("cpp", "C++", tree_sitter_cpp::LANGUAGE, joined(&[tree_sitter_c::HIGHLIGHT_QUERY, tree_sitter_cpp::HIGHLIGHT_QUERY]),
        aliases: ["c++", "cxx", "cc"], ext: ["cc", "cpp", "cxx", "c++", "hh", "hpp", "hxx", "h++", "ipp", "tpp", "tcc", "txx", "inl", "ixx", "cppm", "ino"], files: [], run: []),
    lang!("crumpet", "Crumpet", kept::CRUMPET, include_str!("../queries/crumpet.scm"),
        aliases: ["crumpet2"], ext: ["crum"], files: [], run: ["crumpet"]),
    lang!("csharp", "C#", tree_sitter_c_sharp::LANGUAGE, tree_sitter_c_sharp::HIGHLIGHTS_QUERY,
        aliases: ["c#", "cs"], ext: ["cs", "csx", "cake"], files: [], run: []),
    lang!("css", "CSS", tree_sitter_css::LANGUAGE, tree_sitter_css::HIGHLIGHTS_QUERY,
        aliases: [], ext: ["css", "pcss", "postcss"], files: [], run: []),
    lang!("dart", "Dart", tree_sitter_dart::LANGUAGE, tree_sitter_dart::HIGHLIGHTS_QUERY,
        aliases: [], ext: ["dart"], files: [], run: []),
    lang!(first_wins "devicetree", "Device Tree", tree_sitter_devicetree::LANGUAGE, joined(&[tree_sitter_devicetree::HIGHLIGHTS_QUERY, DEVICETREE_VALUES]),
        aliases: ["dts"], ext: ["dts", "dtsi", "dtso"], files: [], run: []),
    lang!("diff", "Diff", tree_sitter_diff::LANGUAGE, tree_sitter_diff::HIGHLIGHTS_QUERY,
        aliases: ["patch"], ext: ["diff", "patch", "rej"], files: [], run: []),
    lang!("dockerfile", "Dockerfile", tree_sitter_dockerfile_updated::language(), include_str!("../queries/dockerfile.scm"),
        aliases: ["docker", "containerfile"], ext: ["dockerfile", "containerfile"], files: ["Dockerfile", "Containerfile", "Dockerfile.*", "Containerfile.*"], run: []),
    lang!("dotenv", "Environment", kept::DOTENV, include_str!("../queries/dotenv.scm"),
        aliases: ["env"], ext: ["env"], files: [".flaskenv", ".dev.vars", ".env.*"], run: []),
    lang!("ebnf", "EBNF", kept::EBNF, include_str!("../queries/ebnf.scm"),
        aliases: [], ext: ["ebnf"], files: [], run: []),
    lang!(first_wins "elisp", "Emacs Lisp", tree_sitter_elisp::LANGUAGE, tree_sitter_elisp::HIGHLIGHTS_QUERY,
        aliases: ["emacs-lisp", "emacs"], ext: ["el"], files: [".emacs", "_emacs", ".gnus", ".spacemacs", "Cask", "Eldev"], run: ["emacs"]),
    lang!("elixir", "Elixir", tree_sitter_elixir::LANGUAGE, tree_sitter_elixir::HIGHLIGHTS_QUERY,
        aliases: ["ex"], ext: ["ex", "exs"], files: ["mix.lock"], run: ["elixir"]),
    lang!("erb", "Embedded Template", tree_sitter_embedded_template::LANGUAGE, tree_sitter_embedded_template::HIGHLIGHTS_QUERY,
        aliases: ["ejs", "rhtml"], ext: ["erb", "ejs", "rhtml"], files: [], run: []),
    lang!("erlang", "Erlang", tree_sitter_erlang::LANGUAGE, tree_sitter_erlang::HIGHLIGHTS_QUERY,
        aliases: ["erl"], ext: ["erl", "hrl", "escript"], files: ["rebar.config"], run: ["escript"]),
    lang!("fish", "Fish", tree_sitter_fish::language(), tree_sitter_fish::HIGHLIGHTS_QUERY,
        aliases: [], ext: ["fish"], files: [], run: ["fish"]),
    lang!("fsharp", "F#", tree_sitter_fsharp::LANGUAGE_FSHARP, tree_sitter_fsharp::HIGHLIGHTS_QUERY,
        aliases: ["f#", "fs"], ext: ["fs", "fsx", "fsscript"], files: [], run: []),
    lang!("fsharp-signature", "F# Signature", tree_sitter_fsharp::LANGUAGE_SIGNATURE, include_str!("../queries/fsharp-signature.scm"),
        aliases: ["fsi"], ext: ["fsi"], files: [], run: []),
    lang!("gherkin", "Gherkin", kept::GHERKIN, include_str!("../queries/gherkin.scm"),
        aliases: ["cucumber", "feature"], ext: ["feature"], files: [], run: []),
    lang!("gitattributes", "Git Attributes", kept::GITATTRIBUTES, include_str!("../queries/gitattributes.scm"),
        aliases: [], ext: ["gitattributes"], files: [], run: []),
    lang!("gitignore", "Git Ignore", kept::GITIGNORE, include_str!("../queries/gitignore.scm"),
        aliases: ["ignore"],
        ext: ["gitignore", "dockerignore", "npmignore", "prettierignore", "eslintignore"],
        files: [".ignore", ".git-blame-ignore-revs", ".*ignore"], run: []),
    lang!("glsl", "GLSL", tree_sitter_glsl::LANGUAGE_GLSL, joined(&[tree_sitter_c::HIGHLIGHT_QUERY, added_to(tree_sitter_glsl::HIGHLIGHTS_QUERY, "; inherits: c")]),
        aliases: [], ext: ["glsl", "vert", "frag", "geom", "comp", "tesc", "tese", "vsh", "fsh", "gsh"], files: [], run: []),
    lang!(first_wins "go", "Go", tree_sitter_go::LANGUAGE, tree_sitter_go::HIGHLIGHTS_QUERY,
        aliases: ["golang"], ext: ["go"], files: [], run: []),
    lang!("gomod", "Go Module", tree_sitter_gomod_orchard::LANGUAGE, tree_sitter_gomod_orchard::HIGHLIGHTS_QUERY,
        aliases: ["go.mod"], ext: [], files: ["go.mod", "go.work"], run: []),
    lang!("graphql", "GraphQL", tree_sitter_graphql::LANGUAGE, include_str!("../queries/graphql.scm"),
        aliases: ["gql"], ext: ["graphql", "graphqls", "gql"], files: [], run: []),
    lang!("groovy", "Groovy", tree_sitter_groovy::LANGUAGE, include_str!("../queries/groovy.scm"),
        aliases: ["gradle"], ext: ["groovy", "gradle", "gvy", "gy"], files: ["Jenkinsfile", "Jenkinsfile.*"], run: ["groovy"]),
    lang!("haskell", "Haskell", tree_sitter_haskell::LANGUAGE, include_str!("../queries/haskell.scm"),
        aliases: ["hs"], ext: ["hs", "hs-boot", "hsc"], files: [], run: ["runhaskell"]),
    lang!("hcl", "HCL", tree_sitter_hcl::LANGUAGE, include_str!("../queries/hcl.scm"),
        aliases: ["terraform", "tf"], ext: ["hcl", "tf", "tfvars", "nomad"], files: [".terraformrc", "terraform.rc"], run: []),
    lang!("html", "HTML", tree_sitter_html::LANGUAGE, tree_sitter_html::HIGHLIGHTS_QUERY,
        aliases: ["xhtml"], ext: ["html", "htm", "xhtml", "shtml"], files: [], run: []),
    lang!("ini", "INI", tree_sitter_ini::LANGUAGE, joined(&[tree_sitter_ini::HIGHLIGHTS_QUERY, INI_KEYS]),
        aliases: ["dosini", "systemd", "desktop"],
        ext: ["ini", "cfg", "desktop", "service", "socket", "timer", "mount", "automount", "target", "slice", "path", "network", "netdev", "link", "conf", "container", "volume", "pod", "kube", "nmconnection", "repo", "flatpakrepo", "flatpakref", "directory"],
        files: [".gitconfig", ".gitmodules", ".lfsconfig", ".editorconfig", ".globalconfig", ".npmrc", ".hgrc", ".pypirc", ".flake8", ".coveragerc", ".gitlint", "pylintrc", ".pylintrc", "setup.cfg", "tox.ini", "mimeapps.list"], run: []),
    lang!("java", "Java", tree_sitter_java::LANGUAGE, tree_sitter_java::HIGHLIGHTS_QUERY,
        aliases: [], ext: ["java", "jav", "jsh"], files: [], run: []),
    lang!("javascript", "JavaScript", tree_sitter_javascript::LANGUAGE, joined(&[tree_sitter_javascript::HIGHLIGHT_QUERY, tree_sitter_javascript::JSX_HIGHLIGHT_QUERY]),
        aliases: ["js", "jsx", "node", "ecmascript"], ext: ["js", "mjs", "cjs", "jsx", "es6", "jsm", "pac"], files: ["Jakefile"], run: ["node", "nodejs", "deno", "bun", "qjs"]),
    lang!("jinja", "Jinja", tree_sitter_jinja2::LANGUAGE, tree_sitter_jinja2::HIGHLIGHTS_QUERY,
        aliases: ["jinja2", "j2"], ext: ["j2", "jinja", "jinja2"], files: [], run: []),
    lang!(first_wins "json", "JSON", tree_sitter_json::LANGUAGE, tree_sitter_json::HIGHLIGHTS_QUERY,
        aliases: ["jsonc", "json5"],
        ext: ["json", "jsonc", "json5", "geojson", "topojson", "jsonld", "webmanifest", "jsonl", "ndjson", "har", "ipynb", "nuget.cache", "sarif", "code-workspace", "tfstate", "tfstate.backup", "slnf", "avsc", "gltf", "tsbuildinfo", "js.map", "css.map"],
        files: [".babelrc", ".eslintrc", "flake.lock", ".prettierrc", ".swcrc", ".jshintrc", ".stylelintrc", ".watchmanconfig", ".arcconfig", ".firebaserc", ".bowerrc", "composer.lock", "Pipfile.lock", "bun.lock", "deno.lock"], run: []),
    lang!("julia", "Julia", tree_sitter_julia::LANGUAGE, include_str!("../queries/julia.scm"),
        aliases: ["jl"], ext: ["jl"], files: [], run: ["julia"]),
    lang!("just", "Justfile", kept::JUST, include_str!("../queries/just.scm"),
        aliases: ["justfile"], ext: ["just"], files: ["justfile", "Justfile", ".justfile", "JUSTFILE"], run: ["just"]),
    lang!("kotlin", "Kotlin", tree_sitter_kotlin_ng::LANGUAGE, include_str!("../queries/kotlin.scm"),
        aliases: ["kt", "kts"], ext: ["kt", "kts"], files: [], run: []),
    lang!("latex", "LaTeX", codebook_tree_sitter_latex::LANGUAGE, include_str!("../queries/latex.scm"),
        aliases: ["tex"], ext: ["tex", "ltx", "sty", "cls", "tikz"], files: [], run: []),
    lang!("lua", "Lua", tree_sitter_lua::LANGUAGE, tree_sitter_lua::HIGHLIGHTS_QUERY,
        aliases: [], ext: ["lua", "rockspec", "nse", "wlua"], files: [".luacheckrc", ".busted"], run: ["lua", "luajit"]),
    lang!("make", "Makefile", tree_sitter_make::LANGUAGE, tree_sitter_make::HIGHLIGHTS_QUERY,
        aliases: ["makefile", "mk"], ext: ["mk", "mak", "make"], files: ["Makefile", "makefile", "GNUmakefile", "Kbuild", "Makefile.*", "makefile.*", "GNUmakefile.*"], run: ["make"]),
    lang!("matlab", "MATLAB", tree_sitter_matlab::LANGUAGE, include_str!("../queries/matlab.scm"),
        aliases: ["octave"], ext: ["m"], files: [], run: ["octave"]),
    lang!("nginx", "nginx", tree_sitter_nginx::LANGUAGE, include_str!("../queries/nginx.scm"),
        aliases: [], ext: ["nginx", "nginxconf"], files: ["nginx.conf"], run: []),
    lang!(first_wins "nix", "Nix", tree_sitter_nix::LANGUAGE, tree_sitter_nix::HIGHLIGHTS_QUERY,
        aliases: [], ext: ["nix"], files: [], run: []),
    lang!("objc", "Objective-C", tree_sitter_objc::LANGUAGE, joined(&[tree_sitter_c::HIGHLIGHT_QUERY, tree_sitter_objc::HIGHLIGHTS_QUERY]),
        aliases: ["objective-c", "objectivec"], ext: ["m"], files: [], run: []),
    lang!("ocaml", "OCaml", tree_sitter_ocaml::LANGUAGE_OCAML, tree_sitter_ocaml::HIGHLIGHTS_QUERY,
        aliases: ["ml"], ext: ["ml", "mll", "mly"], files: [], run: ["ocaml"]),
    lang!("ocaml-interface", "OCaml Interface", tree_sitter_ocaml::LANGUAGE_OCAML_INTERFACE, tree_sitter_ocaml::HIGHLIGHTS_QUERY,
        aliases: ["mli"], ext: ["mli"], files: [], run: []),
    lang!("otalk", "otalk", kept::PLY, include_str!("../queries/ply.scm"),
        aliases: [], ext: ["otalk"], files: [], run: ["otalk"]),
    lang!(first_wins "pascal", "Pascal", tree_sitter_pascal::LANGUAGE, include_str!("../queries/pascal.scm"),
        aliases: ["delphi", "objectpascal"], ext: ["pas", "pp", "dpr", "lpr"], files: [], run: []),
    lang!("perl", "Perl", ts_parser_perl::LANGUAGE, ts_parser_perl::HIGHLIGHTS_QUERY,
        aliases: ["pl"], ext: ["pl", "pm", "pod", "t", "psgi", "plx"], files: ["cpanfile"], run: ["perl"]),
    lang!("php", "PHP", tree_sitter_php::LANGUAGE_PHP, tree_sitter_php::HIGHLIGHTS_QUERY,
        aliases: [], ext: ["php", "phtml", "php3", "php4", "php5", "php7", "phps", "phpt"], files: [], run: ["php"]),
    lang!("ply", "Ply", kept::PLY, include_str!("../queries/ply.scm"),
        aliases: ["ply3", "checks.ply"], ext: ["ply"], files: [], run: ["ply"]),
    lang!("powershell", "PowerShell", tree_sitter_powershell::LANGUAGE, tree_sitter_powershell::HIGHLIGHTS_QUERY,
        aliases: ["ps1", "pwsh", "posh"], ext: ["ps1", "psm1", "psd1"], files: [], run: ["pwsh", "powershell"]),
    lang!("properties", "Properties", tree_sitter_properties::LANGUAGE, joined(&[tree_sitter_properties::HIGHLIGHTS_QUERY, PROPERTIES_KEYS]),
        aliases: ["jproperties"], ext: ["properties"], files: [], run: []),
    lang!("proto", "Protocol Buffers", tree_sitter_proto::LANGUAGE, include_str!("../queries/proto.scm"),
        aliases: ["protobuf"], ext: ["proto"], files: [], run: []),
    lang!("python", "Python", tree_sitter_python::LANGUAGE, tree_sitter_python::HIGHLIGHTS_QUERY,
        aliases: ["py", "python3", "py3", "gyp"], ext: ["py", "pyi", "pyw", "gyp", "gypi", "bzl", "star", "bazel", "smk"], files: ["SConstruct", "SConscript", "BUILD", "WORKSPACE", "Snakefile", "Tiltfile", ".pythonstartup", ".pythonrc"], run: ["python", "python3", "python2", "pypy", "pypy3"]),
    lang!("r", "R", tree_sitter_r::LANGUAGE, tree_sitter_r::HIGHLIGHTS_QUERY,
        aliases: ["rscript"], ext: ["r"], files: [".Rprofile"], run: ["Rscript"]),
    lang!("requirements", "Requirements", tree_sitter_requirements::LANGUAGE, tree_sitter_requirements::HIGHLIGHTS_QUERY,
        aliases: ["pip-requirements"], ext: [], files: ["requirements.txt", "requirements.in", "constraints.txt", "requirements*.txt", "requirements*.in", "*requirements.txt", "constraints*.txt"], run: []),
    lang!("ruby", "Ruby", tree_sitter_ruby::LANGUAGE, tree_sitter_ruby::HIGHLIGHTS_QUERY,
        aliases: ["rb"], ext: ["rb", "rake", "gemspec", "ru", "rbw", "podspec", "thor", "jbuilder", "builder"],
        files: ["Gemfile", "Rakefile", "Podfile", "Vagrantfile", "Brewfile", "Guardfile", "Fastfile", "Appraisals", "Berksfile", "Capfile", "Dangerfile", "Thorfile", "Puppetfile", "Steepfile", ".irbrc", ".pryrc", ".simplecov"], run: ["ruby", "jruby", "rake"]),
    lang!("rust", "Rust", tree_sitter_rust::LANGUAGE, tree_sitter_rust::HIGHLIGHTS_QUERY,
        aliases: ["rs"], ext: ["rs"], files: [], run: ["rust-script"]),
    lang!("scala", "Scala", tree_sitter_scala::LANGUAGE, tree_sitter_scala::HIGHLIGHTS_QUERY,
        aliases: [], ext: ["scala", "sc", "sbt"], files: [], run: ["scala"]),
    lang!("scheme", "Scheme", tree_sitter_scheme::LANGUAGE, tree_sitter_scheme::HIGHLIGHTS_QUERY,
        aliases: ["scm"], ext: ["scm", "ss", "sld", "sls", "sps"], files: [], run: ["guile", "scheme"]),
    lang!("scss", "SCSS", tree_sitter_scss::language(), joined(&[tree_sitter_css::HIGHLIGHTS_QUERY, tree_sitter_scss::HIGHLIGHTS_QUERY]),
        aliases: [], ext: ["scss"], files: [], run: []),
    lang!("soql", "SOQL", tree_sitter_sfapex::soql::LANGUAGE, tree_sitter_sfapex::soql::HIGHLIGHTS_QUERY,
        aliases: [], ext: ["soql"], files: [], run: []),
    lang!("sql", "SQL", tree_sitter_sequel::LANGUAGE, tree_sitter_sequel::HIGHLIGHTS_QUERY,
        aliases: ["postgresql", "postgres", "mysql", "sqlite", "plsql"], ext: ["sql", "psql", "pgsql", "ddl", "dml"], files: [], run: []),
    lang!("svelte", "Svelte", tree_sitter_svelte_ng::LANGUAGE, joined(&[tree_sitter_html::HIGHLIGHTS_QUERY, tree_sitter_svelte_ng::HIGHLIGHTS_QUERY]),
        aliases: [], ext: ["svelte"], files: [], run: []),
    lang!("swift", "Swift", tree_sitter_swift::LANGUAGE, tree_sitter_swift::HIGHLIGHTS_QUERY,
        aliases: [], ext: ["swift"], files: [], run: ["swift"]),
    lang!("toml", "TOML", tree_sitter_toml_ng::LANGUAGE, joined(&[tree_sitter_toml_ng::HIGHLIGHTS_QUERY, TOML_KEYS]),
        aliases: [], ext: ["toml"], files: ["Cargo.lock", "Pipfile", "poetry.lock", "uv.lock", "pdm.lock", "Gopkg.lock"], run: []),
    lang!("tsx", "TSX", tree_sitter_typescript::LANGUAGE_TSX, joined(&[tree_sitter_javascript::HIGHLIGHT_QUERY, tree_sitter_javascript::JSX_HIGHLIGHT_QUERY, tree_sitter_typescript::HIGHLIGHTS_QUERY]),
        aliases: [], ext: ["tsx"], files: [], run: []),
    lang!("typescript", "TypeScript", tree_sitter_typescript::LANGUAGE_TYPESCRIPT, joined(&[tree_sitter_javascript::HIGHLIGHT_QUERY, tree_sitter_typescript::HIGHLIGHTS_QUERY]),
        aliases: ["ts"], ext: ["ts", "mts", "cts"], files: [], run: ["ts-node", "tsx"]),
    lang!("udev", "udev Rules", kept::UDEV, include_str!("../queries/udev.scm"),
        aliases: [], ext: ["rules"], files: [], run: []),
    lang!("vim", "Vim Script", tree_sitter_vim::language(), tree_sitter_vim::HIGHLIGHTS_QUERY,
        aliases: ["viml", "vimscript"], ext: ["vim"], files: [".vimrc", "_vimrc", ".gvimrc", "vimrc", ".exrc", ".ideavimrc"], run: []),
    lang!("wgsl", "WGSL", tree_sitter_wesl::LANGUAGE, tree_sitter_wesl::HIGHLIGHTS_QUERY,
        aliases: ["wesl"], ext: ["wgsl", "wesl"], files: [], run: []),
    lang!("xml", "XML", tree_sitter_xml::LANGUAGE_XML, joined(&[tree_sitter_xml::XML_HIGHLIGHT_QUERY, XML_KEYS]),
        aliases: ["svg", "plist", "xsl"],
        ext: [
            "xml", "xsd", "xsl", "xslt", "svg", "plist", "rss", "atom", "ui", "glade", "xaml", "axaml", "xib", "storyboard", "metainfo", "appdata", "kml", "gpx", "opml", "xliff", "xlf", "wsdl", "pom", "iml", "fxml", "qrc", "entitlements",
            "xcscheme", "xcworkspacedata",
            // .NET's projects and what stands beside them.
            "csproj", "vbproj", "fsproj", "vcxproj", "sqlproj", "wixproj", "shproj", "proj", "props", "targets", "slnx", "nuspec", "resx", "ruleset", "manifest", "vsixmanifest", "dotsettings", "runsettings", "pubxml", "natvis",
            "csproj.user", "vbproj.user", "fsproj.user", "vcxproj.user", "vcxproj.filters", "wxs", "wxi", "wxl",
            // Salesforce's Aura components.
            "cmp", "auradoc", "design", "evt", "intf"
        ],
        files: ["*.config"], run: []),
    lang!("yaml", "YAML", tree_sitter_yaml::LANGUAGE, joined(&[tree_sitter_yaml::HIGHLIGHTS_QUERY, YAML_KEYS]),
        aliases: ["yml"], ext: ["yaml", "yml", "cff", "sublime-syntax"], files: [".clang-format", ".clang-tidy", ".clangd", ".gemrc", ".yamllint", ".condarc", "CITATION.cff", "pubspec.lock", "Podfile.lock", "pixi.lock"], run: []),
    lang!("zig", "Zig", tree_sitter_zig::LANGUAGE, tree_sitter_zig::HIGHLIGHTS_QUERY,
        aliases: [], ext: ["zig", "zon"], files: [], run: []),
];

fn by_id(id: &str) -> Option<&'static Language> {
    LANGUAGES.iter().find(|l| l.id == id)
}

/// The language with this id, alias or extension (any case): what a
/// Markdown code block's fence names (` ```rust `, ` ```py `).
pub fn by_name(name: &str) -> Option<&'static Language> {
    let n = name.trim().to_ascii_lowercase();
    if n.is_empty() {
        return None;
    }
    LANGUAGES
        .iter()
        .find(|l| l.id == n || l.name.eq_ignore_ascii_case(&n))
        .or_else(|| LANGUAGES.iter().find(|l| l.aliases.contains(&n.as_str())))
        .or_else(|| LANGUAGES.iter().find(|l| l.extensions.contains(&n.as_str())))
}

/// The language of the file at `path` whose first line is `first`: by
/// its name (`Makefile`, `.gitignore`), its extension (the longest the
/// table has: `project.nuget.cache` is JSON by `nuget.cache`), a name
/// with more to it (`Dockerfile.dev`, `.env.local`), where it is
/// (`.git/config`), or what its first line says (`#!/usr/bin/env
/// python3`, `<?xml`). None: not code Olo colours.
pub fn detect(path: &Path, first: &str) -> Option<&'static Language> {
    let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
    if let Some(l) = LANGUAGES.iter().find(|l| l.file_names.contains(&name)) {
        return Some(l);
    }
    // Each dot's rest, the longest first (a dot file's whole name too:
    // `.gitignore`'s is `gitignore`).
    let lower = name.to_ascii_lowercase();
    for (dot, _) in lower.match_indices('.') {
        let ext = &lower[dot + 1..];
        // Both ASCII and binary Polygon File Format meshes start with
        // a line containing only “ply”.
        if ext == "ply" && first.split(['\r', '\n']).next().is_some_and(|line| line.trim_start_matches('\u{feff}').trim().eq_ignore_ascii_case("ply")) {
            return None;
        }
        if let Some(id) = shared(ext, path, first) {
            return by_id(id);
        }
        if let Some(l) = LANGUAGES.iter().find(|l| l.extensions.contains(&ext)) {
            return Some(l);
        }
    }
    if let Some(l) = LANGUAGES.iter().find(|l| l.file_names.iter().any(|p| like(p, name))) {
        return Some(l);
    }
    by_place(path).or_else(|| by_first_line(first))
}

/// Whether `name` is `pattern`, whose `*` stands for one character or
/// more (`Dockerfile.*` is `Dockerfile.dev`, not `Dockerfile.`).
fn like(pattern: &str, name: &str) -> bool {
    pattern.split_once('*').is_some_and(|(before, after)| name.len() > before.len() + after.len() && name.starts_with(before) && name.ends_with(after))
}

/// An extension two languages share: which one this file is, by its
/// first line or where it is.
fn shared(ext: &str, path: &Path, first: &str) -> Option<&'static str> {
    let first = first.trim_start_matches('\u{feff}').trim_start();
    Some(match ext {
        // Crumpet interfaces share .sig with detached signatures.
        "sig" if matches!(first.split_whitespace().next(), Some("fn" | "type" | "use" | "test")) || first.starts_with("//") => "crumpet",
        // MATLAB's begin with a comment or a definition; Objective-C's
        // with `#import`, `//`, `@interface`.
        "m" if first.starts_with('%') || first.starts_with("function") || first.starts_with("classdef") => "matlab",
        "m" => "objc",
        // A LaTeX class begins with a command or a comment; an Apex class
        // with its declaration.
        "cls" if first.starts_with('\\') || first.starts_with('%') => "latex",
        "cls" => "apex",
        // Perl's documentation begins with a `=` command; a Podman pod's
        // unit with a section or a comment, as any unit.
        "pod" if first.starts_with('[') || first.starts_with('#') || first.starts_with(';') => "ini",
        "pod" => "perl",
        // polkit's rules are JavaScript (in its `rules.d`); udev's are
        // udev's own.
        "rules" if first.starts_with("polkit.") || first.starts_with("//") || first.starts_with("/*") || path.components().any(|c| c.as_os_str().to_str().is_some_and(|s| s.contains("polkit"))) => {
            "javascript"
        }
        _ => return None,
    })
}

/// A file told by the folder it is in: Git's own (`.git/config`,
/// `.git/info/exclude`, `~/.config/git/ignore`), Cargo's.
fn by_place(path: &Path) -> Option<&'static Language> {
    let name = path.file_name()?.to_str()?;
    let folder = path.parent()?.file_name()?.to_str()?;
    by_id(match (folder, name) {
        (".git" | "git", "config") => "ini",
        ("git", "ignore") | ("info", "exclude") => "gitignore",
        ("git" | "info", "attributes") => "gitattributes",
        (".cargo", "config") => "toml",
        _ => return None,
    })
}

/// What a file's first line says it is: the interpreter its `#!` runs,
/// or a document's opening.
fn by_first_line(first: &str) -> Option<&'static Language> {
    if let Some(l) = shebang(first) {
        return Some(l);
    }
    let line = first.trim_start_matches('\u{feff}').trim_start();
    let starts = |with: &str| line.get(..with.len()).is_some_and(|s| s.eq_ignore_ascii_case(with));
    by_id(match () {
        _ if starts("<?xml") => "xml",
        _ if starts("<!doctype html") || starts("<html") => "html",
        _ if starts("<?php") => "php",
        _ if starts("diff --git ") || starts("--- a/") => "diff",
        _ if starts("%YAML") => "yaml",
        _ => return None,
    })
}

/// The language a `#!` line runs.
pub fn shebang(first: &str) -> Option<&'static Language> {
    let line = first.strip_prefix("#!")?.trim();
    let mut words = line.split_whitespace();
    let mut prog = words.next()?.rsplit('/').next()?;
    if prog == "env" {
        // (`env -S python3 -u`: the first word that isn't a flag.)
        prog = words.find(|w| !w.starts_with('-') && !w.contains('='))?;
    }
    // python3.12, ruby2.7: the name before the version.
    let base = prog.trim_end_matches(|c: char| c.is_ascii_digit() || c == '.');
    LANGUAGES.iter().find(|l| l.interpreters.contains(&prog) || (!base.is_empty() && l.interpreters.contains(&base)))
}

/// A change to the text, for a [`Highlighter`]: bytes `removed` became
/// `inserted`, with where they were in lines and bytes along them (as
/// tree-sitter keeps its tree's places).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Edit(InputEdit);

impl Edit {
    /// Bytes `removed` replaced by `inserted`; `start` and `end` are
    /// where `removed`'s ends were, as (line, byte in that line).
    pub fn new(removed: Range<usize>, inserted: &str, start: (usize, usize), end: (usize, usize)) -> Edit {
        let lines = inserted.bytes().filter(|&b| b == b'\n').count();
        let new_end = match inserted.rfind('\n') {
            Some(i) => (start.0 + lines, inserted.len() - i - 1),
            None => (start.0, start.1 + inserted.len()),
        };
        let pt = |(row, column): (usize, usize)| Point { row, column };
        Edit(InputEdit {
            start_byte: removed.start,
            old_end_byte: removed.end,
            new_end_byte: removed.start + inserted.len(),
            start_position: pt(start),
            old_end_position: pt(end),
            new_end_position: pt(new_end),
        })
    }

    /// The same, finding the lines in `old` (the text before): for a
    /// text that doesn't keep where its lines start.
    pub fn in_text(old: &str, removed: Range<usize>, inserted: &str) -> Edit {
        let place = |at: usize| {
            let before = &old.as_bytes()[..at];
            let line = before.iter().filter(|&&b| b == b'\n').count();
            let col = at - before.iter().rposition(|&b| b == b'\n').map_or(0, |i| i + 1);
            (line, col)
        };
        Edit::new(removed.clone(), inserted, place(removed.start), place(removed.end))
    }

    /// Where the change starts and the end of what it put in.
    pub fn inserted(&self) -> Range<usize> {
        self.0.start_byte..self.0.new_end_byte
    }

    /// The bytes it took away (of the text before it).
    pub fn removed(&self) -> Range<usize> {
        self.0.start_byte..self.0.old_end_byte
    }
}

/// What a parse changed ([`Highlighter::done`]).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Changed {
    /// Nothing that shows.
    Nothing,
    /// The classes of these bytes may be different.
    Ranges(Vec<Range<usize>>),
    /// Any of it may be.
    All,
}

/// One text's syntax, kept up to date as it's edited.
pub struct Highlighter {
    lang: &'static Language,
    tree: Option<Tree>,
    /// None while a job has it.
    parser: Option<Parser>,
    /// The edits since the text the job out was given (for its tree, when
    /// it's back).
    since: Vec<InputEdit>,
    /// The text changed since the last parse began (or none has).
    stale: bool,
    /// Counts resets: a job of a text replaced since is thrown away.
    epoch: u64,
    cursor: QueryCursor,
    /// Captures found for a stretch (where, its node's length, its rule's
    /// priority and place, its class), and each byte's class, while
    /// colouring (kept to save allocating).
    found: Vec<(usize, usize, usize, u32, u32, Class)>,
    marks: Vec<u8>,
}

/// A parse to run on a worker ([`Highlighter::job`]).
pub struct Job {
    lang: &'static Language,
    parser: Parser,
    old: Option<Tree>,
    text: String,
    epoch: u64,
}

/// A parse done ([`Job::run`]), for [`Highlighter::done`].
pub struct Parsed {
    parser: Parser,
    tree: Option<Tree>,
    /// Where it differs from the tree before (None: there was none).
    changed: Option<Vec<Range<usize>>>,
    epoch: u64,
}

impl Job {
    /// Parses the text (the slow part, a second for 100,000 lines: run it
    /// on a worker). The first job for a language makes it ready too.
    pub fn run(self) -> Parsed {
        self.parse(None).0
    }

    /// The same, given up when `stop` is set meanwhile (a preview closed
    /// while its file was read): None then, and the highlighter the job
    /// came from parses no more.
    pub fn run_unless(self, stop: &AtomicBool) -> Option<Parsed> {
        let (parsed, stopped) = self.parse(Some(stop));
        (!stopped).then_some(parsed)
    }

    fn parse(mut self, stop: Option<&AtomicBool>) -> (Parsed, bool) {
        let none = |parser| Parsed { parser, tree: None, changed: None, epoch: self.epoch };
        let Some(ready) = self.lang.ready() else { return (none(self.parser), false) };
        if self.parser.language().is_none() && self.parser.set_language(&ready.grammar).is_err() {
            return (none(self.parser), false);
        }
        let mut stopped = false;
        let tree = match stop {
            None => self.parser.parse(&self.text, self.old.as_ref()),
            Some(stop) => {
                let bytes = self.text.as_bytes();
                let mut read = |at: usize, _: Point| &bytes[at.min(bytes.len())..];
                let mut going = |_: &ParseState| {
                    if stop.load(Ordering::Relaxed) {
                        stopped = true;
                        ControlFlow::Break(())
                    } else {
                        ControlFlow::Continue(())
                    }
                };
                self.parser.parse_with_options(&mut read, self.old.as_ref(), Some(ParseOptions::new().progress_callback(&mut going)))
            }
        };
        let changed = match (&self.old, &tree) {
            (Some(old), Some(new)) => Some(old.changed_ranges(new).map(|r| r.start_byte..r.end_byte).collect()),
            _ => None,
        };
        (Parsed { parser: self.parser, tree, changed, epoch: self.epoch }, stopped)
    }

    /// How many bytes it parses.
    pub fn len(&self) -> usize {
        self.text.len()
    }

    pub fn is_empty(&self) -> bool {
        self.text.is_empty()
    }
}

/// A line's coloured stretches: bytes from its start, and their class.
pub type Stretches = Vec<(Range<usize>, Class)>;

/// Each line's coloured stretches (bytes from the line's start, the
/// lines `text.split('\n')`'s), for a text shown whole and never edited:
/// a preview, a snippet. Parsed here, so on a worker (a second for
/// 100,000 lines; a language's first use compiles its query, up to half
/// a second). `most` lines are coloured, the rest left plain. None: `stop`
/// was set meanwhile, or the language can't be read.
pub fn colour(lang: &'static Language, text: &str, most: usize, stop: &AtomicBool) -> Option<Vec<Stretches>> {
    let mut h = Highlighter::new(lang);
    let parsed = h.job(text)?.run_unless(stop)?;
    h.done(parsed);
    if !h.has_tree() {
        return None;
    }
    let mut lines = Vec::new();
    let mut found = Vec::new();
    let mut at = 0;
    for line in text.split('\n').take(most) {
        if stop.load(Ordering::Relaxed) {
            return None;
        }
        h.classes(text, at..at + line.len(), &mut found);
        lines.push(found.clone());
        at += line.len() + 1;
    }
    Some(lines)
}

/// Whether a node of this kind is a number (`integer_literal`).
fn is_number(kind: &str) -> bool {
    ["integer", "float", "number", "decimal", "hex", "octal", "binary"].iter().any(|k| kind.contains(k))
}

/// Not a class: plain (`Highlighter::marks`).
const UNMARKED: u8 = u8::MAX;

fn class_index(c: Class) -> u8 {
    CLASSES.iter().position(|k| *k == c).unwrap_or(0) as u8
}

const CLASSES: [Class; 12] =
    [Class::Plain, Class::Comment, Class::String, Class::Keyword, Class::Number, Class::Type, Class::Function, Class::Constant, Class::Tag, Class::Attribute, Class::Heading, Class::Link];

impl Highlighter {
    /// For a text in `lang` (nothing coloured until its first job is done).
    pub fn new(lang: &'static Language) -> Highlighter {
        Highlighter { lang, tree: None, parser: Some(Parser::new()), since: Vec::new(), stale: true, epoch: 0, cursor: QueryCursor::new(), found: Vec::new(), marks: Vec::new() }
    }

    pub fn language(&self) -> &'static Language {
        self.lang
    }

    /// Whether it has a tree to colour from.
    pub fn has_tree(&self) -> bool {
        self.tree.is_some()
    }

    /// The text was changed by `edit`.
    pub fn edit(&mut self, edit: &Edit) {
        if let Some(t) = &mut self.tree {
            t.edit(&edit.0);
        }
        if self.parser.is_none() {
            self.since.push(edit.0);
        }
        self.stale = true;
    }

    /// The text was replaced, all of it: parsed again from nothing.
    pub fn reset(&mut self) {
        self.tree = None;
        self.since.clear();
        self.stale = true;
        self.epoch += 1;
    }

    /// A parse of `text` to run on a worker, if the text changed since
    /// the last one began and no other is out.
    pub fn job(&mut self, text: &str) -> Option<Job> {
        if !self.stale {
            return None;
        }
        let parser = self.parser.take()?;
        self.stale = false;
        self.since.clear();
        Some(Job { lang: self.lang, parser, old: self.tree.clone(), text: text.to_owned(), epoch: self.epoch })
    }

    /// A job came back: its tree is the one coloured from now. What it
    /// changed; if the text changed meanwhile, another job is wanted
    /// ([`job`](Self::job) gives it).
    pub fn done(&mut self, parsed: Parsed) -> Changed {
        self.parser = Some(parsed.parser);
        let Some(mut tree) = parsed.tree else { return Changed::Nothing };
        // Of a text since replaced: no use.
        if parsed.epoch != self.epoch {
            return Changed::Nothing;
        }
        if !self.since.is_empty() {
            for e in self.since.drain(..) {
                tree.edit(&e);
            }
            self.tree = Some(tree);
            return Changed::All;
        }
        let first = self.tree.is_none();
        self.tree = Some(tree);
        match parsed.changed {
            _ if first => Changed::All,
            Some(r) if r.is_empty() => Changed::Nothing,
            Some(r) => Changed::Ranges(r),
            None => Changed::All,
        }
    }

    /// The classes of bytes `range` of `text` (a line, say: what's asked
    /// for is all that's looked at), as stretches from `range`'s start;
    /// what isn't in one is plain. Nothing until the first job is done.
    pub fn classes(&mut self, text: &str, range: Range<usize>, out: &mut Vec<(Range<usize>, Class)>) {
        out.clear();
        let (Some(tree), Some(ready)) = (&self.tree, self.lang.ready.get().and_then(Option::as_ref)) else { return };
        let range = range.start.min(text.len())..range.end.min(text.len());
        if range.is_empty() {
            return;
        }
        self.found.clear();
        self.cursor.set_byte_range(range.clone());
        let mut caps = self.cursor.captures(&ready.query, tree.root_node(), text.as_bytes());
        while let Some((m, i)) = caps.next() {
            let c = m.captures()[*i];
            let Some(mut class) = ready.classes.get(c.index as usize).copied().flatten() else { continue };
            let rule = &ready.rules[m.pattern_index];
            if !rule.tests.iter().all(|t| t.holds(m, text)) {
                continue;
            }
            // (Some grammars' queries call numbers constants: Rust's.)
            if class == Class::Constant && is_number(c.node.kind()) {
                class = Class::Number;
            }
            let r = c.node.byte_range();
            let (a, b) = (r.start.max(range.start), r.end.min(range.end));
            if a >= b {
                continue;
            }
            // Among the rules for one node, which is the later.
            let order = if self.lang.first_wins { u32::MAX - m.pattern_index as u32 } else { m.pattern_index as u32 };
            self.found.push((a - range.start, b - range.start, r.len(), rule.priority, order, class));
        }
        if self.found.is_empty() {
            return;
        }
        // What paints last shows: the higher priority over the lower,
        // what's inside over what it's in, and for one node the later
        // rule over the earlier (the earlier, in a query written so).
        self.found.sort_unstable_by(|x, y| x.3.cmp(&y.3).then(y.2.cmp(&x.2)).then(x.4.cmp(&y.4)));
        self.marks.clear();
        self.marks.resize(range.len(), UNMARKED);
        for &(a, b, _, _, _, class) in &self.found {
            self.marks[a..b].fill(class_index(class));
        }
        let mut k = 0;
        while k < self.marks.len() {
            let m = self.marks[k];
            let mut j = k + 1;
            while j < self.marks.len() && self.marks[j] == m {
                j += 1;
            }
            if m != UNMARKED && CLASSES[m as usize] != Class::Plain {
                out.push((k..j, CLASSES[m as usize]));
            }
            k = j;
        }
    }
}

#[cfg(test)]
mod crumpet_tests;

#[cfg(test)]
mod tests {
    use super::*;
    mod ply;

    /// Parses `text` as `lang` at once (as a worker would).
    fn parsed(lang: &'static Language, text: &str) -> Highlighter {
        let mut h = Highlighter::new(lang);
        let job = h.job(text).unwrap();
        assert_eq!(h.done(job.run()), Changed::All, "{}", lang.id);
        h
    }

    fn classes(h: &mut Highlighter, text: &str) -> Vec<(String, Class)> {
        let mut out = Vec::new();
        let mut all = Vec::new();
        let mut at = 0;
        for line in text.split_inclusive('\n') {
            h.classes(text, at..at + line.len(), &mut out);
            all.extend(out.iter().map(|(r, c)| (line[r.clone()].to_owned(), *c)));
            at += line.len();
        }
        all
    }

    /// Every language's grammar loads and its query compiles against it
    /// (a query naming a node its grammar lacks colours nothing at all),
    /// and the table is one a file can be found in: ids in order and once
    /// each, no extension two languages claim but those told apart by
    /// what's in the file.
    #[test]
    fn every_language_parses_and_colours() {
        for l in &LANGUAGES {
            let ready = l.ready().unwrap_or_else(|| panic!("{}: its query doesn't compile: {:?}", l.id, Query::new(&(l.grammar)(), &(l.query)()).err()));
            assert!(ready.query.pattern_count() > 0, "{}", l.id);
            assert!(ready.classes.iter().any(|c| c.is_some_and(|c| c != Class::Plain)), "{}: nothing coloured", l.id);
            let mut p = Parser::new();
            p.set_language(&ready.grammar).unwrap_or_else(|e| panic!("{}: {e}", l.id));
        }
        let ids: Vec<_> = LANGUAGES.iter().map(|l| l.id).collect();
        let mut sorted = ids.clone();
        sorted.sort();
        sorted.dedup();
        assert_eq!(ids, sorted, "kept in order, once each");
        let mut claimed = std::collections::HashMap::new();
        for l in &LANGUAGES {
            for e in l.extensions {
                if let Some(other) = claimed.insert(*e, l.id) {
                    assert!(matches!(*e, "m" | "cls" | "pod"), ".{e} is {other}'s and {}'s", l.id);
                }
            }
        }
    }

    /// A language's id, a sample of it, and what must be coloured in it.
    type Sample = (&'static str, &'static str, &'static [(&'static str, Class)]);

    const SAMPLES: &[Sample] = {
        use Class::*;
        &[
            (
                "alloy",
                r#"// retry
fn render<T>(delay: int[1..20]) -> str {
  guard delay >= 5ms else return `// pending`
  "${format("ok", {enabled: true})}"
}
"#,
                &[
                    ("// retry", Comment),
                    ("fn", Keyword),
                    ("render", Function),
                    ("int", Type),
                    ("1", Number),
                    ("20", Number),
                    ("guard", Keyword),
                    ("5ms", Number),
                    ("`// pending`", String),
                    ("format", Function),
                    ("\"ok\"", String),
                    ("true", Constant),
                ],
            ),
            ("apex", "public class A {\n  // c\n  public void run() { String s = 'x'; }\n}\n", &[("class", Keyword), ("// c", Comment), ("'x'", String), ("run", Function)]),
            ("asm", "main:\n    mov rax, 42 ; c\n", &[("mov", Function), ("42", Number)]),
            ("bash", "echo \"hi\" # c\nif true; then :; fi\n", &[("if", Keyword), ("\"hi\"", String), ("echo", Function)]),
            ("batch", "@echo off\nREM c\nset X=1\necho %ERRORLEVEL% %X%\n", &[("REM c", Comment), ("set", Keyword), ("echo", Function), ("%ERRORLEVEL%", Constant)]),
            ("c", "#include <stdio.h>\nint main(void) { return 0; } // c\n", &[("return", Keyword), ("main", Function), ("// c", Comment), ("0", Number)]),
            ("clojure", "; c\n(defn f [x] (str \"a\" x))\n", &[("; c\n", Comment), ("\"a\"", String)]),
            ("cmake", "# c\nproject(olo)\nset(X \"y\")\n", &[("# c", Comment), ("\"y\"", String)]),
            ("cpp", "class A { public: int x; };\nint f() { return 1; } // c\n", &[("class", Keyword), ("f", Function), ("// c", Comment)]),
            ("crumpet", "// minutes\nfn hours(m: int) -> int => m / 60\n", &[("// minutes", Comment), ("fn", Keyword), ("hours", Function), ("int", Type), ("60", Number)]),
            ("csharp", "class A { void F() { return; } } // c\n", &[("class", Keyword), ("F", Function), ("// c", Comment)]),
            ("css", "/* c */\na.b { color: red; width: 2px; }\n", &[("/* c */", Comment), ("a", Tag), ("2", Number)]),
            ("dart", "// c\nvoid main() { var s = 'x'; }\n", &[("// c", Comment), ("'x'", String)]),
            ("devicetree", "/dts-v1/;\n/ {\n  // c\n  compatible = \"olo\";\n  reg = <0x10>;\n};\n", &[("// c", Comment), ("/dts-v1/", Keyword), ("\"olo\"", String), ("0x10", Number)]),
            ("diff", "--- a/x\n+++ b/x\n@@ -1 +1 @@\n-old\n+new\n", &[("+new", String)]),
            ("dockerfile", "# c\nFROM alpine\nRUN echo hi\n", &[("FROM", Keyword), ("# c", Comment)]),
            (
                "dotenv",
                "# c\nexport A=1\nB=\"x ${A}\" # d\nC=#fff\n",
                &[("# c", Comment), ("export ", Keyword), ("A", Attribute), ("B", Attribute), ("${A}", Constant), ("# d", Comment), ("#fff", String)],
            ),
            (
                "ebnf",
                "(* grammar (* nested *) *)\nRule = Name { '|' Name } [ \";\" ] ;\n",
                &[("(* grammar (* nested *) *)", Comment), ("Rule", Function), ("=", Keyword), ("Name", Type), ("'|'", String), ("\";\"", String)],
            ),
            ("elisp", "; c\n(defun f (x) \"doc\" (message \"hi\"))\n", &[("; c", Comment), ("\"hi\"", String), ("defun", Keyword), ("f", Function), ("\"doc\"", Comment)]),
            ("elixir", "# c\ndefmodule A do\n  def f(x), do: \"s\"\nend\n", &[("# c", Comment), ("\"s\"", String), ("def", Keyword)]),
            ("erb", "<p><%= @name %></p><%# c %>\n", &[("<%=", Keyword), ("%>", Keyword)]),
            ("erlang", "% c\n-module(a).\nf() -> \"s\".\n", &[("% c", Comment), ("\"s\"", String)]),
            ("fish", "# c\nfunction f\n  echo \"hi\"\nend\n", &[("# c", Comment), ("\"hi\"", String), ("function", Keyword)]),
            ("fsharp", "// c\nmodule M\nlet add x y = x + y\nlet s = \"hi\"\n", &[("// c", Comment), ("let", Keyword), ("\"hi\"", String), ("add", Function)]),
            ("fsharp-signature", "// c\nmodule M\nval add: int -> int -> int\n", &[("// c", Comment), ("val", Keyword), ("module", Keyword)]),
            (
                "gherkin",
                "# c\n@smoke @wip\nFeature: Login\n  Free words here.\n  Scenario Outline: Signing in as <who>\n    Given a \"user\" with 2 items\n    When <who> signs in\n      \"\"\"\n      Given not a step\n      \"\"\"\n    Examples:\n      | who |\n",
                &[
                    ("# c", Comment),
                    ("@smoke", Attribute),
                    ("Feature:", Keyword),
                    ("Login", Heading),
                    ("Scenario Outline:", Keyword),
                    ("Given ", Keyword),
                    ("\"user\"", String),
                    ("2", Number),
                    ("<who>", Constant),
                    ("      Given not a step\n", String),
                    ("Examples:", Keyword),
                ],
            ),
            (
                "gitattributes",
                "# c\n* text=auto\n*.png binary -diff\n[attr]bin -text\n",
                &[("# c", Comment), ("text", Attribute), ("auto", String), ("binary", Attribute), ("-", Keyword), ("[attr]", Keyword)],
            ),
            ("gitignore", "# c\n/target/\n*.log\n!keep.log\nfoo#bar\n", &[("# c", Comment), ("*", Constant), ("!", Keyword)]),
            ("glsl", "// c\nuniform vec3 tint;\nvoid main() { float x = 1.0; }\n", &[("// c", Comment), ("main", Function), ("uniform", Keyword), ("vec3", Type), ("1.0", Number)]),
            ("go", "package main\n// c\nfunc main() { fmt.Println(\"x\") }\n", &[("func", Keyword), ("main", Function), ("\"x\"", String), ("// c", Comment)]),
            ("gomod", "module example.com/a\n\ngo 1.22\n\nrequire example.com/b v1.2.3 // indirect\n", &[("module", Keyword), ("// indirect", Comment)]),
            (
                "graphql",
                "# c\ntype User { id: ID! }\nquery Me($n: Int = 1) { me(first: $n) @live { id } }\n",
                &[("# c", Comment), ("type", Keyword), ("User", Type), ("query", Keyword), ("Me", Function), ("$n", Constant), ("1", Number), ("first", Attribute)],
            ),
            (
                "groovy",
                "// c\ndef greet(String name) { println \"hi\" }\nplugins { id 'java' }\n",
                &[("// c", Comment), ("def", Keyword), ("greet", Function), ("\"hi\"", String), ("'java'", String), ("println", Function)],
            ),
            ("haskell", "-- c\nmain :: IO ()\nmain = putStrLn \"hi\"\n", &[("-- c", Comment), ("\"hi\"", String), ("main", Function), ("putStrLn", Function), ("IO", Type)]),
            (
                "hcl",
                "# c\nresource \"aws_instance\" \"web\" {\n  count = 2\n  name  = upper(\"a-${var.env}\")\n}\n",
                &[("# c", Comment), ("resource", Keyword), ("count", Attribute), ("2", Number), ("upper", Function)],
            ),
            ("html", "<!-- c -->\n<p class=\"a\">x</p>\n", &[("p", Tag), ("class", Attribute), ("<!-- c -->", Comment)]),
            ("ini", "; c\n[Unit]\nDescription=Olo\n", &[("; c\n", Comment), ("Unit", Heading), ("Description", Attribute)]),
            ("java", "class A { void f() { return; } } // c\n", &[("class", Keyword), ("f", Function), ("// c", Comment)]),
            ("javascript", "const a = 1; // c\nfunction g() { return 'x'; }\n", &[("const", Keyword), ("g", Function), ("'x'", String), ("// c", Comment)]),
            ("jinja", "<p>{{ user.name }}</p>{% if x %}y{% endif %}{# c #}\n", &[("{# c #}", Comment), ("if", Keyword)]),
            ("json", "{\"a\": 1, \"b\": \"c\"}\n", &[("1", Number), ("\"a\"", Attribute), ("\"c\"", String)]),
            ("julia", "# c\nfunction f(x)\n  return \"s\"\nend\n", &[("# c", Comment), ("function", Keyword), ("\"s\"", String), ("f", Function)]),
            ("just", "# c\nversion := \"1\"\nbuild target=\"x\": check\n    cargo build\n", &[("# c", Comment), ("build", Function), ("\"1\"", String), ("check", Function)]),
            ("kotlin", "fun main() { val x = \"s\" } // c\n", &[("fun", Keyword), ("\"s\"", String), ("main", Function), ("// c", Comment)]),
            (
                "latex",
                "% c\n\\documentclass{article}\n\\section{Intro}\n\\begin{itemize}\\item \\emph{x}\\end{itemize}\n",
                &[("% c", Comment), ("\\section", Keyword), ("Intro", Heading), ("\\emph", Function), ("itemize", Type)],
            ),
            ("lua", "local x = 1 -- c\nfunction f() return \"s\" end\n", &[("local", Keyword), ("-- c", Comment), ("f", Function), ("\"s\"", String)]),
            ("make", "# c\nall:\n\techo hi\n", &[("# c", Comment)]),
            ("matlab", "% c\nfunction y = f(x)\n  y = 'a';\nend\n", &[("% c", Comment), ("function", Keyword), ("f", Function), ("a", String)]),
            ("nginx", "# c\nserver {\n  listen 80;\n}\n", &[("# c", Comment), ("80", Number)]),
            ("nix", "# c\n{ pkgs }: { x = \"s\"; y = map f [ 1 ]; }\n", &[("# c", Comment), ("\"s\"", String), ("1", Number), ("map", Function)]),
            ("objc", "// c\n#import <Foundation/Foundation.h>\nint main(void) { return 0; }\n", &[("// c", Comment), ("return", Keyword), ("main", Function)]),
            ("ocaml", "(* c *)\nlet f x = \"s\"\n", &[("(* c *)", Comment), ("let", Keyword), ("\"s\"", String)]),
            ("ocaml-interface", "(* c *)\nval f : int -> int\n", &[("(* c *)", Comment), ("val", Keyword)]),
            ("otalk", "app Clock { on open { tick() } view { Text(\"Noon\") } }", &[("app", Keyword), ("Clock", Type), ("on", Keyword), ("open", Function), ("tick", Function), ("\"Noon\"", String)]),
            ("pascal", "program P;\n// c\nprocedure Hello;\nbegin\n  WriteLn('hi');\nend;\nbegin\n  Hello;\nend.\n", &[("// c", Comment), ("begin", Keyword), ("'hi'", String), ("Hello", Function)]),
            ("perl", "# c\nsub hello { my $x = \"s\"; return 1; }\n", &[("# c", Comment), ("sub", Keyword), ("\"s\"", String), ("hello", Function)]),
            ("php", "<?php // c\nfunction f() { echo 'x'; } ?>\n", &[("function", Keyword), ("'x'", String), ("f", Function), ("// c", Comment)]),
            (
                "ply",
                "/// Count presses\napp Tally { state total = 0\n action add() { total += 1 }\n view { Button(\"{total}\", press: () => add()) } }\ncheck tally.up \"Count one\" { expect true }\n",
                &[
                    ("/// Count presses", Comment),
                    ("app", Keyword),
                    ("Tally", Type),
                    ("state", Keyword),
                    ("0", Number),
                    ("action", Keyword),
                    ("add", Function),
                    ("press", Attribute),
                    ("check", Keyword),
                    ("expect", Keyword),
                    ("true", Constant),
                ],
            ),
            ("powershell", "# c\nfunction F { Write-Host \"hi\" }\n", &[("# c", Comment), ("\"hi\"", String), ("function", Keyword)]),
            ("properties", "# c\napp.name = Olo\n", &[("# c", Comment), ("app", Attribute), ("name", Attribute), ("Olo", String)]),
            ("proto", "// c\nsyntax = \"proto3\";\noption java_package = \"x\";\nmessage M { string name = 1; }\n", &[("// c", Comment), ("\"x\"", String), ("message", Keyword), ("M", Type)]),
            ("python", "def f(x):\n    return 'a'  # c\n", &[("def", Keyword), ("'a'", String), ("f", Function), ("# c", Comment)]),
            ("r", "# c\nf <- function(x) { \"s\" }\n", &[("# c", Comment), ("\"s\"", String), ("function", Keyword)]),
            ("requirements", "# c\nrequests==2.31.0\n", &[("# c", Comment)]),
            ("ruby", "# c\ndef f\n  puts 'x'\nend\n", &[("def", Keyword), ("'x'", String), ("f", Function), ("# c", Comment)]),
            ("rust", "// hi\nfn main() {\n    let x = \"s\"; 42\n}\n", &[("fn", Keyword), ("main", Function), ("\"s\"", String), ("42", Number), ("// hi", Comment)]),
            ("scala", "// c\nobject A { def f(x: Int) = \"s\" }\n", &[("// c", Comment), ("def", Keyword), ("\"s\"", String), ("f", Function)]),
            ("scheme", "; c\n(define (f x) \"s\")\n", &[("; c", Comment), ("\"s\"", String), ("define", Keyword)]),
            ("scss", "// c\n$w: 2px;\n@mixin m { color: red; }\np.a { @include m; width: 2px; }\n", &[("// c", Comment), ("@mixin", Keyword), ("m", Function), ("p", Tag), ("2", Number)]),
            ("soql", "SELECT Id FROM Account WHERE Name = 'x'\n", &[("SELECT", Keyword), ("'x'", String)]),
            ("sql", "-- c\nSELECT a FROM t WHERE b = 1;\n", &[("SELECT", Keyword), ("-- c", Comment)]),
            ("svelte", "<!-- c -->\n<p class=\"a\">{#if x}y{/if}</p>\n", &[("p", Tag), ("<!-- c -->", Comment), ("if", Keyword)]),
            ("swift", "// c\nfunc f() -> Int { return 1 }\n", &[("func", Keyword), ("f", Function), ("// c", Comment)]),
            ("toml", "# c\n[package]\nname = \"b\"\n", &[("# c", Comment), ("package", Heading), ("name", Attribute), ("\"b\"", String)]),
            ("tsx", "const a = <p className=\"x\">y</p>; // c\nfunction g(): number { return 1; }\n", &[("const", Keyword), ("g", Function), ("number", Type), ("// c", Comment)]),
            ("typescript", "let a: number = 1; // c\ninterface I {}\nfunction g() {}\n", &[("interface", Keyword), ("g", Function), ("number", Type), ("// c", Comment)]),
            (
                "udev",
                "# c\nACTION==\"add\", ATTR{idVendor}==\"05ac\", RUN+=\"/bin/x %k\"\n",
                &[("# c", Comment), ("ACTION", Attribute), ("==", Keyword), ("\"add\"", String), ("{idVendor}", Type), ("%k", Constant)],
            ),
            ("vim", "\" c\nfunction! F()\n  let x = 'a'\nendfunction\n", &[("\" c", Comment), ("'a'", String), ("let", Keyword)]),
            ("wgsl", "// c\n@vertex\nfn main() -> f32 { let x = 1.0; return x; }\n", &[("// c", Comment), ("fn", Keyword), ("main", Function), ("1.0", Number)]),
            ("xml", "<!-- c -->\n<a b=\"c\"/>\n", &[("a", Tag), ("b", Attribute), ("c", String), ("<!-- c -->", Comment)]),
            ("yaml", "# c\na: 'b'\nn: 1\n", &[("# c", Comment), ("'b'", String), ("a", Attribute), ("1", Number)]),
            ("zig", "// c\nconst Point = struct { x: u8 };\nfn add(a: u8) u8 { return a; }\n", &[("// c", Comment), ("fn", Keyword), ("add", Function), ("Point", Type)]),
        ]
    };

    /// A sample of each language, and what must be coloured in it: its
    /// comments, strings and keywords, and the names of its functions
    /// (which a query's rule for any name takes the colour from, where
    /// the wrong one of two rules wins).
    #[test]
    fn samples_colour_in_each_language() {
        let mut wrong = Vec::new();
        for l in &LANGUAGES {
            if !SAMPLES.iter().any(|(id, ..)| *id == l.id) {
                wrong.push(format!("{}: no sample", l.id));
            }
        }
        for (id, text, wanted) in SAMPLES {
            let lang = by_name(id).unwrap_or_else(|| panic!("{id}: not a language"));
            let mut h = parsed(lang, text);
            let got = classes(&mut h, text);
            for (token, class) in *wanted {
                if !got.iter().any(|(t, c)| t == token && c == class) {
                    wrong.push(format!("{id}: {token:?} isn't {class:?} in {got:?}"));
                }
            }
            // The grammars of Olo's own read their samples whole.
            if matches!(*id, "alloy" | "crumpet" | "dotenv" | "ebnf" | "gherkin" | "gitattributes" | "gitignore" | "otalk" | "ply" | "udev") {
                let tree = h.tree.as_ref().unwrap();
                if tree.root_node().has_error() {
                    wrong.push(format!("{id}: its sample isn't read whole: {}", tree.root_node().to_sexp()));
                }
            }
        }
        assert!(wrong.is_empty(), "{}", wrong.join("\n"));
    }

    /// A rule's own condition is kept (Zig's query colours a name as a
    /// type where a Lua pattern says it is capitalised: unread, every
    /// name would be one), and in a query written for the first rule to
    /// win, it does (Go's: a call's name is a function, not any name).
    #[test]
    fn a_rules_condition_and_order_are_kept() {
        let text = "const Point = struct { x: u8 };\nconst origin = 1;\n";
        let mut h = parsed(by_name("zig").unwrap(), text);
        let got = classes(&mut h, text);
        assert!(got.contains(&("Point".into(), Class::Type)), "{got:?}");
        assert!(!got.iter().any(|(t, c)| t == "origin" && *c == Class::Type), "{got:?}");
        let text = "package main\nfunc main() { run(x) }\n";
        let mut h = parsed(by_name("go").unwrap(), text);
        let got = classes(&mut h, text);
        assert!(got.contains(&("run".into(), Class::Function)), "{got:?}");
        assert!(!got.iter().any(|(t, _)| t == "x"), "{got:?}");
    }

    #[test]
    fn edits_keep_colours_on_their_characters() {
        let lang = by_name("rust").unwrap();
        let mut text = String::from("fn a() {}\nfn b() {}\n");
        let mut h = parsed(lang, &text);
        // Typed at the top, not parsed yet: "fn b" still a keyword where it moved.
        let e = Edit::in_text(&text, 0..0, "// x\n");
        text.insert_str(0, "// x\n");
        h.edit(&e);
        let got = classes(&mut h, &text);
        assert!(got.iter().filter(|(t, c)| t == "fn" && *c == Class::Keyword).count() == 2, "{got:?}");
        // Parsed: the comment too.
        let job = h.job(&text).unwrap();
        let changed = h.done(job.run());
        assert!(matches!(changed, Changed::Ranges(_) | Changed::Nothing), "{changed:?}");
        let got = classes(&mut h, &text);
        assert!(got.iter().any(|(t, c)| t.starts_with("// x") && *c == Class::Comment), "{got:?}");
        // An edit while a job is out: its tree takes the edit when back.
        let job = {
            let e = Edit::in_text(&text, text.len()..text.len(), "/* open");
            text.push_str("/* open");
            h.edit(&e);
            h.job(&text).unwrap()
        };
        let e = Edit::in_text(&text, text.len()..text.len(), " */");
        text.push_str(" */");
        h.edit(&e);
        assert!(h.job(&text).is_none(), "one at a time");
        assert_eq!(h.done(job.run()), Changed::All);
        let job = h.job(&text).expect("the text changed meanwhile");
        h.done(job.run());
        let got = classes(&mut h, &text);
        assert!(got.iter().any(|(t, c)| t == "/* open */" && *c == Class::Comment), "{got:?}");
    }

    /// A text coloured in one call: a line's stretches from its own
    /// start, only as many lines as asked, nothing once told to stop.
    #[test]
    fn a_text_is_coloured_in_one_call() {
        let lang = by_name("python").unwrap();
        let text = "x = 1\ndef f():\n    return 'a'\n";
        let go = AtomicBool::new(false);
        let lines = colour(lang, text, 2, &go).unwrap();
        assert_eq!(lines.len(), 2);
        assert_eq!(lines[1].first(), Some(&(0..3, Class::Keyword)), "{lines:?}");
        assert!(lines[1].contains(&(4..5, Class::Function)), "{lines:?}");
        assert!(colour(lang, text, 10, &AtomicBool::new(true)).is_none());
    }

    #[test]
    fn files_found_by_name_extension_place_or_first_line() {
        let d = |p: &str, first: &str| detect(Path::new(p), first).map(|l| l.id);
        assert_eq!(d("src/main.rs", ""), Some("rust"));
        assert_eq!(d("api.sig", "fn minutes(hour: int) -> int"), Some("crumpet"));
        assert_eq!(d("api.sig", "\u{feff}  // Interface"), Some("crumpet"));
        assert_eq!(d("package.sig", "-----BEGIN PGP SIGNATURE-----"), None);
        assert_eq!(d("package.sig", ""), None);
        assert_eq!(d("run", "#!/usr/bin/env -S crumpet run"), Some("crumpet"));
        assert_eq!(d("a/Makefile", ""), Some("make"));
        assert_eq!(d("Dockerfile.dev", ""), Some("dockerfile"));
        assert_eq!(d("x.HPP", ""), Some("cpp"));
        assert_eq!(d("CMakeLists.txt", ""), Some("cmake"));
        assert_eq!(d("Cargo.lock", ""), Some("toml"));
        assert_eq!(d("run", "#!/usr/bin/env python3"), Some("python"));
        assert_eq!(d("run", "#!/bin/bash -e"), Some("bash"));
        assert_eq!(d("run", "#!/usr/bin/env -S node --flag"), Some("javascript"));
        assert_eq!(d("notes.txt", "hello"), None);
        // What was asked for by name (Ben, 2026-12-02).
        for (name, id) in [
            ("examples/arrival.CRUM", "crumpet"),
            ("examples/pricing.al", "alloy"),
            ("apps/tally.ply", "ply"),
            ("tests/tally.checks.PLY", "ply"),
            ("apps/hours/app.otalk", "otalk"),
            ("docs/GRAMMAR.ebnf", "ebnf"),
            ("login.feature", "gherkin"),
            ("Olo.slnx", "xml"),
            (".env", "dotenv"),
            (".gitignore", "gitignore"),
            ("Program.fs", "fsharp"),
            ("Olo.fsproj", "xml"),
            ("Directory.Build.props", "xml"),
            ("Directory.Build.targets", "xml"),
            ("obj/project.nuget.cache", "json"),
            (".gitattributes", "gitattributes"),
        ] {
            assert_eq!(d(name, ""), Some(id), "{name}");
        }
        // A dot file's name is its extension; more after a name; the
        // longest extension first; a `*` is something, not nothing.
        assert_eq!(d(".dockerignore", ""), Some("gitignore"));
        assert_eq!(d(".stylelintignore", ""), Some("gitignore"));
        assert_eq!(d(".env.local", ""), Some("dotenv"));
        assert_eq!(d("prod.env", ""), Some("dotenv"));
        assert_eq!(d(".env.sh", ""), Some("bash"));
        assert_eq!(d("Makefile.PL", ""), Some("perl"));
        assert_eq!(d("requirements-dev.txt", ""), Some("requirements"));
        assert_eq!(d("App.config", ""), Some("xml"));
        assert_eq!(d(".config", ""), None);
        assert_eq!(d("Sig.fsi", ""), Some("fsharp-signature"));
        assert_eq!(d("justfile", ""), Some("just"));
        // Told by where it is, and by its first line.
        assert_eq!(d("repo/.git/config", ""), Some("ini"));
        assert_eq!(d("repo/.git/info/exclude", ""), Some("gitignore"));
        assert_eq!(d("doc", "<?xml version=\"1.0\"?>"), Some("xml"));
        // An extension two languages share.
        assert_eq!(d("a.m", "% MATLAB"), Some("matlab"));
        assert_eq!(d("a.m", "#import <Foundation/Foundation.h>"), Some("objc"));
        assert_eq!(d("Account.cls", "public with sharing class Account {"), Some("apex"));
        assert_eq!(d("book.cls", "\\NeedsTeXFormat{LaTeX2e}"), Some("latex"));
        assert_eq!(d("web.pod", "[Pod]"), Some("ini"));
        assert_eq!(d("Guide.pod", "=head1 NAME"), Some("perl"));
        assert_eq!(d("data/udev/70-olo-displays.rules", "# Olo"), Some("udev"));
        assert_eq!(d("data/polkit/49-olo-power-now.rules", "// Olo"), Some("javascript"));
        assert_eq!(by_name("py").map(|l| l.id), Some("python"));
        assert_eq!(by_name("crum").map(|l| l.id), Some("crumpet"));
        assert_eq!(by_name("Crumpet").map(|l| l.id), Some("crumpet"));
        assert_eq!(by_name("C++").map(|l| l.id), Some("cpp"));
        assert_eq!(by_name("Shell").map(|l| l.id), Some("bash"));
        assert_eq!(by_name("rs").map(|l| l.id), Some("rust"));
        assert_eq!(by_name("f#").map(|l| l.id), Some("fsharp"));
        assert_eq!(by_name(""), None);
    }

    #[test]
    fn capture_names_map_to_classes() {
        assert_eq!(class_of("function.method.call"), Some(Class::Function));
        assert_eq!(class_of("string.special.uri"), Some(Class::Link));
        assert_eq!(class_of("keyword.return"), Some(Class::Keyword));
        assert_eq!(class_of("variable.builtin"), Some(Class::Constant));
        assert_eq!(class_of("variable"), Some(Class::Plain));
        assert_eq!(class_of("spell"), None);
        assert_eq!(class_of("comment.documentation"), Some(Class::Comment));
    }
}
