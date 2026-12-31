//! Compare the exact published package with the active source and
//! prepare a checked proposal off the UI thread. Nothing here grants
//! desktop permissions. Only a confirmed proposal can be activated.

use anyhow::{Result, ensure};
use olo_kit::tr;
use otalk_package::{Choice, Conflict, Draft, Package, Proposal, Registry};
use otalk_tools::{PreviewSide, requests::CheckedReply};
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU32, Ordering},
    },
};

pub(super) type Choices = BTreeMap<String, Choice>;
pub(crate) type Verify = fn(&str, &Package) -> Result<bool>;

pub(crate) struct Releases {
    pub(super) registry: Registry,
    current: AtomicU32,
    announce: AtomicBool,
    pub(super) newest: Package,
    layers: BTreeMap<&'static str, &'static str>,
    trusted: Verify,
}

pub(crate) struct Review {
    pub revision: String,
    pub personal: bool,
    pub question: Option<crate::ChangeRequest>,
    pub proposal: Option<CheckedReply>,
    pub access: Vec<String>,
    pub from: u32,
    pub to: u32,
    pub description: String,
    pub highlights: Vec<String>,
    pub changes: Vec<Item>,
    pub layers: Vec<Personal>,
    pub conflicts: Vec<Conflict>,
    pub checks: usize,
    pub problem: Option<String>,
    pub draft: Option<Arc<Draft>>,
    pub undo: bool,
}

impl Review {
    pub(super) fn answer(&self) -> Option<(String, CheckedReply)> {
        Some((self.question.as_ref()?.id.clone(), self.proposal.clone()?))
    }

    pub fn pending(&self) -> bool {
        self.question.is_some() && self.proposal.is_none()
    }

    pub fn needs_help(&self) -> bool {
        !self.undo && !self.pending() && self.draft.is_none()
    }

    // The default page is for people deciding whether to update.
    // Keep code, diagnostics and source filenames in the detailed view.
    pub fn overview(&self) -> String {
        if self.undo {
            return self.description.clone();
        }
        let mut lines = Vec::new();
        if self.pending() && self.problem.is_some() {
            lines.push(tr!("This proposal is out of date. Refresh the review before continuing.").to_owned());
        } else if self.pending() {
            lines.push(tr!("Answer the agent’s questions in the terminal. To reopen this review, right-click the app’s title tab and choose “{}”.", tr!("Review Update…")));
        } else if let Some(summary) = self.proposal.as_ref().and_then(|reply| reply.summary.as_ref()) {
            lines.push(summary.clone());
        } else if self.needs_help() && self.layers.iter().any(|layer| layer.needs_check) {
            lines.push(tr!("The agent can adapt your changes, keep the parts you want or leave them out. You approve the result.").to_owned());
        } else if self.needs_help() {
            lines.push(tr!("Some of your changes need a decision. An agent can help you keep them, adapt them or leave them out of this update.").to_owned());
            lines.push(tr!("The agent will ask about conflicts and propose an update. You decide whether to use it.").to_owned());
        } else if self.personal {
            lines.push(tr!("Olo can keep your changes with this update.").to_owned());
        }
        lines.push(tr!("You’re using version {}. Olo includes version {}. Review the changes here or choose Later to keep your version.", self.from, self.to));
        if !self.layers.is_empty() {
            lines.push(self.layer_states());
        }
        lines.extend(self.access.iter().cloned());
        if !self.pending() && !self.highlights.is_empty() {
            lines.push(tr!("What changed").to_owned());
            lines.extend(self.highlights.iter().map(|text| format!("• {text}")));
        }
        lines.join("\n\n")
    }

    fn layer_states(&self) -> String {
        self.layers
            .iter()
            .map(|layer| {
                if layer.needs_check && self.needs_help() {
                    let [first, last] = layer.range;
                    return if first == last {
                        tr!("“{}” was written for version {}. Ask the agent to check it with version {}.", layer.name, last, self.to)
                    } else {
                        tr!("“{}” was written for versions {} through {}. Ask the agent to check it with version {}.", layer.name, first, last, self.to)
                    };
                }
                let state = if layer.paused || layer.disabled { tr!("Off") } else { tr!("On") };
                format!("{} · {}", layer.name, state)
            })
            .collect::<Vec<_>>()
            .join("\n")
    }
}

