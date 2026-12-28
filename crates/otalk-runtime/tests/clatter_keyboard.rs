use otalk_runtime::Runtime;
use std::sync::Arc;

#[test]
fn the_clatter_sample_accepts_a_pointer_then_arrows_and_space() {
    let path = "../../data/otalk/apps/clatter/app.otalk";
    let source = std::fs::read_to_string(path).expect(path);
    let checks = r#"check clatter.pattern "Click and move." {
        let initial=screen.checked("Knock, Step 4")
        click("pattern/cell/knock/3")
        press("Right")
        press("Space")
        expect screen.checked("Knock, Step 4") != initial
        press("Enter")
        expect screen.has("Stop")
        press("Space")
        expect screen.checked("Knock, Step 4") == initial
        expect screen.checked("Step 1")
    }"#;
    let program = otalk_lang::compile(otalk_lang::Inputs { app: &source, checks, ..Default::default() }).unwrap_or_else(|e| panic!("{}", e.show()));
    let mut vm = Runtime::new(Arc::new(program)).unwrap();
    vm.run_check(0).unwrap();
    assert!(vm.take_tones().is_empty());
}
