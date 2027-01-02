//! A checked draft in words: the lines that stay beside the sample because
//! a person has to know them before Accept, and the sections under Details.

use std::collections::{HashMap, HashSet};

use olo_kit::{
    Element, IntoElement as _, ParentElement as _, Styled as _, div, metrics as m, px, style, tr,
    widgets::{StepState, StringView, step_mark},
};
use otalk_tools::requests::CheckedReply;
use serde_json::Value;

use super::{PreviewLines, describe, items};
use crate::working::{listed, titled};

/// The most items a list names before the whole screens that follow it.
const SHOWN: usize = 6;

/// The first line of a control's words, for a list of many.
pub(super) fn short(s: &str) -> String {
    let first = s.lines().next().unwrap_or_default();
    let end = first.char_indices().nth(40).map_or(first.len(), |(i, _)| i);
    if end < s.len() { format!("{}…", &first[..end]) } else { first.to_owned() }
}

struct Section {
    title: String,
    /// What the checks found, each with a check mark.
    facts: Vec<&'static str>,
    text: String,
}

impl Section {
    fn new(title: impl Into<String>, text: impl Into<String>) -> Self {
        Self { title: title.into(), facts: Vec::new(), text: text.into() }
    }

    fn element(&self) -> Element {
        let text = (!self.text.is_empty()).then(|| StringView::new(self.text.clone()).wrap(true));
        if self.facts.is_empty() {
            return titled(self.title.clone(), text.unwrap_or_else(|| StringView::new("")));
        }
        listed(self.title.clone(), self.facts.iter().copied().map(fact).chain(text.map(|text| text.into_element())))
    }

    fn copied(&self) -> String {
        let facts = self.facts.iter().copied();
        std::iter::once(self.title.as_str()).chain(facts).chain(Some(self.text.as_str()).filter(|text| !text.is_empty())).collect::<Vec<_>>().join("\n")
    }
}

/// A finding with its check mark on the first line of its words.
fn fact(said: &'static str) -> Element {
    let line = style::PLAIN_SIZE * style::LINE_HEIGHT;
    let mark = div().flex().items_center().flex_shrink_0().h(px(line)).child(step_mark(StepState::Done));
    let words = div().flex_1().min_w_0().child(StringView::new(said.to_owned()).wrap(true));
    div().w_full().flex().items_start().gap(px(m::MARK_GAP)).py(px((m::LIST_ROW - line) * 0.5)).child(mark).child(words)
}

/// What a draft changes and what its checks found.
#[derive(Default)]
pub(super) struct Details {
    /// What changed, in Claude Code's words.
    pub(super) summary: String,
    /// What a person has to know before Accept.
    pub(super) cautions: Vec<String>,
    /// The app asks for access to its records again after Accept.
    pub(super) recheck: bool,
    sections: Vec<Section>,
}