pub(crate) struct Item {
    pub title: String,
    pub before: String,
    pub after: String,
    pub differences: Option<[String; 2]>,
}

pub(crate) struct Personal {
    pub id: String,
    pub name: String,
    pub range: [u32; 2],
    pub disabled: bool,
    pub paused: bool,
    pub needs_check: bool,
    pub source: String,
}

fn notice_path(registry: &Registry, app: &str) -> Result<std::path::PathBuf> {
    Ok(registry.active_path(app)?.with_file_name("offered-version"))
}

fn deferred(registry: &Registry, app: &str, version: u32) -> bool {
    let Ok(path) = notice_path(registry, app) else { return false };
    path.symlink_metadata().is_ok_and(|m| m.is_file() && m.len() <= 12) && std::fs::read_to_string(path).is_ok_and(|text| text.trim().parse::<u32>().ok() == Some(version))
}

impl Releases {
    pub(crate) fn for_app(registry: &Registry, newest: Package, trusted: Verify, layers: BTreeMap<&'static str, &'static str>) -> Result<Option<Arc<Self>>> {
        let id = &newest.manifest.id;
        let status = registry.status(id)?;
        if !status.installed || status.publisher != newest.manifest.publisher || status.version > newest.manifest.version {
            return Ok(None);
        }
        let published = registry.base(id)?.base;
        if !trusted(id, &published)? {
            return Ok(None);
        }
        let offer = status.version < newest.manifest.version && !deferred(registry, id, newest.manifest.version);
        Ok(Some(Arc::new(Self { registry: registry.clone(), current: AtomicU32::new(status.version), newest, layers, trusted, announce: AtomicBool::new(offer) })))
    }

    pub(crate) fn catalog_sources(&self, installed: &Package) -> Option<&BTreeMap<&'static str, &'static str>> {
        (*installed == self.newest).then_some(&self.layers)
    }

    pub(crate) fn recognizes(&self, id: &str, package: &Package) -> bool {
        id == self.newest.manifest.id && (self.trusted)(id, package).unwrap_or(false)
    }

    pub(crate) fn available(&self) -> bool {
        self.current.load(Ordering::Acquire) < self.newest.manifest.version
    }

    pub(crate) fn observed(&self, version: u32) {
        self.current.store(version, Ordering::Release);
    }

    pub(crate) fn announcement(&self) -> Option<u32> {
        (self.available() && self.announce.load(Ordering::Acquire)).then_some(self.newest.manifest.version)
    }

    pub(crate) fn later(&self) -> Result<()> {
        let version = self.newest.manifest.version;
        crate::drafts::replace(&notice_path(&self.registry, &self.newest.manifest.id)?, format!("{version}\n").as_bytes())?;
        self.announce.store(false, Ordering::Release);
        Ok(())
    }

