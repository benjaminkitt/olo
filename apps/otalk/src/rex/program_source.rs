//! A single OTalk file shown beside a terminal. The source can describe
//! controls and change its own state. The workspace owns the connection.

use std::{
    collections::BTreeMap,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

use anyhow::{Context, Result, bail, ensure};
use otalk_lang::{
    Compiler, Inputs, Program, Span as SourceSpan,
    ast::{ExprKind, Part, Sort},
    bindings::Control,
    emit::Op,
    files, library,
};
use serde_json::Value;

#[cfg(test)]
mod tests;

type Pictures = BTreeMap<String, Vec<u8>>;

/// Call on the publishing worker. Only a previously displayed panel can
/// supply saved state. The kit starts the VM on its own window worker.
pub(super) fn build(source: &str, assets: &Pictures, cancel: Arc<AtomicBool>, saved: Option<Value>) -> Result<otalk_kit::Desktop> {
    ensure!(assets.len() <= 16, "Supply at most 16 PNG pictures.");
    let mut remaining = 1_usize << 20;
    for data in assets.values() {
        ensure!(data.len() <= remaining, "Supply at most 1 MiB of PNG files in total.");
        remaining -= data.len();
    }
    let program = compile(source, assets, &cancel)?;
    if let Some(state) = &saved {
        check_saved(&program, state)?;
    }
    let fixture = otalk_check::Fixture::default();
    let clock = fixture.clock;
    otalk_kit::Desktop::cancellable("olo.otalk.preview.pane", "Preview", move |stop| runtime(program.clone(), &fixture, stop, saved.as_ref())).clock(clock).preview_assets(assets, &cancel)
}

fn runtime(program: Arc<Program>, fixture: &otalk_check::Fixture, stop: Arc<AtomicBool>, saved: Option<&Value>) -> Result<otalk_sandbox::Runtime> {
    let (mut vm, _) = crate::new_app::preview_runtime(program, fixture, stop)?;
    vm.set_limits(otalk_runtime::Limits { steps: 500_000, bytes: 8 << 20, items: 32_768, jobs: 0, depth: 64, nodes: 2048 });
    if let Some(state) = saved {
        vm.restore_window(state).context("The replacement could not use the previous panel’s state.")?;
    }
    Ok(vm)
}

fn check_saved(program: &Program, state: &Value) -> Result<()> {
    let meta = state["$otalk"].as_object().context("The panel needs a typed window snapshot.")?;
    ensure!(meta.len() == 3 && meta.get("version") == Some(&Value::from(otalk_runtime::WINDOW_FORMAT)), "Keep only the panel’s app, version and state slots.");
    ensure!(meta.get("app").and_then(Value::as_str) == Some(program.name.as_ref()), "State belongs to another app. Open a fresh panel.");
    let slots = meta.get("slots").and_then(Value::as_object).context("The panel’s state types are missing.")?;
    ensure!(
        state.as_object().is_some_and(|fields| fields.len() == slots.len() + 1)
            && slots.iter().all(|(key, slot)| key != "$otalk" && state.get(key).is_some() && slot["storage"] == "state" && slot["owner"].is_null() && slot["shape"].is_string()),
        "Restore only local state from the previous panel."
    );
    ensure!(serde_json::to_vec(state)?.len() <= 2 << 20, "The saved panel exceeds 2 MiB.");
    Ok(())
}

fn compile(source: &str, assets: &Pictures, cancel: &AtomicBool) -> Result<Arc<Program>> {
    ensure!(!cancel.load(Ordering::Acquire), "Opening the panel was cancelled.");
    ensure!(source.len() <= 128 << 10, "Keep the panel source within 128 KiB.");
    ensure!(!source.trim().is_empty() && files::split(source, files::APP).len() == 1, "Supply one OTalk file with an app and a view.");
    let end = Instant::now() + Duration::from_secs(3);
    let stopped = || cancel.load(Ordering::Acquire) || Instant::now() >= end;
    let result = Compiler::default().cancellable(Inputs { app: source, ..Inputs::default() }, stopped);
    ensure!(!cancel.load(Ordering::Acquire), "Opening the panel was cancelled.");
    ensure!(Instant::now() < end, "The panel took too long to compile. Try a smaller view.");
    let program = result.map_err(|failure| {
        let Some(first) = failure.problems.first() else { return anyhow::anyhow!("The panel did not compile.") };
        let at = source.floor_char_boundary(source.len().min(first.at.start as usize));
        let line = source[..at].bytes().filter(|c| *c == b'\n').count() + 1;
        let why = first.say.chars().filter(|c| !c.is_control()).take(256).collect::<String>();
        anyhow::anyhow!("Line {line}. {why}")
    })?;
    check(&program, assets)?;
    Ok(Arc::new(program))
}

fn check(program: &Program, assets: &Pictures) -> Result<()> {
    ensure!(program.needs.is_empty() && program.facts.accesses.is_empty(), "A panel cannot request permissions or use personal data.");
    ensure!(program.settings.is_empty() && program.keeps.is_empty(), "Use state for values that belong to this panel.");
    ensure!(program.brings.is_empty() && program.lenses.is_empty(), "Use local records and lists instead of shared data.");
    ensure!(program.opens.is_empty() && program.also.is_empty() && program.dependencies.is_empty() && program.offers.is_empty(), "A panel cannot open files or call other apps.");
    ensure!(program.ons.is_empty() && program.menus.is_none() && program.busy.is_none(), "Use control callbacks in the view. A panel cannot handle window events, shortcuts or timers.");
    ensure!(program.checks.is_empty(), "Send the app without its checks.");

    // Inspect every compiled body, including helpers and branches that
    // become visible only after an edit or a change of size.
    let library = library::library();
    ensure!(program.funcs.iter().all(|f| f.sort != Some(Sort::Task)), "Tasks cannot run in a panel.");
    for function in &program.funcs {
        for (&op, &at) in function.ops.iter().zip(&function.spans) {
            match op {
                Op::Element(i) => {
                    let used = &program.tables.elements[i as usize];
                    let element = &library.elements[used.element as usize];
                    ensure!(allowed(element.control), "{}. {} is unavailable in a terminal panel.", program.place(at.start as usize), element.name);
                    for &arg in &used.args {
                        let name = &element.args[arg as usize].name;
                        ensure!(!matches!(name.as_ref(), "secret" | "drag" | "drop"), "{}. Omit {name} from the panel.", program.place(at.start as usize));
                    }
                    if element.control == Control::Preview {
                        check_picture(program, at, assets)?;
                    }
                }
                Op::Lib(id, _) | Op::LibOn(id, _, _) => {
                    let call = &library.entries[id as usize];
                    // now, today and ago can schedule a redraw even without an on handler.
                    ensure!(
                        call.sort == Sort::Fn && call.permission.is_none() && !matches!(call.key.as_str(), "now" | "today" | "Time.ago" | "wake_time" | "keys.down" | "File.name"),
                        "{}. {} is unavailable in a terminal panel.",
                        program.place(at.start as usize),
                        call.key
                    );
                }
                Op::Offer(..) | Op::Start(_) | Op::Query(_) | Op::Add(..) | Op::Change(_) | Op::Delete(..) | Op::Given(_) | Op::Give(_) => {
                    bail!("{}. This operation needs a standalone app.", program.place(at.start as usize));
                }
                _ => {}
            }
        }
    }
    Ok(())
}

fn check_picture(program: &Program, at: SourceSpan, assets: &Pictures) -> Result<()> {
    let token = || {
        let ExprKind::Call(_, args, _) = otalk_lang::parse::parse_expr(at.of(&program.source)).ok()?.kind else { return None };
        let arg = args.into_iter().find(|a| a.name.as_deref().is_none_or(|n| n == "token"))?;
        let ExprKind::Text(parts) = arg.value.kind else { return None };
        let [Part::Plain(text)] = parts.as_slice() else { return None };
        Some(text.clone())
    };
    ensure!(token().is_some_and(|name| assets.contains_key(&name)), "{}. Give Preview the literal name of a supplied PNG, such as assets/progress.png.", program.place(at.start as usize));
    Ok(())
}

fn allowed(control: Control) -> bool {
    use Control::*;
    matches!(
        control,
        Panel
            | Section
            | Form
            | Labeled
            | FieldRow
            | Dashboard
            | Metric
            | Property
            | Toolbar
            | TabBar
            | ActionBar
            | Split
            | Workspace
            | Pane
            | Column
            | Row
            | Space
            | Line
            | Text
            | Rich
            | Span
            | Icon
            | Help
            | Problem
            | EmptyState
            | Preview
            | Button
            | Check
            | Switch
            | Choices
            | Field
            | Editor
            | Stepper
            | Slider
            | ToggleMatrix
            | ColorPicker
            | Keypad
            | Readout
            | Confirmation
            | Progress
            | Bar
            | ItemList
            | ListItem
            | Rows
            | Table
            | DataTable
            | Breakdown
            | Trend
            | DayTrack
            | CommandMenu
    )
}
