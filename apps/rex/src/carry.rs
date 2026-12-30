//! The Agent Settings conflict review window's state (`WinRole::Carry`):
//! compares this computer's carried agent settings (`olo_rex_client::carry`)
//! against a far host's account by item (JSON keys, MCP servers, Codex TOML
//! settings, Markdown instruction sections, and skill/command files), lets
//! the person choose strategies in one batch (Copy, Skip, or Merge where
//! allowed), tracks which conflicts have been decided, remembers choices
//! per host in desktop settings, and exposes the full diff and actions to
//! agents via Rex commands.

use std::{
    collections::{HashMap, HashSet},
    sync::Arc,
};

use olo_protocol::{RexCarryChoice as Choice, RexCarryRemembered as Remembered};
use olo_rex_client::carry::{DiffItem, DiffKind, Plan};
use olo_sync::Mutex;
use serde::Deserialize;

use crate::hub::RexHub;

/// State of the Agent Settings review window for one host at a time.
#[derive(Clone, Debug, Default)]
pub struct Shown {
    /// Host key in `RexHub`.
    pub key: String,
    pub host_instance_id: u64,
    // A comparison can finish after closing and reopening this host.
    operation: u64,
    job: Option<tokio::task::AbortHandle>,
    close_after_apply: bool,
    /// Host display name.
    pub name: String,
    /// Active tab: 0 = Changes, 1 = Remembered.
    pub tab: usize,
    /// Inspecting the host over SSH.
    pub checking: bool,
    /// Applying selected choices over SSH.
    pub applying: bool,
    /// Last error from checking or applying.
    pub error: Option<String>,
    /// Confirmation note after a successful apply.
    pub applied_note: Option<String>,
    /// Latest computed plan from the host.
    pub plan: Option<Plan>,
    /// Ordered pending item ids (Conflicts first, then New, then Remembered updates).
    pub order: Vec<String>,
    /// Per-item resolution chosen in the UI, keyed by `DiffItem::id`.
    pub choices: HashMap<String, Choice>,
    /// Conflict item ids whose action has been explicitly decided by the user
    /// (or covered by a remembered choice). Untouched conflict suggestions render
    /// in secondary ink until decided.
    pub decided: HashSet<String>,
    /// Per-item "Remember" flag toggled in the UI, keyed by `DiffItem::id`.
    pub remember: HashMap<String, bool>,
    /// All remembered choices stored for this host.
    pub remembered: Vec<Remembered>,
    /// Preview mode: false = Both Versions (side-by-side aligned diff),
    /// true = Result on host (under chosen action with provenance tints).
    pub preview_result: bool,
    /// Optional demo initial selection for headless visual QA (row indices).
    pub demo_selection: Option<Vec<usize>>,
}

impl Shown {
    fn matches(&self, key: &str, instance: u64) -> bool {
        self.key == key && self.host_instance_id == instance
    }

    fn begin(&mut self) -> u64 {
        use std::sync::atomic::{AtomicU64, Ordering};
        static NEXT: AtomicU64 = AtomicU64::new(1);
        self.operation = NEXT.fetch_add(1, Ordering::Relaxed);
        self.operation
    }

    fn abort(&mut self) {
        if let Some(job) = self.job.take() {
            job.abort();
        }
    }

    fn invalidate_plan(&mut self) {
        self.plan = None;
        self.order.clear();
        self.decided.clear();
        self.choices.clear();
        self.remember.clear();
    }

    pub fn choice_of(&self, item: &DiffItem) -> Choice {
        let raw = self.choices.get(&item.id).copied().unwrap_or_else(|| item.interactive_default());
        if raw == Choice::Merge && !item.can_merge { Choice::TakeDesktop } else { raw }
    }

    pub fn remember_of(&self, id: &str) -> bool {
        self.remember.get(id).copied().unwrap_or(false)
    }

    /// How many files will actually be written if Apply is clicked right now.
    pub fn files_to_write(&self) -> usize {
        let Some(plan) = &self.plan else {
            return 0;
        };
        plan.apply(&self.choices).len()
    }

    /// How many remembered-choice updates (new, changed, or unchecked) Apply will persist.
    pub fn remember_edits(&self) -> Vec<(String, Option<Choice>)> {
        let Some(plan) = &self.plan else {
            return Vec::new();
        };
        let existing: HashMap<&str, Choice> = self.remembered.iter().map(|r| (r.item.as_str(), r.choice)).collect();
        let mut edits = Vec::new();
        for item in plan.pending_items() {
            let want_rem = self.remember_of(&item.id);
            let ch = self.choice_of(item);
            match (existing.get(item.id.as_str()).copied(), want_rem) {
                (None, true) => edits.push((item.id.clone(), Some(ch))),
                (Some(old), true) if old != ch => edits.push((item.id.clone(), Some(ch))),
                (Some(_), false) => edits.push((item.id.clone(), None)),
                _ => {}
            }
        }
        edits
    }
}