    pub(super) fn review(&self, choices: &Choices, against: Option<&str>, stop: &AtomicBool) -> Result<Review> {
        let app = &self.newest.manifest.id;
        let registry = &self.registry;
        let status = registry.status(app)?;
        let revision = status.revision.clone();
        ensure!(against.is_none_or(|v| v == revision), stale());
        let installed = registry.edit(app)?;
        ensure!(installed.expected.as_deref() == Some(&revision), stale());
        let published = registry.base(app)?.base;
        ensure!(self.recognizes(app, &published), tr!("This app’s publisher or original source has changed. Check its source before updating."));
        let from = status.version;
        self.current.store(from, Ordering::Release);
        let rollback = from == self.newest.manifest.version;
        let mut review = Review {
            revision,
            from,
            to: from,
            personal: installed.base != published || !installed.layers.is_empty(),
            question: None,
            proposal: None,
            access: Vec::new(),
            description: String::new(),
            highlights: Vec::new(),
            changes: Vec::new(),
            layers: Vec::new(),
            conflicts: Vec::new(),
            checks: 0,
            problem: None,
            draft: None,
            undo: rollback,
        };
        let mut notes = Vec::new();
        let mut alternatives = Vec::new();
        let mut answered = None;
        if !rollback && let Some((id, text)) = otalk_tools::requests::current_update(registry, app, &review.revision, self.newest.manifest.version)? {
            match otalk_tools::requests::update_answer(registry, app, &id, &review.revision) {
                Ok(Some((draft, reply))) => {
                    ensure!(draft.base.manifest.id == *app && draft.base.manifest.version == self.newest.manifest.version && draft.base.manifest.publisher == self.newest.manifest.publisher, stale());
                    review.proposal = Some(reply);
                    answered = Some(draft);
                }
                Ok(None) => {}
                Err(_) => {
                    // The question still belongs to this release. Let its
                    // owner retire a reply whose draft has changed or gone.
                    review.problem = Some(tr!("This proposal is out of date. Refresh the review before continuing.").to_owned());
                }
            }
            review.question = Some(crate::ChangeRequest { id, text, base: review.revision.clone(), rule: None });
        }
        let draft = if let Some(draft) = answered {
            review.to = self.newest.manifest.version;
            for layer in &draft.layers {
                let info = layer.info();
                review.layers.push(Personal {
                    id: info.id.clone(),
                    name: info.name.clone(),
                    range: info.base,
                    disabled: installed.disabled.contains(&info.id),
                    paused: draft.disabled.contains(&info.id),
                    needs_check: false,
                    source: excerpt(layer.source()),
                });
            }
            Some(Box::new(draft))
        } else if rollback {
            let Some(previous) = registry.before_update(app, || stop.load(Ordering::Acquire))? else {
                review.description = tr!("This app already has the version included with Olo. You can review earlier edits in Edit Source.").to_owned();
                return Ok(review);
            };
            review.to = previous.base.manifest.version;
            review.changes = changed_files(&installed.base, &previous.base, stop);
            notes.push(tr!("Restore the app and its layers from before the update. Later edits stay in source history. Your documents stay in place.").to_owned());
            for layer in &previous.layers {
                let info = layer.info();
                let state = if previous.disabled.contains(&info.id) { tr!("Off") } else { tr!("On") };
                notes.push(format!("{} · {}", info.name, state));
            }
            Some(Box::new(previous))
        } else {
            let new = &self.newest;
            review.to = new.manifest.version;
            // Keep the original alternatives so a failed manual edit can
            // be corrected without reconstructing it from scratch.
            let mut decisions: Choices = choices.iter().filter(|(k, _)| k.starts_with("test/") || k.starts_with("disable/")).map(|(k, v)| (k.clone(), v.clone())).collect();
            let mut comparison = registry.compare(new.clone(), &decisions)?;
            ensure!(comparison.revision == review.revision && comparison.generation == status.generation, stale());
            if !comparison.conflicts.is_empty() {
                alternatives = comparison.conflicts.clone();
                let initial = decisions.len();
                for conflict in &alternatives {
                    ensure!(!stop.load(Ordering::Acquire), tr!("Review canceled."));
                    if let Some(choice) = choices.get(&conflict.key) {
                        decisions.insert(conflict.key.clone(), choice.clone());
                    } else if conflict.key.ends_with(".otalk")
                        && let (Some(base), Some(here), Some(incoming)) = (&conflict.previous, &conflict.local, &conflict.incoming)
                        && let Ok(Some(combined)) = olo_compare::merge_text(base, here, incoming, stop)
                        && combined.len() <= otalk_package::MAX_FILE as usize
                    {
                        notes.push(tr!("Olo combined changes to different lines in {}. Review the result before updating.", conflict.key));
                        decisions.insert(conflict.key.clone(), Choice::Merge(combined));
                    }
                }
                if decisions.len() != initial {
                    comparison = registry.compare(new.clone(), &decisions)?;
                    ensure!(comparison.revision == review.revision && comparison.generation == status.generation, stale());
                }
            }
            review.conflicts = comparison.conflicts;
            if installed.base != published && decisions.is_empty() {
                notes.push(tr!("Olo found local source edits. Review how they combine with the update.").to_owned());
            }
            if !comparison.added_access.is_empty() {
                review.access.push(tr!("The update asks for {}. You choose what to allow.", comparison.added_access.join(", ")));
            }
            if !comparison.removed_access.is_empty() {
                review.access.push(tr!("The update no longer asks for {}.", comparison.removed_access.join(", ")));
            }
            for layer in &installed.layers {
                let info = layer.info();
                let disabled = installed.disabled.contains(&info.id);
                let paused = comparison.layers.disabled.contains(&info.id);
                let needs_check = !disabled && !paused && info.base[1] < review.to && !matches!(choices.get(&format!("test/{}", info.id)), Some(Choice::Take));
                review.layers.push(Personal { id: info.id.clone(), name: info.name.clone(), range: info.base, disabled, paused, needs_check, source: excerpt(layer.source()) });
            }
            let unresolved = review.layers.iter().any(|l| l.needs_check);
            if unresolved && !review.pending() {
                notes.push(tr!("Some layers were written for an earlier version. Try them with this update or turn them off. Olo keeps their source.").to_owned());
            }
            if !comparison.blocked_callers.is_empty() {
                review.problem = Some(tr!("This change would interrupt {}.", comparison.blocked_callers.join(", ")));
            }
            if review.pending() || unresolved || !review.conflicts.is_empty() || review.problem.is_some() || stop.load(Ordering::Relaxed) {
                None
            } else {
                match registry.update(new.clone(), &decisions)? {
                    Proposal::Ready(draft) => Some(draft),
                    Proposal::Conflicts(_) => anyhow::bail!(stale()),
                }
            }
        };
        if !rollback && !review.pending() {
            let next = draft.as_ref().map_or(&self.newest, |draft| &draft.base);
            let language = olo_kit::words::current().code;
            review.highlights = next.release_notes(&installed.base, language);
            // Olo can translate notes for a previously shipped package
            // without changing its files. Match the published rules,
            // the app and the full text. Leave personal edits alone.
            if language != "en" && next.files.get("spec.md") == self.newest.files.get("spec.md") {
                for note in &mut review.highlights {
                    if let Some(text) = olo_kit::words::lookup_private(&format!("OTalk update {app} · {note}")) {
                        *note = text.to_owned();
                    }
                }
            }
        }
        if !rollback && draft.is_none() {
            review.changes = changed_files(&installed.base, &self.newest, stop);
        }
        if let Some(draft) = draft {
            ensure!(draft.expected.as_ref() == Some(&review.revision), stale());
            if !rollback {
                review.changes = changed_files(&installed.base, &draft.base, stop);
                if draft.base != self.newest {
                    notes.push(tr!("The proposed app keeps local source edits. Native services may ask for approval when it opens.").to_owned());
                }
            }
            ensure!(!stop.load(Ordering::Relaxed), tr!("Review canceled."));
            match otalk_tools::validate(registry, &draft) {
                Ok(result) if result.report.passed() => {
                    review.checks = result.report.evidence.len();
                    review.draft = Some(Arc::from(draft));
                }
                Ok(result) => {
                    let detail =
                        result.report.evidence.iter().find(|e| e.status != otalk_check::Status::Passed).map(|e| format!("{} ({})\n{}", e.name, e.rule, e.actual.as_deref().unwrap_or_default()));
                    review.problem = Some(detail.or_else(|| result.report.issue.map(|i| i.to_string())).unwrap_or_else(|| tr!("The proposed app did not pass its checks.").to_owned()));
                }
                Err(e) => review.problem = Some(e.to_string()),
            }
        }
        let live = registry.status(app)?;
        ensure!(status.generation == live.generation && review.revision == live.revision, stale());
        if review.problem.is_some() && review.conflicts.is_empty() {
            review.conflicts = alternatives;
        }
        if !rollback {
            notes.insert(0, tr!("You’re using version {}. Olo includes version {}. Review the changes here or choose Later to keep your version.", from, review.to));
            if let Some(draft) = review.draft.as_deref() {
                let before = &installed.base.manifest.access;
                let after = &draft.base.manifest.access;
                let added = after.iter().filter(|item| !before.contains(item)).cloned().collect::<Vec<_>>();
                let removed = before.iter().filter(|item| !after.contains(item)).cloned().collect::<Vec<_>>();
                review.access.clear();
                if !added.is_empty() {
                    review.access.push(tr!("The update asks for {}. You choose what to allow.", added.join(", ")));
                }
                if !removed.is_empty() {
                    review.access.push(tr!("The update no longer asks for {}.", removed.join(", ")));
                }
            }
            notes.extend(review.access.iter().cloned());
            if !review.layers.is_empty() {
                notes.push(review.layer_states());
            }
        }
        review.description = notes.join("\n\n");
        Ok(review)
    }

