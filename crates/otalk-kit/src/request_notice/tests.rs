use std::sync::mpsc;

use anyhow::Result;
use olo_kit::{View, WindowHandle, agent::tree, lint, px, size};

use super::*;
use crate::{
    Desktop, Hub,
    test_request::{Installed, alone, click, close, shows},
};

fn gone<V: View>(window: &WindowHandle<V>) {
    lint::until_drawn(window, "the document without a bar", |_, cx| !tree(cx).nodes.iter().any(|n| !n.offscreen && n.name.as_deref() == Some("Later")));
}

/// An app that starts again finds the request it left. The bar says when the
/// draft is there and opens it. The draft is still waiting if that window
/// closes, and Later puts it off.
#[test]
fn a_bar_says_that_a_draft_arrived_while_no_window_showed_the_request() -> Result<()> {
    let Some(home) = alone() else { return Ok(()) };
    let counter = Installed::counter(&home)?;
    let question = counter.left_by_january("Say what each press does.", true)?;
    let registry = counter.registry.clone();
    let desktop = Desktop::new("olo.otalk-test", "Counter", move || Ok(otalk_runtime::Runtime::new(Arc::new(registry.launch("counter", false)?.compile(&[])?))?))
        .authoring(&counter.profile, "counter")
        .trusted_host(Installed::clone(&counter));
    let (send, receive) = mpsc::channel();
    let proxy = Proxy::new(move |message| {
        let _ = send.send(*message.downcast::<HubEvent>().unwrap());
    });
    let mut hub = Hub::new(Arc::new(desktop.options), proxy);
    hub.open(None);
    let window = hub.windows[&1].clone();
    window.with(|cx| cx.resize_window(size(px(640.0), px(400.0))));
    let until = |hub: &mut Hub, notice: Option<(Job, Notice)>| {
        while hub.unattended.notice() != notice {
            hub.event(receive.recv_timeout(lint::DRAWN_GUARD).unwrap());
        }
    };
    let arrived = Some((Job::Change, Notice::Draft));

    counter.draft(&question, "Each press adds one.");
    until(&mut hub, arrived);
    shows(&window, "Your draft is ready.");
    // A narrow window keeps the words. They stand above the buttons.
    window.with(|cx| cx.resize_window(size(px(300.0), px(400.0))));
    lint::until_drawn(&window, "the narrow window", |_, cx| cx.viewport_size().width == px(300.0) && !cx.resize_pending());
    shows(&window, "Your draft is ready.");
    click(&window, "Review Draft…");
    until(&mut hub, None);
    gone(&window);
    let page = hub.author.clone().unwrap();
    shows(&page, "Your draft is ready");
    close(&page);
    until(&mut hub, arrived);
    shows(&window, "Your draft is ready.");
    click(&window, "Later");
    until(&mut hub, None);
    gone(&window);
    window.close();
    Ok(())
}