impl Shown {
    /// The record as its window draws it (`olo_rex_panels::carry`): the
    /// items and their previews, without the files.
    pub fn page(&self) -> olo_rex_panels::carry::Shown {
        olo_rex_panels::carry::Shown {
            key: self.key.clone(),
            host_instance_id: self.host_instance_id,
            name: self.name.clone(),
            tab: self.tab,
            checking: self.checking,
            applying: self.applying,
            error: self.error.clone(),
            applied_note: self.applied_note.clone(),
            plan: self.plan.as_ref().map(|plan| olo_rex_panels::carry::Compared { items: plan.items.clone(), summary: plan.summary(), same_files: plan.same_files }),
            order: self.order.clone(),
            choices: self.choices.iter().map(|(k, v)| (k.clone(), *v)).collect(),
            decided: self.decided.iter().cloned().collect(),
            remember: self.remember.iter().map(|(k, v)| (k.clone(), *v)).collect(),
            remembered: self.remembered.clone(),
            preview_result: self.preview_result,
            files_to_write: self.files_to_write(),
            demo_selection: self.demo_selection.clone(),
        }
    }
}

/// JSON payload accepted by `host.carry.choose:KEY:{JSON}` and `host.carry.apply:KEY:{JSON}`.
#[derive(Clone, Debug, Default, Deserialize)]
pub struct AgentChoiceBatch {
    #[serde(default)]
    pub host_instance_id: u64,
    #[serde(default)]
    pub items: Vec<AgentChoiceSpec>,
}

#[derive(Clone, Debug, Deserialize)]
pub struct AgentChoiceSpec {
    pub id: String,
    pub choice: Choice,
    #[serde(default)]
    pub remember: Option<bool>,
}

static LIVE: Mutex<Option<Shown>> = Mutex::new(None);

fn live() -> olo_sync::MutexGuard<'static, Option<Shown>> {
    LIVE.lock().unwrap_or_else(|e| e.into_inner())
}

pub fn current() -> Option<Shown> {
    live().clone()
}

/// Order pending items: unremembered conflicts first, then new items, then remembered updates.
fn ordered_ids(plan: &Plan) -> Vec<String> {
    let mut items: Vec<&DiffItem> = plan.pending_items();
    items.sort_by(|a, b| {
        let rank = |it: &DiffItem| match (it.remembered.is_some(), it.kind) {
            (false, DiffKind::Conflict) => 0u8,
            (false, DiffKind::New) => 1u8,
            (true, _) => 2u8,
        };
        rank(a).cmp(&rank(b)).then_with(|| a.file.cmp(&b.file)).then_with(|| a.item.cmp(&b.item))
    });
    items.into_iter().map(|it| it.id.clone()).collect()
}

fn install_plan(shown: &mut Shown, plan: Plan, remembered: Vec<Remembered>) {
    shown.order = ordered_ids(&plan);
    shown.choices.clear();
    shown.decided.clear();
    shown.remember.clear();
    for item in plan.pending_items() {
        shown.choices.insert(item.id.clone(), item.interactive_default());
        shown.remember.insert(item.id.clone(), item.remembered.is_some());
        if item.remembered.is_some() {
            shown.decided.insert(item.id.clone());
        }
    }
    shown.remembered = remembered;
    shown.plan = Some(plan);
    shown.checking = false;
    shown.error = None;
}

fn wait_for_settings(applying: bool) -> String {
    use olo_kit::words::tr;
    let action = if applying { tr("Applying…") } else { tr("Checking…") };
    format!("{} {}", action, tr("Wait for it to finish, then try again."))
}

fn in_progress(name: &str, applying: bool) -> (String, Option<String>) {
    (olo_kit::tr!("Agent Settings on “{}”", name).to_string(), Some(wait_for_settings(applying)))
}

fn account_copy_busy(name: &str, status: &str) -> (String, Option<String>) {
    let title = olo_kit::tr!("Agent Settings on “{}”", name);
    let wait = olo_kit::words::tr("Wait for it to finish, then try again.");
    (format!("{title} · {status}\n{wait}"), None)
}