    pub(super) fn compare(
        &self,
        review_example: impl FnOnce() -> Result<otalk_check::Fixture>,
        draft: &Draft,
        answer: Option<(String, CheckedReply)>,
        stop: &AtomicBool,
    ) -> Result<Box<[crate::Desktop; 2]>> {
        let app = &self.newest.manifest.id;
        let active = self.registry.edit(app)?;
        ensure!(active.expected == draft.expected, stale());
        let example = answer.as_ref().and_then(|(_, reply)| reply.example.as_ref());
        let sample = if let Some(example) = example { example.fixture()? } else { review_example()? };
        let build = |revision: &Draft, side: PreviewSide| -> Result<crate::Desktop> {
            ensure!(!stop.load(Ordering::Acquire), tr!("Review canceled."));
            let mut fixture = sample.clone();
            let otalk_tools::PreparedPreview { program, dependencies: imports, effective } = otalk_tools::PreparedPreview::new(&self.registry, revision, &mut fixture)?;
            let catalog = crate::PreviewCatalog::from_effective(revision, &effective, self.catalog_sources(&revision.base))?;
            let (steps, clock) = if let Some(example) = example {
                // update_plan checks a synthetic store without any personal settings.
                fixture.settings.clear();
                (Some(example.sequence(side).into_owned()), example.clock_after(fixture.clock, side))
            } else {
                (None, fixture.clock)
            };
            let label = &revision.base.manifest.name;
            Ok(crate::Desktop::comparison("olo.otalk.update.preview", label, move |stop| {
                if let Some(steps) = &steps {
                    let (app, _, drafts) = otalk_check::interactive_example_with_effects(program.clone(), &fixture, steps, &imports, stop)?;
                    return Ok((app, drafts));
                }
                let (mut runtime, _) = otalk_check::interactive(program.clone(), &fixture, &imports)?;
                runtime.set_cancel(stop);
                Ok((runtime, vec![]))
            })
            .assets(effective.assets)
            .preview_catalog(catalog)
            .clock(clock))
        };
        let desktops = Box::new([build(&active, PreviewSide::Before)?, build(draft, PreviewSide::After)?]);
        ensure!(!stop.load(Ordering::Acquire), tr!("Review canceled."));
        // Neither pane runs until the UI embeds it. Another window can
        // cancel or revise this answer while the two programs compile.
        if let Some((id, reply)) = answer {
            let base = draft.expected.as_deref().ok_or_else(|| anyhow::anyhow!(stale()))?;
            let Some((current, saved)) = otalk_tools::requests::update_answer(&self.registry, app, &id, base)? else { anyhow::bail!(stale()) };
            ensure!(current == *draft && current.saved_stamp() == draft.saved_stamp() && saved == reply, stale());
        } else {
            ensure!(Some(self.registry.status(app)?.revision) == draft.expected, stale());
        }
        Ok(desktops)
    }

