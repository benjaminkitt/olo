use std::{collections::BTreeMap, sync::LazyLock};

use olo_theme::Palette;

/// OTalk color roles in the same RGBA byte order as Color literals.
pub fn theme_colors(p: &Palette) -> BTreeMap<String, u32> {
    let roles = [
        ("text", p.panel_text),
        ("text2", p.control_text),
        ("text3", p.shadow),
        ("accent", p.keyboard_navigation),
        ("on_accent", p.list_selected_item_text),
        ("pane", p.panel_background),
        ("raised", p.control_background),
        ("sunken", p.document_background),
        ("side", p.list_background),
        ("line", p.control_border),
        ("hover", p.control_highlight),
        ("chosen", p.list_selected_background),
        ("good", p.success),
        ("warn", p.warning),
        ("bad", p.failure),
    ];
    roles.into_iter().map(|(role, rgba)| (role.to_owned(), u32::from_be_bytes(rgba))).collect()
}

pub(crate) fn default_color(dark: bool, role: &str) -> Option<u32> {
    // Initializers can run before the window supplies its palette.
    static LIGHT: LazyLock<BTreeMap<String, u32>> = LazyLock::new(|| theme_colors(&Palette::light()));
    static DARK: LazyLock<BTreeMap<String, u32>> = LazyLock::new(|| theme_colors(&Palette::dark()));
    let colors = if dark { &DARK } else { &LIGHT };
    colors.get(role).copied()
}

#[cfg(test)]
mod tests {
    use std::{fmt::Write, sync::Arc};

    use otalk_lang::{Inputs, compile, library::library, types::Type};

    use super::*;
    use crate::{Runtime, text::hex};

    fn runtime(checks: &str) -> Runtime {
        let mut swatches = String::new();
        for entry in &library().entries {
            if entry.result == Type::Color
                && let Some(role) = entry.key.strip_prefix("theme.")
            {
                writeln!(swatches, "Text(theme.{role}.hex, name: \"{role}\")").unwrap();
            }
        }
        let app = r#"app Swatches {
            state initialPane = theme.pane
            view {
                Playfield(16, 16) {
                    Sprite("tile", 0, 0, 16, 16, pixels: ["01"], palette: [theme.pane, theme.text])
                }
                // COLORS
            }
        }"#
        .replace("// COLORS", &swatches);
        let program = compile(Inputs { app: &app, checks, ..Default::default() }).unwrap_or_else(|e| panic!("{}", e.show()));
        Runtime::new(Arc::new(program)).unwrap()
    }

    #[test]
    fn saved_checks_can_switch_every_color_role_without_a_window() {
        let mut checks = String::from("check colors \"Window colors\" {\n");
        for (dark, p) in [(false, Palette::light()), (true, Palette::dark()), (false, Palette::light())] {
            writeln!(checks, "dark({dark})").unwrap();
            let expected = theme_colors(&p);
            for (role, color) in expected {
                writeln!(checks, "expect screen.text(\"{role}\") == \"{}\"", hex(color)).unwrap();
            }
        }
        checks.push('}');
        runtime(&checks).run_check(0).unwrap();
    }

    #[test]
    fn a_preview_uses_the_supplied_colors_before_the_defaults() {
        let mut r = runtime("");
        let light = Palette::light();
        assert_eq!(r.state()["initialPane"], hex(u32::from_be_bytes(light.panel_background)));
        let view = r.render(640., 360.).unwrap();
        assert_eq!(view.nodes[0].children[0].props["palette"][0], r.state()["initialPane"]);

        let mut dark = Palette::dark();
        dark.panel_background = [1, 2, 3, 4];
        let mut colors = theme_colors(&dark);
        colors.remove("text");
        r.set_theme(true, colors);
        let view = r.render(640., 360.).unwrap();
        let palette = &view.nodes[0].children[0].props["palette"];
        assert_eq!(palette[0], "#01020304");
        assert_eq!(palette[1], hex(u32::from_be_bytes(dark.panel_text)));
        assert_eq!(r.vm.theme("unknown").unwrap_err().say, "The window has no color for unknown.");
    }
}