/// Account has locked its queue. A visible comparison and any write
/// already underway on this host take precedence over Copy.
pub(crate) fn before_account_copy(key: &str, instance: u64, visible: bool) -> Result<(), String> {
    let mut page = live();
    let Some(shown) = page.as_ref().filter(|s| s.matches(key, instance)) else { return Ok(()) };
    if shown.applying || (visible && shown.checking) {
        return Err(wait_for_settings(shown.applying));
    }
    if visible {
        return Err(olo_kit::words::tr("Close the agent settings comparison, then try again.").into());
    }
    // A client can request a comparison without subscribing. Retire
    // its plan and stop any read still waiting on the host.
    if let Some(mut old) = page.take() {
        old.abort();
    }
    Ok(())
}

/// Sample the host and install its page in the same order as host
/// replacement. A rename keeps the plan, a new destination does not.
pub fn open(hub: &Arc<RexHub>, key: &str, expected: Option<u64>) -> crate::asks::Went {
    let demo = crate::server::demo_mode();
    let (instance, inspect) = {
        let state = hub.state.lock().unwrap_or_else(|e| e.into_inner());
        let Some(host) = state.hosts.get(key).filter(|h| !h.is_local) else {
            return Err((olo_kit::tr!("No host “{}”", key).to_string(), None));
        };
        if expected.is_some_and(|id| host.host_instance_id != id) {
            return Err(crate::asks::account_changed());
        }
        let instance = host.host_instance_id;
        let copying = crate::account::settings_copy(key, instance);
        let mut page = live();
        if let Some(old) = page.as_ref().filter(|s| s.applying && !s.matches(key, instance)) {
            return Err(in_progress(&old.name, true));
        }
        if let Some(status) = copying {
            return Err(account_copy_busy(&host.label, status));
        }
        if demo {
            *page = Some(Shown { host_instance_id: instance, ..demo_shown(key, &host.label) });
            (instance, false)
        } else if let Some(shown) = page.as_mut().filter(|s| s.matches(key, instance)) {
            shown.name.clone_from(&host.label);
            shown.close_after_apply = false;
            (instance, false)
        } else {
            if let Some(old) = page.as_mut() {
                old.abort();
            }
            let remembered = state.carry_choices.iter().filter(|r| r.host == key).cloned().collect();
            *page = Some(Shown { key: key.to_owned(), host_instance_id: instance, name: host.label.clone(), remembered, ..Shown::default() });
            (instance, true)
        }
    };
    if inspect {
        return check(hub, key, instance).then_some(()).ok_or_else(crate::asks::account_changed);
    }
    crate::ui::carry_changed();
    Ok(())
}

/// Called under the hub lock before another host can open with this key.
pub(crate) fn retire(key: &str, instance: u64) -> bool {
    let mut page = live();
    let Some(mut old) = page.take_if(|s| s.matches(key, instance)) else { return false };
    old.abort();
    old.checking || old.applying
}

/// Read the target without copying the comparison or its files.
pub(crate) fn comparison() -> Option<(String, u64)> {
    live().as_ref().map(|s| (s.key.clone(), s.host_instance_id))
}

pub fn selected(key: &str) -> Option<u64> {
    live().as_ref().filter(|s| s.key == key).map(|s| s.host_instance_id)
}

pub fn blocked(key: &str, instance: u64, needs_plan: bool) -> Option<(String, Option<String>)> {
    let page = live();
    let shown = page.as_ref().filter(|s| s.matches(key, instance))?;
    if shown.applying || shown.checking {
        Some(in_progress(&shown.name, shown.applying))
    } else if needs_plan && shown.plan.is_none() {
        Some((olo_kit::words::tr("Check Again").into(), shown.error.clone()))
    } else {
        None
    }
}

fn keep_job(operation: u64, job: Option<tokio::task::AbortHandle>) {
    let Some(job) = job else { return };
    let mut page = live();
    if let Some(shown) = page.as_mut().filter(|s| s.operation == operation && (s.checking || s.applying)) {
        shown.job = Some(job);
    } else {
        job.abort();
    }
}

pub fn close() {
    let mut page = live();
    if let Some(mut old) = page.take_if(|s| !s.applying || crate::server::demo_mode()) {
        old.abort();
    } else if let Some(shown) = page.as_mut() {
        shown.close_after_apply = true;
    }
}

/// Change only the host whose controls the person used.
pub fn edit(key: &str, instance: u64, change: impl FnOnce(&mut Shown)) -> bool {
    let mut g = live();
    let Some(shown) = g.as_mut().filter(|s| s.matches(key, instance)) else { return false };
    change(shown);
    drop(g);
    crate::ui::carry_changed();
    true
}

