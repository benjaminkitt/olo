//! A real Wayland client's window (`test_client`) that stops answering
//! pings, typed into as a keyboard would: the person is asked about it
//! once its patience runs out, and not when it answers.

use std::time::{Duration, Instant};

use crate::{
    fork::test_client::Window,
    test_panels::{Rig, isolated},
};

const KEY_A: u32 = 30;
const PATIENCE: Duration = Duration::from_millis(150);

/// Runs the loop past the patience, the client answering what it will.
fn wait_out(rig: &mut Rig, window: &mut Window) {
    let until = Instant::now() + PATIENCE * 3;
    while Instant::now() < until {
        rig.step();
        window.sync(rig);
    }
}

#[test]
fn a_frozen_window_typed_into_is_asked_about() {
    isolated("fork::frozen::tests::a_frozen_window_typed_into_is_asked_about", || {
        super::reset(PATIENCE);
        let mut rig = Rig::start();
        let mut window = Window::focused(&mut rig, "olo.test.frozen");
        window.client.deaf = true;

        rig.state.press_physical(&[KEY_A]);
        window.sync(&mut rig);
        assert_eq!(window.client.pings.len(), 1, "the key brought a ping");
        // More keys while waiting: no more pings.
        rig.state.press_physical(&[KEY_A]);
        window.sync(&mut rig);
        assert_eq!(window.client.pings.len(), 1, "one ping until it answers");

        wait_out(&mut rig, &mut window);
        let asked = super::asked();
        assert_eq!(asked.len(), 1, "asked once about the frozen window: {asked:?}");
        assert!(asked[0].ends_with(" olo.test.frozen"), "named by its app id: {asked:?}");
        assert!(asked[0].starts_with(&format!("{} ", std::process::id())), "about its process: {asked:?}");

        // Still frozen, more keys: not asked again while the question is up.
        rig.state.press_physical(&[KEY_A]);
        wait_out(&mut rig, &mut window);
        assert_eq!(super::asked().len(), 1, "one question at a time");

        // It comes back: forgotten, and a later key pings afresh.
        window.client.answer();
        window.sync(&mut rig);
        rig.step();
        assert!(super::WAITING.with_borrow(Vec::is_empty), "the answer ended the wait");
    });
}

#[test]
fn a_window_that_answers_is_never_asked_about() {
    isolated("fork::frozen::tests::a_window_that_answers_is_never_asked_about", || {
        super::reset(PATIENCE);
        let mut rig = Rig::start();
        let mut window = Window::focused(&mut rig, "olo.test.lively");

        rig.state.press_physical(&[KEY_A]);
        window.sync(&mut rig);
        wait_out(&mut rig, &mut window);
        assert!(super::asked().is_empty(), "an answering window isn't asked about: {:?}", super::asked());
        assert!(super::WAITING.with_borrow(Vec::is_empty), "nothing left waiting");
    });
}

#[test]
fn a_late_answer_takes_the_question_away() {
    isolated("fork::frozen::tests::a_late_answer_takes_the_question_away", || {
        super::reset(PATIENCE);
        let mut rig = Rig::start();
        let mut window = Window::focused(&mut rig, "olo.test.slow");
        window.client.deaf = true;
        rig.state.press_physical(&[KEY_A]);
        wait_out(&mut rig, &mut window);
        assert_eq!(super::asked().len(), 1);

        window.client.answer();
        window.sync(&mut rig);
        rig.step();
        assert!(super::WAITING.with_borrow(Vec::is_empty), "the late answer ended the wait (and its question)");

        // Frozen again later: a fresh ping, a fresh question.
        window.client.deaf = true;
        rig.state.press_physical(&[KEY_A]);
        wait_out(&mut rig, &mut window);
        assert_eq!(super::asked().len(), 2, "asked again about a new freeze");
    });
}