    pub(super) fn apply_reviewed(&self, draft: &Draft, rollback: bool, answer: Option<(String, CheckedReply)>) -> Result<u32> {
        if let Some((id, reply)) = answer {
            let app = &self.newest.manifest.id;
            let base = draft.expected.as_deref().ok_or_else(|| anyhow::anyhow!(stale()))?;
            return otalk_tools::requests::with_update_answer(&self.registry, app, &id, base, |current, saved| {
                ensure!(!rollback && current == draft && current.saved_stamp() == draft.saved_stamp() && saved == &reply, tr!("This proposal is out of date. Refresh the review before continuing."));
                self.apply(current, false)
            });
        }
        self.apply(draft, rollback)
    }

    pub(super) fn apply(&self, draft: &Draft, rollback: bool) -> Result<u32> {
        let app = &self.newest.manifest.id;
        ensure!(draft.base.manifest.id == *app && draft.expected.as_deref() == Some(self.registry.status(app)?.revision.as_str()), stale());
        let receipt = otalk_tools::activate(&self.registry, draft, if rollback { "Restore previous app" } else { "Update from Olo" })?;
        self.current.store(receipt.version, Ordering::Release);
        self.announce.store(false, Ordering::Release);
        Ok(receipt.version)
    }
}

fn stale() -> &'static str {
    tr!("This app changed. Refresh the review before continuing.")
}

