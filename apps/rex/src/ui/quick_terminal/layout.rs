//! Only the presentation crosses into OTalk. The tab and its host stay here.

use super::*;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
enum SizeChoice {
    Small,
    Medium,
    Large,
    Percent,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Layout {
    display: Display,
    edge: Edge,
    colors: Appearance,
    controls: Chrome,
    hide: bool,
    sizing: SizeChoice,
    width: u8,
    height: u8,
}

impl Layout {
    fn read(p: &Preferences) -> Self {
        let sizing = match (p.proportion, p.size) {
            (Some(_), _) => SizeChoice::Percent,
            (None, Some((560, 280))) => SizeChoice::Small,
            (None, Some((1080, 600))) => SizeChoice::Large,
            _ => SizeChoice::Medium,
        };
        let (width, height) = p.proportion.unwrap_or((70, 50));
        Self { display: p.display, edge: p.edge, colors: p.appearance, controls: p.chrome, hide: p.hide_on_blur, sizing, width, height }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Edit {
    before: Layout,
    after: Layout,
}

impl Edit {
    fn apply(&self, p: &mut Preferences) -> Result<(), &'static str> {
        if Layout::read(p) != self.before {
            return Err("Quick Terminal settings changed. Revert before trying again.");
        }
        let next = self.after;
        if !(10..=100).contains(&next.width) || !(10..=100).contains(&next.height) || (next.sizing != SizeChoice::Percent && (next.width, next.height) != (70, 50)) {
            return Err("Choose a width and height from 10% to 100%.");
        }
        p.edge = next.edge;
        p.display = next.display;
        p.appearance = next.colors;
        p.chrome = next.controls;
        p.hide_on_blur = next.hide;
        p.proportion = (next.sizing == SizeChoice::Percent).then_some((next.width, next.height));
        if next.sizing != self.before.sizing {
            p.size = match next.sizing {
                SizeChoice::Small => Some((560, 280)),
                SizeChoice::Large => Some((1080, 600)),
                _ => None,
            };
        }
        Ok(())
    }
}

// Tab transfers and the context menu use this writer too. Keep the
// window’s lock free during I/O and recheck the layout before installing it.
fn commit(dir: &Path, choices: &RwLock<Preferences>, edit: Edit) -> Result<(), &'static str> {
    let _guard = WRITER.lock().unwrap_or_else(|e| e.into_inner());
    let mut candidate = choices.read().unwrap_or_else(|e| e.into_inner()).clone();
    edit.apply(&mut candidate)?;
    let write = |p: &Preferences| write_preferences(dir, p).map_err(|_| "Couldn’t save Quick Terminal settings.");
    write(&candidate)?;
    let mut current = choices.write().unwrap_or_else(|e| e.into_inner());
    let result = edit.apply(&mut current);
    if result.is_err() || current.target != candidate.target {
        let latest = current.clone();
        drop(current);
        write(&latest)?;
    }
    result
}

pub(in crate::ui) fn submit(source: WinId, data: &str) -> Result<(), String> {
    let dir = crate::alternate::profile().ok_or("Open this tab in the OTalk client.")?;
    let edit: Edit = (data.len() <= 1024).then(|| serde_json::from_str(data).ok()).flatten().ok_or_else(|| olo_kit::words::tr("Check the Quick Terminal settings."))?;
    the_hub().rt.spawn_blocking(move || {
        if let Err(reason) = commit(dir, &CHOICES, edit) {
            Feedback::start(source).problem("Quick Terminal", olo_kit::words::tr(reason));
        }
        broadcast_to_role(WinRole::Workspace, || WinMsg::Redraw);
    });
    Ok(())
}

impl Preferences {
    // Wayland reports the actual output after it places the surface. The
    // pointer and active window can be on displays of different sizes.
    fn dimensions(&self, output: (f32, f32)) -> (f32, f32) {
        let fixed = self.size.unwrap_or((880, 380));
        let axis = |points: f32, minimum: f32, fallback: u16, percent: Option<u8>| {
            let requested = percent.map_or(f32::from(fallback), |n| (points * f32::from(n) / 100.).round());
            requested.max(minimum).min(points)
        };
        (axis(output.0, 320., fixed.0, self.proportion.map(|p| p.0)), axis(output.1, 220., fixed.1, self.proportion.map(|p| p.1)))
    }
}

fn working_label(profile: &olo_protocol::KeyboardProfile) -> String {
    use olo_protocol::shortcuts::{QUICK_TERMINAL, working_keys};
    olo_protocol::Keys::labels_in(&working_keys(QUICK_TERMINAL, profile), profile)
}

pub(in crate::ui) fn shortcut() -> Option<String> {
    crate::alternate::desktop_profile().then(|| working_label(&olo_kit_base::keys::profile()))
}

// A command or the keyboard layout can prevent a saved key from working.
// Keep its assignment and leave it off the menu until the conflict clears.
fn key_event(profile: &olo_protocol::KeyboardProfile, label: &str) -> String {
    if label.is_empty() && profile.shortcuts.get(olo_protocol::shortcuts::QUICK_TERMINAL).is_some_and(|keys| !keys.is_empty()) { "quick-key-unavailable".into() } else { format!("quick-key:{label}") }
}

#[derive(Default)]
pub(in crate::ui) struct Watch {
    key_generation: Option<u64>,
    shortcut: Option<String>,
    reported: Option<Layout>,
    placed: Option<(Edge, f32, f32)>,
}

impl Watch {
    pub(in crate::ui) fn report(&mut self, quick: bool, cx: &mut olo_kit::Cx<RexWindow>) {
        let settings = CHOICES.read().unwrap_or_else(|e| e.into_inner());
        let layout = Layout::read(&settings);
        let points = cx
            .display_bounds()
            .filter(|_| quick && settings.edge != Edge::Free && cx.is_shell_surface())
            .filter(|bounds| bounds.size.width > px(0.) && bounds.size.height > px(0.))
            .map(|bounds| settings.dimensions((bounds.size.width.into(), bounds.size.height.into())));
        drop(settings);
        if self.reported.replace(layout) != Some(layout) {
            cx.emit(format!("quick:{}", serde_json::to_string(&layout).expect("fixed Quick Terminal layout")));
        }
        let generation = olo_kit_base::keys::generation();
        if self.key_generation.replace(generation) != Some(generation) {
            let event = crate::alternate::desktop_profile().then(|| {
                let profile = olo_kit_base::keys::profile();
                key_event(&profile, &working_label(&profile))
            });
            if self.shortcut != event {
                self.shortcut.clone_from(&event);
                cx.emit(event.unwrap_or_else(|| "quick-key-off".to_owned()));
            }
        }
        if let Some((width, height)) = points {
            let placement = (layout.edge, width, height);
            if self.placed.replace(placement) != Some(placement) {
                cx.set_layer_place(layout.edge.anchor(), 0);
                let size = olo_kit::size(px(width), px(height));
                if cx.viewport_size() != size {
                    cx.resize_window(size);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests;
