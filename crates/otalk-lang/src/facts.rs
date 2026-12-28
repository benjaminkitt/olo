//! Static analysis of an app without running it: external accesses and spec-line code mapping.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use crate::check::{Checked, Need};
use crate::lex::{Tok, lex};
use crate::problem::Span;
use crate::program::Program;

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Facts {
    /// Functions and settings implementing each spec line.
    pub lines: BTreeMap<Arc<str>, Behind>,
    pub accesses: Vec<AccessFact>,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Behind {
    /// Functions tagged for this spec line plus everything they transitively call.
    pub funcs: BTreeSet<u32>,
    pub globals: BTreeSet<u16>,
    /// Hash of code and settings behind the line (ignoring comments), changing on behavior edits.
    pub fingerprint: u64,
}

#[derive(Clone, Debug, PartialEq)]
pub struct AccessFact {
    pub need: Need,
    /// All source spans where this access is used.
    pub places: Vec<Span>,
    /// Functions in the app that reach this access.
    pub funcs: BTreeSet<u32>,
    pub lines: BTreeSet<Arc<str>>,
    /// Hash of code and reason behind this access, used to invalidate cached verdicts on edits.
    pub fingerprint: u64,
}

/// Summarizes an app's storage, accesses, settings, and spec-line mappings statically for the author.
pub fn tell(p: &Program) -> String {
    let line = |at: Span| p.place(at.start as usize);
    let list = |l: Vec<String>| if l.is_empty() { "nothing".to_string() } else { l.join(", ") };
    let names = |l: &BTreeSet<Arc<str>>| l.iter().map(|l| l.to_string()).collect::<Vec<_>>();
    let mut out = format!("{} ({})\n", p.about.title, p.name);
    let mut part = |title: &str, lines: Vec<String>| {
        if !lines.is_empty() {
            out.push_str(&format!("\n{title}:\n"));
            lines.iter().for_each(|l| out.push_str(&format!("  {l}\n")));
        }
    };
    let keeps = p.keeps.iter().map(|k| {
        let g = &p.globals[k.global as usize];
        format!("{}: {}. {}", g.name, p.types.show(&g.ty), k.about)
    });
    part("What it keeps", keeps.collect());
    let settings = p.settings.iter().map(|s| {
        let g = &p.globals[s.global as usize];
        let lines = g.lines.iter().map(|l| l.to_string()).collect::<Vec<_>>().join(", ");
        format!("{}: {}, for line {lines}", g.name, p.types.show(&g.ty))
    });
    part("Settings", settings.collect());
    let reaches = p.facts.accesses.iter().map(|a| {
        let places: Vec<String> = a.places.iter().map(|s| line(*s).to_string()).collect();
        let fields = a.need.fields.as_ref().map(|f| format!(", only {}", crate::access::listed(f))).unwrap_or_default();
        let mut l = format!("{}{fields}. {}", a.need.access, a.need.because);
        l.push_str(&match places.len() {
            0 => ". No code uses it".to_string(),
            1 => format!(". Used on {}", places[0]),
            _ => format!(". Used on {}", places.join(", ")),
        });
        if !a.lines.is_empty() {
            l.push_str(&format!(", for {}", names(&a.lines).join(", ")));
        }
        l
    });
    part("What it accesses", reaches.collect());
    let offers = p.offers.iter().map(|o| format!("{}: {}. {}", o.name, p.types.show(&o.result), o.about));
    part("What it offers other apps", offers.collect());
    let lines = p.facts.lines.iter().map(|(l, b)| {
        let mut code: Vec<String> = Vec::new();
        for g in &b.globals {
            code.push(p.globals[*g as usize].name.to_string());
        }
        for f in &b.funcs {
            let f = &p.funcs[*f as usize];
            // Skip synthetic anonymous functions (`function`, `usual value`, `check`) from named
            // listings.
            if matches!(&*f.name, "function" | "usual value" | "check") {
                continue;
            }
            let n = format!("{} ({})", f.name, line(f.at));
            if !code.contains(&n) {
                code.push(n);
            }
        }
        let checks = p.checks.iter().filter(|c| c.line == *l).count();
        format!("{l}: {}. {checks} {}", list(code), if checks == 1 { "check" } else { "checks" })
    });
    part("Code for each line", lines.collect());
    out
}

/// Deterministic FNV-style hash stable across Olo versions.
pub fn fingerprint(parts: impl IntoIterator<Item = impl AsRef<[u8]>>) -> u64 {
    let mut h = 0xcbf2_9ce4_8422_2325u64;
    for p in parts {
        for b in p.as_ref().iter().chain(&[0xff]) {
            h = (h ^ *b as u64).wrapping_mul(0x0100_0000_01b3);
        }
    }
    h
}

/// Strips comments and whitespace from source code for stable fingerprinting.
pub(crate) fn plain(source: &str) -> String {
    match lex(source) {
        Ok(toks) => {
            let mut out = String::new();
            for t in toks {
                if !matches!(t.tok, Tok::Doc(_) | Tok::End) {
                    out.push_str(t.at.of(source));
                    out.push(' ');
                }
            }
            out
        }
        Err(_) => source.to_string(),
    }
}

/// Computes the transitive closure of functions reachable from `from`.
pub fn reach(c: &Checked, from: impl IntoIterator<Item = u32>) -> BTreeSet<u32> {
    let mut seen = BTreeSet::new();
    let mut todo: Vec<u32> = from.into_iter().collect();
    while let Some(f) = todo.pop() {
        if seen.insert(f) {
            todo.extend(&c.uses[f as usize].calls);
        }
    }
    seen
}

/// Topologically sorts app state initializers by dependency order, returning `Err(id)` on a cycle.
pub fn order(c: &Checked) -> Result<Vec<u16>, u16> {
    enum Visit {
        Enter(u16),
        Exit(u16),
    }
    let mut done = Vec::with_capacity(c.globals.len());
    let mut stack = Vec::new();
    let mut visited = vec![false; c.globals.len()];
    let mut open = vec![false; c.globals.len()];
    for root in 0..c.globals.len() {
        stack.push(Visit::Enter(root as u16));
        while let Some(next) = stack.pop() {
            match next {
                Visit::Enter(id) => {
                    let n = id as usize;
                    if visited[n] {
                        continue;
                    }
                    if std::mem::replace(&mut open[n], true) {
                        return Err(id);
                    }
                    stack.push(Visit::Exit(id));
                    if let Some(f) = c.globals[n].init {
                        let reads: BTreeSet<_> = reach(c, [f]).iter().flat_map(|f| c.uses[*f as usize].reads.iter().copied()).collect();
                        stack.extend(reads.into_iter().rev().map(Visit::Enter));
                    }
                }
                Visit::Exit(id) => {
                    open[id as usize] = false;
                    visited[id as usize] = true;
                    done.push(id);
                }
            }
        }
    }
    Ok(done)
}

pub fn facts(c: &Checked, source: &str) -> Facts {
    // A function can implement several rules. Tokenize its source only once.
    let bodies: Vec<std::cell::OnceCell<String>> = vec![Default::default(); c.funcs.len()];
    let states: Vec<std::cell::OnceCell<String>> = vec![Default::default(); c.globals.len()];
    let code = |id: u32| {
        let f = &c.funcs[id as usize];
        bodies[id as usize].get_or_init(|| format!("{} {}", f.name, plain(f.at.of(source)))).as_str()
    };
    let global = |id: u16| {
        let g = &c.globals[id as usize];
        states[id as usize].get_or_init(|| format!("{} {}", g.name, plain(g.at.of(source)))).as_str()
    };
    // Hashes a set of functions, globals, and extra metadata into one fingerprint.
    let print = |funcs: &BTreeSet<u32>, globals: &BTreeSet<u16>, more: &str| {
        let mut parts: Vec<&str> = funcs.iter().map(|f| code(*f)).collect();
        // Sort pieces so function ID renumbering does not alter fingerprints.
        parts.sort();
        parts.dedup();
        let mut g: Vec<&str> = globals.iter().map(|g| global(*g)).collect();
        g.sort();
        parts.extend(g);
        parts.push(more);
        fingerprint(parts)
    };

    let mut lines: BTreeMap<Arc<str>, Behind> = BTreeMap::new();
    for (f, names) in c.lines.iter().enumerate() {
        for l in names {
            lines.entry(l.clone()).or_default().funcs.insert(f as u32);
        }
    }
    for (g, info) in c.globals.iter().enumerate() {
        for l in &info.lines {
            lines.entry(l.clone()).or_default().globals.insert(g as u16);
        }
    }
    // Any function referencing a setting also maps to that setting's spec line.
    let of_setting: Vec<(u32, Arc<str>)> =
        c.uses.iter().enumerate().flat_map(|(f, u)| u.reads.iter().flat_map(move |g| c.globals[*g as usize].lines.iter().map(move |l| (f as u32, l.clone())))).collect();
    for (f, l) in of_setting {
        lines.entry(l).or_default().funcs.insert(f);
    }
    for b in lines.values_mut() {
        b.funcs = reach(c, b.funcs.iter().copied());
        for f in &b.funcs {
            for g in c.uses[*f as usize].reads.iter().chain(&c.uses[*f as usize].writes) {
                if matches!(c.globals[*g as usize].kind, crate::check::GlobalKind::Setting | crate::check::GlobalKind::Let) {
                    b.globals.insert(*g);
                }
            }
        }
        b.fingerprint = print(&b.funcs, &b.globals, "");
    }

    let mut accesses = Vec::new();
    for need in &c.needs {
        let mut places = Vec::new();
        let mut direct = BTreeSet::new();
        for (f, u) in c.uses.iter().enumerate() {
            for a in u.access.iter().filter(|a| a.access == need.access) {
                places.push(a.at);
                direct.insert(f as u32);
            }
        }
        // Include transitive callers since they control when the access runs and what data it
        // passes.
        let mut funcs = direct;
        loop {
            let more: Vec<u32> = c.uses.iter().enumerate().filter(|(f, u)| !funcs.contains(&(*f as u32)) && u.calls.iter().any(|x| funcs.contains(x))).map(|(f, _)| f as u32).collect();
            if more.is_empty() {
                break;
            }
            funcs.extend(more);
        }
        let on_lines =
            lines.iter().filter(|(_, b)| c.lines.iter().enumerate().any(|(f, l)| !l.is_empty() && b.funcs.contains(&(f as u32)) && funcs.contains(&(f as u32)))).map(|(l, _)| l.clone()).collect();
        let behind = reach(c, funcs.iter().copied());
        let globals = behind.iter().flat_map(|f| c.uses[*f as usize].reads.iter().copied()).filter(|g| matches!(c.globals[*g as usize].kind, crate::check::GlobalKind::Let));
        let fingerprint = print(&behind, &globals.collect(), &format!("{} {}", need.access, need.because));
        accesses.push(AccessFact { need: need.clone(), places, funcs, lines: on_lines, fingerprint });
    }
    Facts { lines, accesses }
}