impl Shown {
    /// Apply `choice` to every item id in `ids` (skipping `Merge` for items that cannot merge)
    /// and mark each touched conflict as decided.
    pub fn set_choices_for(&mut self, ids: &[String], choice: Choice) {
        let Some(plan) = &self.plan else { return };
        for id in ids {
            if let Some(item) = plan.items.iter().find(|it| it.id == *id) {
                if choice == Choice::Merge && !item.can_merge {
                    continue;
                }
                self.choices.insert(id.clone(), choice);
                self.decided.insert(id.clone());
            }
        }
        self.applied_note = None;
    }

    /// Set the `Remember` toggle for every item id in `ids`.
    pub fn set_remember_for(&mut self, ids: &[String], remember: bool) {
        for id in ids {
            self.remember.insert(id.clone(), remember);
            if remember {
                self.decided.insert(id.clone());
            }
        }
        self.applied_note = None;
    }
}

/// Apply a structured agent choice batch to the current open Carry state.
pub fn apply_agent_batch(key: &str, instance: u64, batch: &AgentChoiceBatch) -> bool {
    if batch.host_instance_id != 0 && batch.host_instance_id != instance {
        return false;
    }
    let mut g = live();
    let Some(shown) = g.as_mut().filter(|s| s.matches(key, instance)) else { return false };
    if shown.applying || shown.checking {
        return false;
    }
    let Some(plan) = &shown.plan else { return false };
    for spec in &batch.items {
        if let Some(item) = plan.items.iter().find(|it| it.id == spec.id) {
            let ch = if spec.choice == Choice::Merge && !item.can_merge { Choice::TakeDesktop } else { spec.choice };
            shown.choices.insert(spec.id.clone(), ch);
            shown.decided.insert(spec.id.clone());
            if let Some(rem) = spec.remember {
                shown.remember.insert(spec.id.clone(), rem);
            }
        }
    }
    shown.applied_note = None;
    drop(g);
    crate::ui::carry_changed();
    true
}

/// Re-inspect the current host's agent settings differences over SSH.
pub fn check(hub: &Arc<RexHub>, expected: &str, instance: u64) -> bool {
    let operation = {
        let mut g = live();
        let Some(shown) = g.as_mut().filter(|s| s.matches(expected, instance)) else { return false };
        if shown.checking || shown.applying || crate::server::demo_mode() {
            return true;
        }
        shown.checking = true;
        shown.error = None;
        shown.begin()
    };
    crate::ui::carry_changed();
    let again = hub.clone();
    let job = hub.inspect_carry_plan(expected, instance, move |res| inspected(&again, operation, res));
    keep_job(operation, job);
    true
}

/// Publish the summary and the comparison together. A cancelled read
/// must not change either one after reopening the same host.
fn inspected(hub: &RexHub, operation: u64, result: Result<Plan, String>) -> bool {
    // Building the summary can merge files. Keep it outside the hub lock.
    let result = result.map(|plan| (plan.summary(), plan));
    let mut state = hub.state.lock().unwrap_or_else(|e| e.into_inner());
    let mut page = live();
    let Some(shown) = page.as_mut().filter(|s| s.operation == operation && s.checking) else { return false };
    let Some(host) = state.hosts.get_mut(&shown.key).filter(|h| h.host_instance_id == shown.host_instance_id) else { return false };
    shown.job = None;
    match result {
        Ok((summary, plan)) => {
            host.publish_carried(Some(summary));
            let remembered = state.carry_choices.iter().filter(|r| r.host == shown.key).cloned().collect();
            drop(state);
            install_plan(shown, plan, remembered);
        }
        Err(why) => {
            host.publish_carried(None);
            drop(state);
            // The host or its remembered choices may have changed since
            // the last comparison. Never apply that earlier plan.
            shown.invalidate_plan();
            shown.checking = false;
            shown.error = Some(why);
        }
    }
    drop(page);
    crate::ui::carry_changed();
    true
}

