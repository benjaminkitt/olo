//! Sprite limits apply to the complete frame, including offscreen artwork.

use std::sync::Arc;

use otalk_lang::{Inputs, compile};
use otalk_runtime::{Runtime, Stop, View};

fn runtime(app: &str) -> Runtime {
    let p = compile(Inputs { app, ..Default::default() }).unwrap_or_else(|error| panic!("{}\n{app}", error.show()));
    Runtime::new(Arc::new(p)).unwrap()
}

fn scene(controls: &str) -> Result<View, Stop> {
    runtime(&format!("app Artwork {{ view {{ {controls} }} }}")).render(640., 360.)
}

fn field(children: &str) -> String {
    format!("Playfield(640, 360) {{ {children} }}")
}

#[test]
fn a_sprite_needs_a_playfield_and_a_playfield_only_contains_sprites() {
    let sprite = r#"Sprite("ring", 0, 0, 26, 26)"#;
    for bad in [sprite.into(), format!("Column {{ {sprite} }}"), field("Text(\"Start\")"), field("Column {}"), field(&field(sprite))] {
        let error = scene(&bad).expect_err("invalid playfield nesting");
        assert!(error.say.contains("Playfield"), "{error}");
        assert!(error.at.end > error.at.start);
    }
    assert_eq!(scene(&field(sprite)).unwrap().nodes[0].children[0].kind, "Sprite");
}

#[test]
fn artwork_requires_rectangular_rows_and_an_in_range_palette() {
    for args in [
        r#"pixels: ["0"]"#,
        "palette: [#abcdef]",
        "pixels: [], palette: [#abcdef]",
        r#"pixels: [""], palette: [#abcdef]"#,
        r#"pixels: ["."], palette: []"#,
        r#"pixels: ["00", "0"], palette: [#abcdef]"#,
        r#"pixels: ["..", "1."], palette: [#abcdef]"#,
        r#"pixels: ["G"], palette: filled(16, with: #abcdef)"#,
        r#"pixels: ["é"], palette: [#abcdef]"#,
        r#"pixels: [".".repeated(65)], palette: [#abcdef]"#,
        r#"pixels: filled(65, with: "."), palette: [#abcdef]"#,
        r#"pixels: ["0"], palette: filled(17, with: #abcdef)"#,
    ] {
        let error = scene(&field(&format!(r#"Sprite("badge", 0, 0, 8, 8, {args})"#))).expect_err(args);
        assert!(error.say.contains("Sprite"), "{args}: {error}");
    }
    let custom = r#"Sprite("badge", -1.5, 2, 0.5, 1, pixels: ["0.aAfF", "......"], palette: filled(16, with: rgb(1, 0, 0, alpha: 0.5)))"#;
    let view = scene(&field(custom)).unwrap();
    let palette = view.nodes[0].children[0].props["palette"].as_array().unwrap();
    assert_eq!(palette.len(), 16);
    assert_eq!(palette[0].as_str().unwrap().len(), 9);
}

#[test]
fn world_and_sprite_bounds_match_native_drawing() {
    for invalid in ["Playfield(0, 20) {}", "Playfield(20, -1) {}", "Playfield(65537, 20) {}", "Playfield(20, 20, camera: -1000001) {}"] {
        assert!(scene(invalid).unwrap_err().say.contains("Playfield"));
    }
    for invalid in [
        r#"Sprite("nonexistent", 0, 0, 5, 5)"#,
        r#"Sprite(" ", 0, 0, 5, 5, pixels: ["0"], palette: [#102030])"#,
        r#"Sprite("ring", -1000001, 0, 5, 5)"#,
        r#"Sprite("ring", 0, 1000001, 5, 5)"#,
        r#"Sprite("ring", 0, 0, 0, 5)"#,
        r#"Sprite("ring", 0, 0, 1, -1)"#,
        r#"Sprite("ring", 0, 0, 65537, 5)"#,
    ] {
        assert!(scene(&field(invalid)).unwrap_err().say.contains("Sprite"), "{invalid}");
    }
    scene(r#"Playfield(1, 65536, camera: -1000000) { Sprite("sam", 1000000, -1000000, 65536, 0.25) }"#).unwrap();
}

#[test]
fn sprite_and_cell_limits_span_multiple_playfields_but_reset_on_each_render() {
    let full = field(r#"for i in 0..<256 { Sprite("spark", i, 0, 1, 1) }"#);
    let pair = format!("{full}\n{full}");
    assert_eq!(scene(&pair).unwrap().walk().count(), 514);
    let extra = field(r#"Sprite("spark", -25, 0, 1, 1, away: true)"#);
    assert!(scene(&format!("{pair}\n{extra}")).unwrap_err().limit);

    let tiles = field(r#"for i in 0..<4 { Sprite("tile", i, 0, 64, 64, pixels: filled(64, with: ".".repeated(64)), palette: [#123456]) }"#);
    let both = format!("{tiles}\n{tiles}");
    let mut vm = runtime(&format!("app Tiles {{ view {{ {both} }} }}"));
    for _ in 0..2 {
        assert_eq!(vm.render(640., 360.).unwrap().walk().count(), 10);
    }
    let extra = field(r#"Sprite("dot", 0, 0, 1, 1, hidden: true, pixels: ["."], palette: [#123456])"#);
    assert!(scene(&format!("{both}\n{extra}")).unwrap_err().limit);
}

#[test]
fn rejecting_an_invalid_frame_keeps_the_previous_view_and_callbacks() {
    let mut vm = runtime(
        r#"app Animation {
        state bad = false
        view {
            Button("Edit", press: () => bad = !bad)
            Playfield(10, 10) {
                Sprite("tile", 0, 0, 1, 1, pixels: [if bad { "1" } else { "0" }], palette: [#112233])
            }
        }
    }"#,
    );
    let before = vm.render(320., 240.).unwrap();
    let edit = before.nodes[0].callbacks["press"];
    vm.invoke(edit, &[]).unwrap();
    assert!(vm.render(320., 240.).is_err());
    assert_eq!(vm.last_view(), &before);
    vm.invoke(edit, &[]).unwrap();
    assert!(vm.render(320., 240.).is_ok());
}
