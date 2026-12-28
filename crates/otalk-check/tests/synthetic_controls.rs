use std::sync::Arc;

use otalk_check::{Fixture, Step, preview};
use otalk_lang::Inputs;

#[test]
fn tab_reaches_the_search_button_slider_segments_and_menu_in_order() {
    let app = r#"app Mixer {
        state query = "Clatter"
        state level = 2.0
        state sound = 0
        state route = 0
        state saves = 0
        view { Column {
            Field(query, name:"Search", search:true, focus:true, change:t=>query=t)
            Button("Save", kind:.main, press:()=>saves+=1)
            Slider(level, name:"Level", from:0, to:10, step:1, change:n=>level=n)
            Choices(["Drum","Bell"], sound, presentation:.segments, change:n=>sound=n)
            Choices(["Left","Right"], route, presentation:.menu, change:n=>route=n)
            Text("{query}/{saves}/{level.round()}/{sound}/{route}", id:"result")
        } }
    }"#;
    let program = otalk_lang::compile(Inputs { app, ..Default::default() }).unwrap_or_else(|e| panic!("{}", e.show()));
    let keys = ["Tab", "Space", "Tab", "Tab", "Right", "Tab", "Right", "Tab", "Space", "Down", "Enter"];
    let mut steps = keys.map(|key| Step::Press { key: key.into() }).to_vec();
    steps.push(Step::Expect { key: "result".into(), text: "/0/3/1/1".into() });
    preview(Arc::new(program), &Fixture::default(), &steps).unwrap();
}
