//! Resolve examples only while their page is open. Keep the full
//! palette and the command arguments inside the workspace.
use super::*;
use crate::settings::otalk::{self, SettingsModel};

#[derive(Default)]
pub(super) enum Samples {
    #[default]
    None,
    Colors(Arc<SettingsModel>, Arc<olo_theme::Palette>),
    Keys(u64, u64),
}

impl Guide {
    pub(in crate::ui) fn report_samples(&mut self, cx: &mut olo_kit::Cx<RexWindow>) {
        match self.mirror.shown {
            Some("styling") => {
                let settings = otalk::current();
                let look = theme::palette();
                if matches!(&self.samples, Samples::Colors(old, palette) if Arc::ptr_eq(old, &settings) && Arc::ptr_eq(palette, &look)) {
                    return;
                }
                let [[ink, paper], [dark_ink, dark_paper]] = settings.sample_colors(&look);
                self.samples = Samples::Colors(settings, look);
                let colors = json!({"lightInk": ink, "lightPaper": paper, "darkInk": dark_ink, "darkPaper": dark_paper});
                cx.emit(format!("setup-ink:{colors}"));
            }
            Some("finish") => {
                let keyboard = crate::alternate::keyboard_generation();
                let keys = {
                    let current = app();
                    let map = &current.keymap;
                    if matches!(self.samples, Samples::Keys(k, g) if k == keyboard && g == map.generation) {
                        return;
                    }
                    self.samples = Samples::Keys(keyboard, map.generation);
                    let profile = olo_kit_base::keys::profile();
                    let hint = |name| map.shortcut_label(name, &profile).unwrap_or_default();
                    json!({"palette": hint("client.palette.toggle"), "newWindow": hint("client.window.new")})
                };
                cx.emit(format!("setup-keys:{keys}"));
            }
            _ if !matches!(self.samples, Samples::None) => self.samples = Samples::None,
            _ => {}
        }
    }
}
