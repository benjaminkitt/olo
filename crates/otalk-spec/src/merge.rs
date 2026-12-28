//! Merge by rule ID so changes to wording do not break links from checks.

use crate::{Line, Section, Spec};
use std::collections::BTreeSet;

#[derive(Clone, Debug, PartialEq)]
pub struct Merge {
    /// Unresolved conflicts keep the local version, including local deletions.
    pub merged: Spec,
    pub conflicts: Vec<Conflict>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Conflict {
    /// A rule ID, `#title`, `#purpose` or `#order` followed by a section name.
    pub id: String,
    /// A missing side means that version omitted or removed the rule.
    pub base: Option<String>,
    pub ours: Option<String>,
    pub theirs: Option<String>,
}

fn value<T: PartialEq + Clone>(base: &T, ours: &T, theirs: &T) -> Result<T, ()> {
    if ours == base {
        Ok(theirs.clone())
    } else if ours == theirs || theirs == base {
        Ok(ours.clone())
    } else {
        Err(())
    }
}

fn rule<'a>(spec: &'a Spec, id: &str) -> Option<(&'a str, &'a Line)> {
    Some((spec.section_of(id)?, spec.line(id)?))
}

fn describe(rule: Option<(&str, &Line)>) -> Option<String> {
    rule.map(|(s, line)| {
        let group = if line.group.is_empty() { String::new() } else { format!("### {}\n", line.group) };
        format!("## {s}\n{group}- {}", line.write())
    })
}

/// Merge three specs with unique IDs. A heading move, a wording change and a
/// change to a linked setting can coexist on the same rule.
pub fn merge(base: &Spec, ours: &Spec, theirs: &Spec) -> Merge {
    let mut merged = ours.clone();
    let mut conflicts = Vec::new();
    let mut heading = |id: &str, a: &String, b: &String, c: &String| {
        value(a, b, c).unwrap_or_else(|_| {
            conflicts.push(Conflict { id: id.into(), base: Some(a.clone()), ours: Some(b.clone()), theirs: Some(c.clone()) });
            b.clone()
        })
    };
    merged.title = heading("#title", &base.title, &ours.title, &theirs.title);
    merged.purpose = heading("#purpose", &base.purpose, &ours.purpose, &theirs.purpose);
    // Merge the contents before reconciling order. Rewording a rule
    // and moving it in the other copy are independent changes.
    for line in theirs.lines().chain(base.lines().filter(|l| theirs.line(&l.id).is_none())) {
        let id = &line.id;
        let a = rule(base, id);
        let b = rule(ours, id);
        let c = rule(theirs, id);
        if b == c || a == c {
            continue;
        }
        let change = match (a, b, c) {
            (Some((sa, la)), Some((sb, lb)), Some((sc, lc))) => combine(la, lb, lc).and_then(|l| Ok(Some((value(&sa, &sb, &sc)?, l)))),
            _ if a == b => Ok(c.map(|(s, l)| (s, l.clone()))),
            _ => Err(()),
        };
        match change {
            Err(()) => conflicts.push(Conflict { id: id.clone(), base: describe(a), ours: describe(b), theirs: describe(c) }),
            Ok(None) => {
                merged.take(id);
            }
            Ok(Some((section, item))) => {
                if b.is_some_and(|(s, l)| s == section && l.group == item.group) {
                    *merged.line_mut(id).unwrap() = item;
                } else {
                    merged.take(id);
                    merged.put(section, None, item);
                }
            }
        }
    }
    merged.sections.retain(|s| !s.lines.is_empty());
    for section in &mut merged.sections {
        order(section, base, ours, theirs, &mut conflicts);
    }
    Merge { merged, conflicts }
}

fn order(section: &mut Section, base: &Spec, ours: &Spec, theirs: &Spec, conflicts: &mut Vec<Conflict>) {
    let remaining = section.lines.iter().map(|l| l.id.as_str()).collect::<BTreeSet<_>>();
    let sequence = |spec: &Spec| spec.sections.iter().filter(|s| s.name == section.name).flat_map(|s| &s.lines).filter(|l| remaining.contains(l.id.as_str())).map(|l| l.id.clone()).collect::<Vec<_>>();
    let (base, ours, theirs) = (sequence(base), sequence(ours), sequence(theirs));
    // Only IDs present in all three versions can have been reordered.
    // Additions follow their nearest preceding neighbor on their own side.
    let common = base.iter().filter(|id| ours.contains(id) && theirs.contains(id)).collect::<BTreeSet<_>>();
    let shared = |ids: &[String]| ids.iter().filter(|id| common.contains(id)).cloned().collect::<Vec<_>>();
    let (a, b, c) = (shared(&base), shared(&ours), shared(&theirs));
    if a != b && a != c && b != c {
        conflicts.push(Conflict { id: format!("#order {}", section.name), base: Some(a.join(", ")), ours: Some(b.join(", ")), theirs: Some(c.join(", ")) });
    }
    let (mut chosen, extra) = if a == b { (theirs, ours) } else { (ours, theirs) };
    let mut next = 0;
    for id in extra {
        if let Some(n) = chosen.iter().position(|s| s == &id) {
            next = n + 1;
        } else {
            chosen.insert(next, id);
            next += 1;
        }
    }
    section.lines.sort_by_cached_key(|line| chosen.iter().position(|id| id == &line.id).unwrap_or(usize::MAX));
    section.sort();
}