impl Details {
    /// `name` is the app's, and `words` are what the person asked for.
    pub(super) fn of(name: &str, words: &str, draft: &Value, lines: &PreviewLines, files: &[String], reply: &CheckedReply) -> Self {
        let found = &draft["summary"];
        let [access, data, unchecked] = ["new_access", "migrations", "unchecked_layers"].map(|key| items(&found[key]).filter_map(Value::as_str).collect::<Vec<_>>());
        let results = Section::new(tr!("Results"), describe(draft));
        let mut details = Self { summary: reply.summary.clone().unwrap_or_default(), recheck: found["recheck_access"] == true, ..Default::default() };
        let Self { cautions, recheck, sections, .. } = &mut details;
        let passed = draft["valid"] == true;
        if passed {
            let mut checks = Section::new(tr!("Checks"), "");
            checks.facts.push(if unchecked.is_empty() { tr!("Checks passed.") } else { tr!("Active checks passed.") });
            if !access.is_empty() {
                // A few names fit beside the sample. Details has them all.
                let more = if access.len() > 3 { ", …" } else { "" };
                cautions.push(format!("{} {}{more}", tr!("The app requests new access."), access[..access.len().min(3)].join(", ")));
                sections.push(Section::new(tr!("Requested access"), access.join("\n")));
            } else if *recheck {
                cautions.push(tr!("Review record access again after accepting this change.").into());
            } else {
                checks.facts.push(tr!("No new permissions requested."));
            }
            if !data.is_empty() {
                cautions.push(tr!("The draft changes how {} saves its data.", name));
                sections.push(Section::new(tr!("Data changes"), data.join("\n")));
            }
            if let Some(example) = &reply.example {
                checks.facts.push(if example.draft_steps.is_empty() {
                    tr!("OTalk tried the same steps in both versions with sample data.")
                } else {
                    tr!("OTalk tried extra steps in the proposed version using sample data.")
                });
            }
            if !unchecked.is_empty() {
                let skipped = tr!("OTalk skipped checks for disabled layers.");
                cautions.push(skipped.into());
                checks.text = format!("{skipped}\n{}", unchecked.join(", "));
            }
            sections.insert(0, checks);
        }
        // What is wrong comes first in a draft that can't be accepted.
        let (first, last) = if passed { (None, Some(results)) } else { (Some(results), None) };
        sections.extend(first);
        sections.push(Section::new(tr!("Your request"), words));
        if let [Some(before), Some(after)] = lines {
            for ((name, old), (other, new)) in before.choices.iter().zip(&after.choices) {
                if name == other {
                    sections.extend(differences(old, new).into_iter().map(|(title, items)| Section::new(format!("{name} · {title}"), items.join(" · "))));
                }
            }
            // The steps of an example can take the two versions to different
            // screens, and a list of what differs would then say nothing.
            if reply.example.is_none() {
                for (title, items) in differences(&before.lines, &after.lines) {
                    let more = (items.len() > SHOWN).then(|| "…".to_owned());
                    sections.push(Section::new(title, items.iter().take(SHOWN).map(|item| short(item)).chain(more).collect::<Vec<_>>().join("\n")));
                }
            }
        }
        sections.push(Section::new(tr!("Changed files"), if files.is_empty() { tr!("No source files changed.").to_owned() } else { files.join("\n") }));
        sections.extend([tr!("Before"), tr!("After")].into_iter().zip(lines).filter_map(|(title, page)| Some(Section::new(title, page.as_ref()?.text()))));
        sections.extend(last);
        details
    }

    /// There is no checked draft to tell about.
    pub(super) fn is_empty(&self) -> bool {
        self.sections.is_empty()
    }

    /// The sections of the page. `summary` puts what changed first, for a
    /// page without room to keep it in view. `problem` is why the example
    /// can't run.
    pub(super) fn elements(&self, summary: bool, problem: Option<&str>) -> Vec<Element> {
        let changed = (summary && !self.summary.is_empty()).then(|| Section::new(tr!("What changed"), self.summary.clone()));
        let problem = problem.map(|reason| Section::new(tr!("Example"), reason));
        changed.iter().chain(&problem).chain(&self.sections).map(Section::element).collect()
    }

    /// All of it, for the clipboard.
    pub(super) fn text(&self) -> String {
        let changed = (!self.summary.is_empty()).then(|| Section::new(tr!("What changed"), self.summary.clone()));
        changed.iter().chain(&self.sections).map(Section::copied).collect::<Vec<_>>().join("\n\n")
    }
}