/// Apply the current choices and save the Remember settings on this host.
pub fn apply(hub: &Arc<RexHub>, expected: &str, instance: u64) -> bool {
    if crate::server::demo_mode() {
        return edit(expected, instance, |shown| shown.applied_note = Some("Updated 4 files  ·  Remembered 1 new choice".into()));
    }
    let (key, operation, to_write, edits) = {
        let mut g = live();
        let Some(shown) = g.as_mut().filter(|s| s.matches(expected, instance)) else { return false };
        if shown.checking || shown.applying {
            return true;
        }
        let Some(plan) = shown.plan.as_ref() else { return false };
        let edits = shown.remember_edits();
        let files = plan.apply(&shown.choices);
        if files.is_empty() && edits.is_empty() {
            return true;
        }
        shown.applying = true;
        shown.error = None;
        shown.applied_note = None;
        (shown.key.clone(), shown.begin(), files, edits)
    };
    crate::ui::carry_changed();

    // Persist Remember edits first so the subsequent re-check honors them immediately.
    let saved_count = edits.iter().filter(|(_, v)| v.is_some()).count();
    if !edits.is_empty() && !hub.update_carry_choices(&key, instance, edits) {
        return false;
    }
    let written_files = to_write.len();
    let hub_cb = hub.clone();
    let job = hub.apply_carry_files(&key, instance, to_write, move |res| {
        let result = res.map(|()| match (written_files, saved_count) {
            (0, n) if n > 0 => olo_kit::words::count(n as u64, "Remembered 1 new choice", "Remembered {n} new choices"),
            (f, 0) => olo_kit::words::count(f as u64, "Updated 1 file", "Updated {n} files"),
            (f, n) => {
                format!("{}  ·  {}", olo_kit::words::count(f as u64, "Updated 1 file", "Updated {n} files"), olo_kit::words::count(n as u64, "Remembered 1 new choice", "Remembered {n} new choices"))
            }
        });
        applied(&hub_cb, operation, result);
    });
    keep_job(operation, job);
    true
}

fn applied(hub: &Arc<RexHub>, operation: u64, result: Result<String, String>) {
    let again = {
        let mut page = live();
        let Some(shown) = page.as_mut().filter(|s| s.operation == operation && s.applying) else { return };
        if shown.close_after_apply {
            *page = None;
            drop(page);
            crate::ui::carry_changed();
            return;
        }
        shown.job = None;
        shown.applying = false;
        // A failed transfer may already have written some files.
        // Compare again before accepting another Apply.
        shown.invalidate_plan();
        match result {
            Ok(note) => {
                shown.applied_note = Some(note);
                Some((shown.key.clone(), shown.host_instance_id))
            }
            Err(why) => {
                shown.error = Some(why);
                None
            }
        }
    };
    crate::ui::carry_changed();
    if let Some((key, instance)) = again {
        check(hub, &key, instance);
    }
}

pub fn forget_from_page(hub: &Arc<RexHub>, key: &str, instance: u64, items: Option<&[String]>) -> bool {
    selected(key) == Some(instance) && forget_for(hub, key, instance, items)
}

/// Forget the selected items on this host, or all of them if none were specified.
pub fn forget(hub: &Arc<RexHub>, host_key: &str, items: Option<&[String]>) -> crate::asks::Went {
    let instance = {
        let st = hub.state.lock().unwrap_or_else(|e| e.into_inner());
        let host = st.hosts.get(host_key).ok_or_else(crate::asks::account_changed)?;
        if let Some(status) = crate::account::settings_copy(host_key, host.host_instance_id) {
            return Err(account_copy_busy(&host.label, status));
        }
        host.host_instance_id
    };
    if let Some(why) = blocked(host_key, instance, false) {
        return Err(why);
    }
    forget_for(hub, host_key, instance, items).then_some(()).ok_or_else(crate::asks::account_changed)
}

fn forget_for(hub: &Arc<RexHub>, host_key: &str, instance: u64, items: Option<&[String]>) -> bool {
    let key = host_key.to_owned();
    if crate::server::demo_mode() {
        let mut g = live();
        if let Some(shown) = g.as_mut().filter(|s| s.matches(&key, instance)) {
            match items {
                Some(ids) => shown.remembered.retain(|r| !ids.contains(&r.item)),
                None => shown.remembered.clear(),
            }
        }
        drop(g);
        crate::ui::carry_changed();
        return true;
    }
    if !hub.forget_carry_choices(&key, instance, items) {
        return false;
    }
    let updated = hub.carry_choices_for(&key);
    let is_open = {
        let mut g = live();
        if let Some(shown) = g.as_mut().filter(|s| s.matches(&key, instance)) {
            shown.remembered = updated;
            shown.applied_note = None;
            true
        } else {
            false
        }
    };
    hub.ask_account_for(&key, Some(instance), crate::ui::account_changed);
    if is_open {
        check(hub, &key, instance);
    } else {
        crate::ui::carry_changed();
    }
    true
}

/// Sync remembered list if desktop settings changed externally while open.
pub fn sync_remembered(hub: &RexHub) {
    if crate::server::demo_mode() {
        return;
    }
    // Hub state comes before the page lock during retirement.
    let Some((key, instance)) = comparison() else { return };
    let latest = hub.carry_choices_for(&key);
    let mut g = live();
    let Some(shown) = g.as_mut().filter(|s| s.matches(&key, instance)) else { return };
    if shown.remembered != latest {
        shown.remembered = latest;
        drop(g);
        crate::ui::carry_changed();
    }
}