fn combine(base: &Line, ours: &Line, theirs: &Line) -> Result<Line, ()> {
    let mut line = ours.clone();
    line.group = value(&base.group, &ours.group, &theirs.group)?;
    line.parts = match value(&base.parts, &ours.parts, &theirs.parts) {
        Ok(parts) => parts,
        Err(()) => {
            // Follow the links by setting name across translated or reordered text.
            let words = value(&base.without_values(), &ours.without_values(), &theirs.without_values())?;
            let mut changed = if words == ours.without_values() { ours.clone() } else { theirs.clone() };
            let keys = base.values().chain(ours.values()).chain(theirs.values()).map(|(_, key)| key).collect::<BTreeSet<_>>();
            for key in keys {
                let old = base.values().find(|(_, k)| *k == key).map(|(v, _)| v);
                let left = ours.values().find(|(_, k)| *k == key).map(|(v, _)| v);
                let right = theirs.values().find(|(_, k)| *k == key).map(|(v, _)| v);
                if let Some(v) = value(&old, &left, &right)? {
                    changed.set_value(key, |_| v.to_owned());
                }
            }
            changed.parts
        }
    };
    Ok(line)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_translation_keeps_value_links_and_the_new_rule_order() {
        let base = Spec::read("# Hours\nLog time.\n\n## What you see\n- Show [two](days) days {hours.week.days}\n- Sum {hours.week.total}\n");
        assert!(base.troubles().is_empty());
        let ours = Spec::read(&base.write().replace("Show [two](days) days", "[two](days) Tage anzeigen"));
        let theirs = Spec::read(&base.write().replace("two", "three").replace("- Sum", "- Projects {hours.week.group}\n- Sum"));
        let result = merge(&base, &ours, &theirs);
        assert!(result.conflicts.is_empty());
        assert_eq!(result.merged.line("hours.week.days").unwrap().write(), "[three](days) Tage anzeigen {hours.week.days}");
        assert_eq!(result.merged.lines().map(|l| l.id.as_str()).collect::<Vec<_>>(), ["hours.week.days", "hours.week.group", "hours.week.total"]);
        assert_eq!(Spec::read(&result.merged.write()), result.merged);
    }

    fn spec(rules: &str) -> Spec {
        Spec::read(&format!("# Hours\nLog time.\n## What you see\n### Week\n{rules}\n"))
    }

    #[test]
    fn two_different_values_for_a_new_link_require_review() {
        let base = spec("- Show days {a}");
        let ours = spec("- Show [two](days) days {a}");
        let theirs = spec("- Show [three](days) days {a}");
        let result = merge(&base, &ours, &theirs);
        assert_eq!(result.merged, ours);
        assert_eq!(result.conflicts.len(), 1);
        assert_eq!(result.conflicts[0].id, "a");
        assert!(result.conflicts[0].theirs.as_deref().unwrap().contains("[three](days)"));
        assert!(merge(&base, &ours, &ours).conflicts.is_empty());
    }

    #[test]
    fn a_local_rewording_survives_a_prepend_or_reorder() {
        let base = spec("- One {a}\n- Two {b}");
        let ours = spec("- First {a}\n- Two {b}");
        for rules in ["- Zero {c}\n- One {a}\n- Two {b}", "- Two {b}\n- One {a}"] {
            let theirs = spec(rules);
            for result in [merge(&base, &ours, &theirs), merge(&base, &theirs, &ours)] {
                assert!(result.conflicts.is_empty());
                assert_eq!(result.merged, spec(&rules.replace("One", "First")));
            }
        }
    }

    #[test]
    fn competing_orders_preserve_the_local_copy_for_review() {
        let base = spec("- One {a}\n- Two {b}\n- Three {c}");
        let ours = spec("- Three {c}\n- One {a}\n- Two {b}");
        let theirs = spec("- Two {b}\n- One {a}\n- Three {c}");
        let result = merge(&base, &ours, &theirs);
        assert_eq!(result.merged, ours);
        assert_eq!(result.conflicts[0].id, "#order What you see");
    }

    #[test]
    fn competing_edits_and_deletes_keep_both_versions_for_review() {
        let base = Spec::read("# Hours\nLog time.\n## How it works\n- One {a}\n- Two {b}\n- Three {c}\n");
        let ours = Spec::read(&base.write().replace("One", "Local").replace("- Two {b}\n", ""));
        let theirs = Spec::read(&base.write().replace("One", "Incoming").replace("Two", "New").replace("- Three {c}\n", ""));
        let result = merge(&base, &ours, &theirs);
        assert_eq!(result.conflicts.len(), 2);
        assert_eq!(result.conflicts[0].id, "a");
        assert_eq!(result.conflicts[1].ours, None);
        assert!(result.conflicts[1].theirs.as_deref().unwrap().contains("New"));
        assert_eq!(result.merged.line("a").unwrap().words(), "Local");
        assert!(result.merged.line("b").is_none() && result.merged.line("c").is_none());
    }
}
