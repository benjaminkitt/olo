//! Run the shipped Notebook in both windows while the user enters text.
//! The second window keeps its search open through the switch and reversal.

use super::*;
use otalk_package::{Layer, Package};
use otalk_runtime::Runtime;
use std::{path::Path, sync::atomic::AtomicBool};

fn input(window: &WindowHandle<Window>, event: TextInputEvent) {
    on(window, move |_, cx| cx.headless_text_input(event));
}

fn document(window: &WindowHandle<Window>, text: &'static str) {
    lint::until_drawn(window, "the committed document", move |w, _| w.picture.as_ref().is_some_and(|p| p.state["tabs"][0]["page"]["body"] == text));
    wait(window);
    assert_eq!(read(window, "Document"), text);
    let saved = on(window, |w, cx| json!(w.controls.inputs.save(cx)));
    assert_eq!(saved["body-1"]["focused"], true, "{saved}");
}

fn search(window: &WindowHandle<Window>, counts: bool) {
    lint::until_drawn(window, "the final section count", |w, _| w.picture.as_ref().is_some_and(|p| p.state["query"] == "bird" && p.state["running"] == false));
    wait(window);
    assert_eq!(read(window, "Find"), "bird");
    assert_eq!(read(window, "Matches"), "512 matches");
    let nodes = lint::nodes(window);
    let heading = nodes.iter().any(|n| n.name.as_deref() == Some("Go to Cove"));
    assert_eq!(heading, counts);
    let count = nodes.iter().find(|n| n.name.as_deref() == Some("Detail at 2")).and_then(|n| n.value.as_deref());
    assert_eq!(count, counts.then_some("1024 words"));
}

#[test]
fn notebook_waits_for_the_input_method_before_adding_and_removing_word_counts() -> anyhow::Result<()> {
    let _lint = Lint::new();
    let dir = tempfile::tempdir()?;
    let data = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../data/otalk");
    let notebook = Package::open(data.join("apps/notebook"))?;
    let counts = Layer::open(data.join("layers/section-counts.otalk"))?;
    let base = Arc::new(notebook.effective(&[])?.compile(&[])?);
    let revised = Arc::new(notebook.effective(&[counts])?.compile(&[])?);
    let adding = Arc::new(AtomicBool::new(true));
    let next = adding.clone();
    let original = base.clone();
    let desk = Desktop::new("olo.otalk-notebook-composition", "Research Notebook", move || Ok(Runtime::new(original.clone())?)).size(800., 580.).revisions(dir.path().join("active"), move || {
        let program = if next.load(Ordering::SeqCst) { &revised } else { &base };
        Ok(Runtime::new(program.clone())?)
    });
    let (send, mut events) = mpsc::channel();
    let mut hub = Hub::new(
        Arc::new(desk.options),
        Proxy::new(move |msg| {
            let _ = send.send(*msg.downcast::<HubEvent>().unwrap());
        }),
    );
    hub.open(None);
    hub.open(None);
    let note = hub.windows[&1].clone();
    let results = hub.windows[&2].clone();
    wait(&note);
    wait(&results);
    input(&note, TextInputEvent::Insert("Draft".into()));
    document(&note, "Draft");
    input(&results, TextInputEvent::Insert(format!("# Cove\n{}", "A bird\n".repeat(512))));
    wait(&results);
    press(&results, "otalk:search");
    wait(&results);
    input(&results, TextInputEvent::Insert("bird".into()));

    let revision = || on(&note, |w, _| w.picture.as_ref().unwrap().revision.clone());
    let first = revision();
    for enable in [true, false] {
        adding.store(enable, Ordering::SeqCst);
        press(&note, "select-all");
        input(&note, TextInputEvent::Mark("か".into()));
        let (ready, answer) = mpsc::channel();
        let (publish, published) = mpsc::channel();
        let (complete, staged) = mpsc::channel();
        let (resume, release) = mpsc::channel();
        hub.event(HubEvent::Barrier(crate::Barrier { ready, published, complete, resume: release }));
        lint::until_drawn(&note, "Notebook waiting for composition", |w, _| w.revision.as_ref().is_some_and(|r| r.deferred.is_some()));
        input(&note, TextInputEvent::Mark("かい".into()));
        // The hub can acknowledge the switch only after both windows vote.
        // Let the search window vote while the editor still has marked text.
        loop {
            let event = events.recv_timeout(lint::DRAWN_GUARD)?;
            let voted = matches!(event, HubEvent::Ready { turn, .. } if turn == hub.turn);
            if voted {
                assert!(matches!(event, HubEvent::Ready { window: 2, .. }), "The editor voted during composition.");
            }
            hub.event(event);
            if voted {
                break;
            }
        }
        assert!(on(&note, |w, cx| { w.controls.inputs.composing(cx) && w.revision.as_ref().is_some_and(|r| r.paused_at.is_none() && r.deferred.is_some()) }));
        assert!(hub.decision.as_ref().is_some_and(|d| d.waiting.iter().copied().eq([1])));
        assert_eq!(read(&note, "Document"), "かい");
        assert_eq!(answer.try_recv(), Err(mpsc::TryRecvError::Empty));
        assert_eq!(revision() == first, enable);

        // A committed word replaces the selection in one undo step.
        // Cancelling the next composition must leave no extra step.
        input(&note, if enable { TextInputEvent::Insert("海鳥".into()) } else { TextInputEvent::DeleteMarked });
        while hub.broker().unwrap().ready.is_some() {
            hub.event(events.recv_timeout(lint::DRAWN_GUARD)?);
        }
        assert_eq!(answer.try_recv(), Ok(Ok(())));
        let mut voter = Participant { hub, events, publish, staged, resume };
        voter.stage().map_err(anyhow::Error::msg)?;
        voter.release(Ok(()));
        hub = voter.hub;
        events = voter.events;
        document(&note, "海鳥");
        assert_eq!(revision() != first, enable);
        assert!(!on(&note, |w, cx| w.controls.inputs.composing(cx)));
        search(&results, enable);
    }
    press(&note, "undo");
    document(&note, "Draft");
    press(&note, "redo");
    document(&note, "海鳥");
    search(&results, false);
    note.close();
    results.close();
    Ok(())
}