/// What only one of two lists has, or the new order of what moved.
fn differences<'a>(before: &'a [String], after: &'a [String]) -> Vec<(&'static str, Vec<&'a str>)> {
    let only = |side: &'a [String], other: &[String]| {
        let mut left = HashMap::new();
        for item in other {
            *left.entry(item.as_str()).or_insert(0usize) += 1;
        }
        let mut told = HashSet::new();
        let extra = |item: &&'a str| match left.get_mut(*item) {
            Some(count) if *count > 0 => {
                *count -= 1;
                false
            }
            _ => told.insert(*item),
        };
        side.iter().map(String::as_str).filter(extra).collect::<Vec<_>>()
    };
    let (added, removed) = (only(after, before), only(before, after));
    if before != after && added.is_empty() && removed.is_empty() {
        let start = before.iter().zip(after).take_while(|(a, b)| a == b).count();
        let end = before[start..].iter().rev().zip(after[start..].iter().rev()).take_while(|(a, b)| a == b).count();
        return vec![(tr!("Reordered"), after[start..after.len() - end].iter().map(String::as_str).collect())];
    }
    [(tr!("Added items"), added), (tr!("Removed items"), removed)].into_iter().filter(|(_, items)| !items.is_empty()).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use otalk_runtime::{Node, View};
    use serde_json::json;

    fn node(kind: &str, props: Value, children: Vec<Node>) -> Node {
        Node { kind: kind.into(), props: serde_json::from_value(props).unwrap(), children, ..Default::default() }
    }

    fn page(nodes: Vec<Node>) -> Value {
        json!({"view": View { nodes, ..Default::default() }})
    }

    fn details(before: Value, after: Value, draft: &Value, example: Option<otalk_tools::ReplyExample>) -> Details {
        let lines = super::super::preview_lines(&json!({"before":before, "after":after}));
        let reply = CheckedReply { draft: "draft".into(), summary: Some("Try it.".into()), example };
        Details::of("Counter", "Change it.", draft, &lines, &["app.otalk".to_owned()], &reply)
    }

    /// The name that agents and screen readers use can stay the same while
    /// the words on the screen change. Details has to show those.
    #[test]
    fn details_show_the_words_on_screen_and_never_a_private_one() {
        let side = |kind: &str, mut props: Value| {
            props["name"] = json!("Status");
            let hidden = ["secret", "hidden", "away", "private"].map(|flag| node("Column", json!({flag:true}), vec![node("Text", json!({"content":"private"}), vec![])]));
            page(std::iter::once(node(kind, props, vec![])).chain(hidden).collect())
        };
        for (kind, before, after) in [
            ("Check", json!({"label":"Marked"}), json!({"label":"Paid"})),
            ("Switch", json!({"label":"Marked"}), json!({"label":"Paid"})),
            ("Field", json!({"text":"","hint":"Marked"}), json!({"text":"","hint":"Paid"})),
            ("Editor", json!({"hint":"Marked"}), json!({"hint":"Paid"})),
            ("Choices", json!({"options":["All","Marked"]}), json!({"options":["All","Paid"]})),
            ("Text", json!({"content":"Marked","value":"State"}), json!({"content":"Paid","value":"State"})),
        ] {
            let text = details(side(kind, before), side(kind, after), &json!({}), None).text();
            let at = |words: &str| text.find(words).unwrap_or_else(|| panic!("{kind} has no {words:?}: {text}"));
            assert!(at("Added items\n") < at("Paid") && at("Removed items\n") < at("Marked"), "{text}");
            assert!(at("Before\n") < text.rfind("Marked").unwrap() && at("After\n") < text.rfind("Paid").unwrap(), "{text}");
            assert!(!text.contains("private"), "{kind}: {text}");
        }
    }

    /// A control that a draft disables keeps its caption.
    #[test]
    fn details_say_when_the_same_steps_disable_a_control() {
        let steps = vec![otalk_check::Step::Click { key: "edit".into() }];
        let run = |guard: &str| {
            let source = r#"app Log {
                state editing = false
                view {
                    Button("Edit", id: "edit", press: () => editing = true)
                    Button("This Week", name: "This Week", id: "week", disabled: GUARD, press: () => {})
                }
            }"#
            .replace("GUARD", guard);
            let program = otalk_lang::compile(otalk_lang::Inputs { app: &source, ..Default::default() }).unwrap_or_else(|e| panic!("{}", e.show()));
            serde_json::to_value(otalk_check::preview(std::sync::Arc::new(program), &Default::default(), &steps).unwrap()).unwrap()
        };
        let example = otalk_tools::ReplyExample { width: None, height: None, steps: steps.clone(), draft_steps: vec![] };
        let text = details(run("false"), run("editing"), &json!({"valid":true}), Some(example)).text();
        let (before, after) = text.split_once("After\n").unwrap();
        assert!(before.contains("This Week") && !before.contains(tr!("Disabled")), "{text}");
        assert!(after.contains(&format!("This Week    {}", tr!("Disabled"))), "{text}");
    }

    /// What the person has to know before Accept stays beside the sample.
    /// The names of private entries never leave it.
    #[test]
    fn a_vault_draft_names_its_new_access_and_its_new_durations() {
        let side = |minutes: &[u32]| {
            // The durations belong to Share. A vault without it offers none.
            let tools = ["share", "access", "revoke"].map(|action| node("VaultAction", json!({"action":action}), vec![]));
            let parts = vec![
                node("VaultTools", json!({}), tools.into()),
                node("VaultEntries", json!({"name":"private name", "value":"private entry"}), vec![]),
                node("VaultLifetime", json!({"minutes":minutes, "always":true, "custom":true}), vec![]),
            ];
            page(vec![node("RexVault", json!({"preview":true}), parts)])
        };
        let draft = json!({"valid":true, "summary":{"new_access":["read entries"], "migrations":["keep total"], "unchecked_layers":["hint"]}});
        let details = details(side(&[15, 60, 480]), side(&[15, 30, 60, 90, 480]), &draft, None);
        let said = details.cautions.join("\n");
        assert!(said.contains("read entries") && said.contains("Counter") && details.cautions.len() == 3, "{said}");
        let text = details.text();
        assert!(text.contains("Share For · Added items\n30 minutes · 90 minutes"), "{text}");
        assert!(!text.contains("private"), "{text}");
    }
}