/// Demo state for headless visual QA (`OLO_REX_DEMO_CARRY=1|multi|new-multi|json|long|tall|merged|remembered|empty`).
/// All states share one internally consistent dataset matching Account (`4 conflicts · 2 new`, 6 same, 3 remembered -> 4 remembered after Apply updating 4 files).
pub fn demo_shown(key: &str, name: &str) -> Shown {
    let mode = crate::asks::demo_stage("OLO_REX_DEMO_CARRY").unwrap_or_default();
    let remembered = vec![
        Remembered { host: key.to_owned(), item: ".claude/settings.json::theme".into(), choice: Choice::KeepHost },
        Remembered { host: key.to_owned(), item: ".claude/settings.json::permissions.allow".into(), choice: Choice::Merge },
        Remembered { host: key.to_owned(), item: ".codex/config.toml::model".into(), choice: Choice::TakeDesktop },
    ];
    if mode == "empty" {
        let mut after_rem = remembered;
        after_rem.push(Remembered { host: key.to_owned(), item: ".claude/commands/ship.md".into(), choice: Choice::KeepHost });
        return Shown {
            key: key.to_owned(),
            name: name.to_owned(),
            plan: Some(Plan { home: "/home/you".into(), same_files: 11, remembered_total: after_rem.len(), ..Plan::default() }),
            remembered: after_rem,
            applied_note: Some("Updated 4 files  ·  Remembered 1 new choice".into()),
            ..Shown::default()
        };
    }
    let long_style_here = if mode == "long" {
        "## Style\n- Keep functions small and readable across every module in this workspace.\n- Build Rust crates with jato (never raw cargo when jato is available on the host, so every worktree and target shares warm build artifacts cleanly).\n- Measure every UI change at 1×, 1.5× and 2×."
    } else if mode == "tall" {
        "## Style\n- Keep functions small and readable.\n- Build Rust crates with jato.\n- Measure every UI change at 1×, 1.5× and 2×.\n- Keep colors from the theme palette.\n- Keep spacing from kit metrics.\n- Never block the UI thread on I/O.\n- Stream long results with progress.\n- Test headless with tsession.\n- Keep scratch files under /var/tmp.\n- Prefer native Rust crates over shelling out.\n- Document new kit widgets in HACKING.md.\n- Keep window state across in-place reloads.\n- Run ui-lint on every layout change."
    } else {
        "## Style\n- Keep functions small and readable.\n- Build Rust crates with jato.\n- Measure every UI change at 1×, 1.5× and 2×."
    };
    let items = vec![
        DiffItem {
            id: ".claude/settings.json::permissions.allow".into(),
            file: ".claude/settings.json".into(),
            item: "permissions.allow".into(),
            kind: DiffKind::Conflict,
            can_merge: true,
            here: "[\n  \"Bash(jato build *)\",\n  \"Bash(jato test *)\",\n  \"Bash(git status)\"\n]".into(),
            there: Some("[\n  \"Bash(jato test *)\",\n  \"Bash(podman build *)\",\n  \"Bash(systemctl --user *)\"\n]".into()),
            merged_preview: Some("[\n  \"Bash(jato build *)\",\n  \"Bash(jato test *)\",\n  \"Bash(git status)\",\n  \"Bash(podman build *)\",\n  \"Bash(systemctl --user *)\"\n]".into()),
            remembered: Some(Choice::Merge),
            resolved_same: false,
        },
        DiffItem {
            id: ".claude/settings.json::model".into(),
            file: ".claude/settings.json".into(),
            item: "model".into(),
            kind: DiffKind::Conflict,
            can_merge: false,
            here: "\"opus-5.5\"".into(),
            there: Some("\"sonnet-4.5\"".into()),
            merged_preview: None,
            remembered: None,
            resolved_same: false,
        },
        DiffItem {
            id: ".codex/config.toml::mcp_servers.docs".into(),
            file: ".codex/config.toml".into(),
            item: "mcp_servers.docs".into(),
            kind: DiffKind::Conflict,
            can_merge: true,
            here: "[docs]\nurl = \"https://docs.example/v2/mcp\"\ntimeout_secs = 30".into(),
            there: Some("[docs]\nurl = \"https://docs.example/v1/mcp\"\nregion = \"eu-west\"".into()),
            merged_preview: Some("[docs]\nurl = \"https://docs.example/v2/mcp\"\nregion = \"eu-west\"\ntimeout_secs = 30".into()),
            remembered: None,
            resolved_same: false,
        },
        DiffItem {
            id: ".claude/CLAUDE.md::## Style".into(),
            file: ".claude/CLAUDE.md".into(),
            item: "## Style".into(),
            kind: DiffKind::Conflict,
            can_merge: true,
            here: long_style_here.into(),
            there: Some("## Style\n- Keep functions small and readable.\n- This server runs Fedora 44 with Podman.".into()),
            merged_preview: Some(format!("{long_style_here}\n- This server runs Fedora 44 with Podman.")),
            remembered: None,
            resolved_same: false,
        },
        DiffItem {
            id: ".claude/commands/ship.md".into(),
            file: ".claude/commands/ship.md".into(),
            item: String::new(),
            kind: DiffKind::Conflict,
            can_merge: false,
            here: "Run tests, build release, push, and publish GitHub release.".into(),
            there: Some("Run staging deploy script and tag release.".into()),
            merged_preview: None,
            remembered: None,
            resolved_same: false,
        },
        DiffItem {
            id: ".claude/skills/jato/SKILL.md".into(),
            file: ".claude/skills/jato/SKILL.md".into(),
            item: String::new(),
            kind: DiffKind::New,
            can_merge: false,
            here: "---\nname: jato\ndescription: Use Jato for Rust Cargo builds.\n---".into(),
            there: None,
            merged_preview: None,
            remembered: None,
            resolved_same: false,
        },
        DiffItem {
            id: ".codex/config.toml::approval_policy".into(),
            file: ".codex/config.toml".into(),
            item: "approval_policy".into(),
            kind: DiffKind::New,
            can_merge: false,
            here: "approval_policy = \"on-request\"".into(),
            there: None,
            merged_preview: None,
            remembered: None,
            resolved_same: false,
        },
    ];
    let demo_files = vec![
        olo_rex_client::carry::File {
            path: ".claude/settings.json".into(),
            bytes: br#"{"model":"opus-5.5","permissions":{"allow":["Bash(jato build *)","Bash(jato test *)","Bash(git status)"]}}"#.to_vec(),
            runs: false,
            taken_back: None,
        },
        olo_rex_client::carry::File {
            path: ".codex/config.toml".into(),
            bytes: b"[mcp_servers.docs]\nurl = \"https://docs.example/v2/mcp\"\ntimeout_secs = 30\napproval_policy = \"on-request\"\n".to_vec(),
            runs: false,
            taken_back: None,
        },
        olo_rex_client::carry::File { path: ".claude/CLAUDE.md".into(), bytes: format!("{long_style_here}\n").into_bytes(), runs: false, taken_back: None },
        olo_rex_client::carry::File { path: ".claude/commands/ship.md".into(), bytes: b"Run tests, build release, push, and publish GitHub release.\n".to_vec(), runs: false, taken_back: None },
        olo_rex_client::carry::File {
            path: ".claude/skills/jato/SKILL.md".into(),
            bytes: b"---\nname: jato\ndescription: Use Jato for Rust Cargo builds.\n---\n".to_vec(),
            runs: false,
            taken_back: None,
        },
    ];
    let mut remote_files = HashMap::new();
    remote_files.insert(".claude/settings.json".into(), br#"{"model":"sonnet-4.5","permissions":{"allow":["Bash(jato test *)","Bash(podman build *)","Bash(systemctl --user *)"]}}"#.to_vec());
    remote_files.insert(".codex/config.toml".into(), b"[mcp_servers.docs]\nurl = \"https://docs.example/v1/mcp\"\nregion = \"eu-west\"\n".to_vec());
    remote_files.insert(".claude/CLAUDE.md".into(), b"## Style\n- Keep functions small and readable.\n- This server runs Fedora 44 with Podman.\n".to_vec());
    remote_files.insert(".claude/commands/ship.md".into(), b"Run staging deploy script and tag release.\n".to_vec());
    let plan = Plan { home: "/home/you".into(), files: demo_files, remote_files, items, same_files: 6, remembered_total: remembered.len(), ..Plan::default() };
    let demo_selection = match mode.as_str() {
        "multi" => Some(vec![0, 1, 2]),
        "new-multi" => Some(vec![4, 5]),
        "json" => Some(vec![2]),
        "remembered" => Some(vec![1]),
        _ => None,
    };
    let mut shown = Shown { key: key.to_owned(), name: name.to_owned(), tab: usize::from(mode == "remembered"), preview_result: mode == "merged", demo_selection, ..Shown::default() };
    install_plan(&mut shown, plan, remembered);
    // 2 of 4 conflicts explicitly decided (model = Copy, ship.md = Skip + Remember);
    // the other 2 conflicts (## Style, mcp_servers.docs) show suggested Merge in secondary ink.
    shown.choices.insert(".claude/settings.json::model".into(), Choice::TakeDesktop);
    shown.decided.insert(".claude/settings.json::model".into());
    shown.choices.insert(".claude/commands/ship.md".into(), Choice::KeepHost);
    shown.decided.insert(".claude/commands/ship.md".into());
    shown.remember.insert(".claude/commands/ship.md".into(), true);
    shown
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{asks, hub::HostRuntime};
    use olo_rex_panels::carry::CarryAsk;

    #[test]
    fn only_a_pending_read_can_give_way_to_another_host() {
        let _turn = crate::account::tests::turn();
        let hub = RexHub::test_offline(|_| {});
        for key in ["first", "second"] {
            hub.state.lock().unwrap().hosts.insert(key.to_owned(), HostRuntime::test_connected(key, HashMap::new()));
        }
        // Hold the two completions at the transport boundary. The test
        // hosts have no endpoint, so no files or settings can be sent.
        let hold = |write: bool| {
            let mut page = live();
            let shown = page.as_mut().unwrap();
            shown.applying = write;
            shown.checking = !write;
            shown.begin()
        };
        let first = || asks::show_carry(&hub, Some("first")).unwrap();
        first();
        let old = hold(false);
        let reader = hub.rt.spawn(std::future::pending::<()>());
        keep_job(old, Some(reader.abort_handle()));
        asks::show_carry(&hub, Some("second")).unwrap();
        hub.rt.block_on(async {
            let joined = tokio::time::timeout(std::time::Duration::from_secs(3), reader).await.expect("superseded comparison kept running");
            assert!(joined.unwrap_err().is_cancelled());
        });
        first();
        let fresh = hold(false);
        let late = demo_shown("first", "First").plan.unwrap();
        inspected(&hub, old, Ok(late));
        assert!(current().unwrap().checking);
        assert!(hub.state.lock().unwrap().hosts["first"].carried.is_none());
        inspected(&hub, fresh, Ok(demo_shown("first", "First").plan.unwrap()));
        assert!(!current().unwrap().checking);
        assert!(current().unwrap().page().can_apply());

        let instance = selected("first").unwrap();
        // Check Again fails on this disconnected host. The old comparison
        // must stop accepting Apply, including actions queued before it failed.
        asks::carry_ask(&hub, "first", instance, CarryAsk::Check).unwrap();
        let page = current().unwrap().page();
        assert!(page.error.is_some() && page.plan.is_none() && !page.can_apply());
        assert!(hub.state.lock().unwrap().host_stands("first").unwrap().carried.is_none());
        assert!(asks::carry_ask(&hub, "first", instance, CarryAsk::Apply).is_err());
        assert!(inspected(&hub, hold(false), Ok(Plan::default())));

        let write = hold(true);
        let failure = asks::show_carry(&hub, Some("second")).unwrap_err();
        assert!(failure.0.contains("first") && failure.1.is_some());
        assert!(asks::carry_ask(&hub, "first", instance, CarryAsk::Apply).is_err());
        // The Account window must not start a second copy while the
        // reviewed settings are being written. Its row offers Try Again.
        assert!(asks::show_account(&hub, Some("first")));
        let copy = crate::account::Item::Carry;
        assert!(crate::account::run_on(&hub, &[copy], "first", instance));
        let account = crate::account::current().unwrap();
        assert_eq!(account.failed(copy), failure.1.as_deref());
        assert!(!account.busy());
        crate::account::close();

        close();
        assert!(current().unwrap().applying);
        first();
        applied(&hub, write, Err("Interrupted".into()));
        assert_eq!(current().unwrap().error.as_deref(), Some("Interrupted"));
        assert!(current().unwrap().plan.is_none());
        assert!(asks::carry_ask(&hub, "first", instance, CarryAsk::Apply).is_err());
        asks::show_carry(&hub, Some("second")).unwrap();
        assert_eq!(current().unwrap().key, "second");

        // No client follows this read. Copy can take its place even
        // while the comparison is waiting on the host.
        let hidden = hold(false);
        let read = hub.rt.spawn(std::future::pending::<()>());
        keep_job(hidden, Some(read.abort_handle()));
        assert!(asks::show_account(&hub, Some("second")));
        assert!(crate::account::run_on(&hub, &[copy], "second", selected("second").unwrap()));
        assert!(current().is_none());
        hub.rt.block_on(async {
            let ended = tokio::time::timeout(std::time::Duration::from_secs(3), read).await.expect("unobserved comparison kept running");
            assert!(ended.unwrap_err().is_cancelled());
        });
        crate::account::close();
        asks::show_carry(&hub, Some("second")).unwrap();
        let last = hold(true);
        close();
        applied(&hub, last, Ok("Copied".into()));
        assert!(current().is_none(), "the last viewer left while Apply was running");
    }
}
