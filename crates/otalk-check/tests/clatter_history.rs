use otalk_check::{Fixture, Step, preview};
use otalk_lang::{Inputs, compile};
use std::sync::Arc;

#[test]
fn real_clatter_keyboard_history_can_undo_a_cell_or_clear_without_unlocking() {
    let path = "../../data/otalk/apps/clatter/app.otalk";
    let source = std::fs::read_to_string(path).expect(path);
    let program = compile(Inputs { app: &source, ..Default::default() }).unwrap();
    let pad = "pattern/cell/knock/3";
    let click = |key: &str| Step::Click { key: key.into() };
    let expect = |value: bool| Step::Expect { key: pad.into(), text: value.to_string() };
    let undo = Step::Press { key: "Ctrl+Z".into() };
    let steps = [
        expect(true),
        click(pad),
        expect(false),
        undo.clone(),
        expect(true),
        click("clear"),
        expect(false),
        click("lock"),
        undo.clone(),
        expect(false),
        click("unlock"),
        undo.clone(),
        expect(true),
        undo,
        expect(true),
    ];
    preview(Arc::new(program), &Fixture { width: 330., height: 207., ..Default::default() }, &steps).unwrap();
}