fn body(bytes: Option<&Vec<u8>>) -> String {
    let Some(bytes) = bytes else { return tr!("No file in this version.").to_owned() };
    let Ok(text) = std::str::from_utf8(bytes) else { return tr!("Binary file ({} bytes)", bytes.len()) };
    excerpt(text)
}

fn excerpt(text: &str) -> String {
    const LIMIT: usize = 96 * 1024;
    if text.len() <= LIMIT {
        return text.to_owned();
    }
    let mut part = text[..text.floor_char_boundary(LIMIT)].to_owned();
    part.push_str("\n…\n");
    part.push_str(tr!("Open Edit Source to see the whole file."));
    part
}

// Keep a line on either side of each change. Each column has its own
// line numbers, since insertions can shift everything that follows.
fn differences(left: Option<&Vec<u8>>, right: Option<&Vec<u8>>, stop: &AtomicBool) -> Option<[String; 2]> {
    use std::fmt::Write;
    let before = std::str::from_utf8(left?).ok()?;
    let after = std::str::from_utf8(right?).ok()?;
    let changes = olo_compare::changed_lines(before, after, stop).ok()?;
    if changes.is_empty() {
        return None;
    }
    let show = |side: usize, text: &str, mark: char| {
        let lines: Vec<_> = text.split_inclusive('\n').collect();
        let mut shown = String::new();
        let mut cursor = 0;
        for change in &changes {
            let range = &change[side];
            let start = range.start.saturating_sub(1).max(cursor);
            if cursor > 0 && start > cursor {
                shown.push_str("…\n");
            }
            let end = (range.end + 1).min(lines.len());
            for (i, line) in lines.iter().enumerate().take(end).skip(start) {
                let prefix = if range.contains(&i) { mark } else { ' ' };
                let _ = writeln!(shown, "{prefix} {}   {}", i + 1, line.trim_end_matches(['\n', '\r']));
                if shown.len() > 96 * 1024 {
                    return excerpt(&shown);
                }
            }
            cursor = end;
        }
        if cursor < lines.len() {
            shown.push('…');
        }
        shown
    };
    Some([show(0, before, '−'), show(1, after, '+')])
}

fn changed_files(local: &Package, next: &Package, stop: &AtomicBool) -> Vec<Item> {
    let files = local.files.keys().chain(next.files.keys()).collect::<BTreeSet<_>>();
    let mut rows = Vec::new();
    for key in files {
        let before = local.files.get(key);
        let after = next.files.get(key);
        if before == after {
            continue;
        }
        let differences = if key.ends_with(".otalk") || key.ends_with(".md") { differences(before, after, stop) } else { None };
        rows.push(Item { title: key.clone(), before: body(before), after: body(after), differences });
    }
    rows.sort_by_key(|item| match item.title.as_str() {
        "spec.md" => 0,
        "app.otalk" => 1,
        _ if item.title.starts_with("catalogs/") => 3,
        _ => 2,
    });
    rows
}
