use super::*;

type TestAct = Act<u32, &'static str, ()>;

fn count(token: u32, unsaved: bool, finishing: bool) -> Count<u32, &'static str> {
    Count { token, unsaved, asking: false, finishing, row: "" }
}

/// The turn the act asks window `id` to count in, if it does in `said`.
fn count_asked(said: &[Do<u32, &'static str, ()>], id: u64) -> Option<Turn> {
    said.iter().find_map(|word| match word {
        Do::Tell(to, ToWindow::Count(turn)) if *to == id => Some(*turn),
        _ => None,
    })
}

/// A window counted while its draft was being saved, whose save goes
/// through before the act has every count, is counted again as it is
/// now, and the act goes on to close the windows. Before, the end of its
/// work was dropped, and the act waited for it for ever.
#[test]
fn work_that_goes_through_during_the_count_is_counted_again() {
    let mut act = TestAct::new();
    let turn = count_asked(&act.start(vec![1, 2], None), 1).expect("the act counted nothing");
    assert!(act.counted(turn, 1, count(1, true, true)).is_empty());
    // (Window 1's save goes through, then window 2 answers.)
    let mut said = act.finished(1, true);
    said.extend(act.counted(turn, 2, count(1, false, false)));
    if let Some(again) = count_asked(&said, 1) {
        said.extend(act.counted(again, 1, count(2, false, false)));
    }
    let closing: Vec<u64> = said
        .iter()
        .filter_map(|word| match word {
            Do::Tell(id, ToWindow::CloseIf { .. }) => Some(*id),
            _ => None,
        })
        .collect();
    assert_eq!(closing, [1, 2], "the act waited for work that had already gone through");
}

fn answers(said: &[Do<u32, &'static str, ()>]) -> Vec<SessionEndAnswer> {
    said.iter()
        .filter_map(|word| match word {
            Do::Answer(_, answer) => Some(*answer),
            _ => None,
        })
        .collect()
}

/// Each window `said` asks to watch answers that it is still where its
/// count found it: what the act says then.
fn still(act: &mut TestAct, said: &[Do<u32, &'static str, ()>]) -> Vec<Do<u32, &'static str, ()>> {
    let watches: Vec<(Turn, u64)> = said
        .iter()
        .filter_map(|word| match word {
            Do::Tell(id, ToWindow::Watch(Some((turn, _)))) => Some((*turn, *id)),
            _ => None,
        })
        .collect();
    assert!(!watches.is_empty(), "the act agreed without asking its windows to watch");
    watches.into_iter().flat_map(|(turn, id)| act.watching(turn, id, true)).collect()
}

/// Whether `said` closes anything: the session's end never does.
fn closes(said: &[Do<u32, &'static str, ()>]) -> bool {
    said.iter().any(|word| matches!(word, Do::Tell(_, ToWindow::CloseIf { .. }) | Do::Closed(_)))
}

/// The window the act asks about alone, in `said`.
fn asked_one(said: &[Do<u32, &'static str, ()>]) -> Option<(Turn, u64)> {
    said.iter().find_map(|word| match word {
        Do::Tell(id, ToWindow::AskOne(turn, _)) => Some((*turn, *id)),
        _ => None,
    })
}

/// Log Out with an unsaved window: the app asks, closes nothing, and
/// agrees once the person says Don’t Save, keeping the window as it is.
/// Asked again before the session ends, it agrees at once; edited after
/// agreeing, it withdraws, and Don’t Save no longer holds for the new
/// text. Each step is something a person would lose work or be asked
/// twice over if it went wrong.
#[test]
fn log_out_asks_about_unsaved_work_and_closes_nothing() {
    let ending = SessionEnding::new(4, olo_interface::SessionEnd::LogOut);
    let mut act = TestAct::new();
    let said = act.start_session(vec![1, 2], ending);
    let turn = count_asked(&said, 1).expect("the act counted nothing");
    act.counted(turn, 1, count(5, true, false));
    let said = act.counted(turn, 2, count(1, false, false));
    let (turn, one) = asked_one(&said).expect("the unsaved window wasn't asked about");
    assert_eq!(one, 1);
    assert_eq!(answers(&said), [SessionEndAnswer::Asking], "the session wasn't told the app asks the person");

    // Don’t Save: nothing discarded or closed, and the app agrees.
    let said = act.one(turn, 1, OneWord::DontSave);
    let turn = count_asked(&said, 1).expect("Don’t Save didn't count again");
    act.counted(turn, 1, count(5, true, false));
    let said = act.counted(turn, 2, count(1, false, false));
    assert!(!closes(&said), "the session's end closed a window: {}", said.len());
    assert!(said.iter().any(|w| matches!(w, Do::Tell(1, ToWindow::Watch(Some((_, 5)))))), "the window isn't watched for a change");
    assert_eq!(answers(&still(&mut act, &said)), [SessionEndAnswer::Agreed]);

    // The session's last check: nothing changed, so no second question.
    let said = act.start_session(vec![1, 2], ending);
    let turn = count_asked(&said, 1).expect("the last check counted nothing");
    act.counted(turn, 1, count(5, true, false));
    let said = act.counted(turn, 2, count(1, false, false));
    assert_eq!(answers(&still(&mut act, &said)), [SessionEndAnswer::Agreed], "the person was asked again about what they gave up");

    // Typed in after agreeing: withdrawn, and asked about again.
    assert_eq!(answers(&act.changed(1)), [SessionEndAnswer::Withdrew]);
    let said = act.start_session(vec![1, 2], ending);
    let turn = count_asked(&said, 1).expect("asking again counted nothing");
    act.counted(turn, 1, count(6, true, false));
    let said = act.counted(turn, 2, count(1, false, false));
    assert_eq!(asked_one(&said).map(|(_, id)| id), Some(1), "the new text was given up without asking");
}

/// Cancel refuses the session's end; a cancelled session (another
/// program refused) ends the app's act with nothing answered, and the
/// app's own Quit runs as before afterwards.
#[test]
fn cancel_refuses_the_session_and_a_cancelled_session_leaves_the_app_as_it_was() {
    let ending = SessionEnding::new(7, olo_interface::SessionEnd::ShutDown);
    let mut act = TestAct::new();
    let turn = count_asked(&act.start_session(vec![1], ending), 1).unwrap();
    let said = act.counted(turn, 1, count(1, true, false));
    let (turn, _) = asked_one(&said).unwrap();
    assert_eq!(answers(&act.one(turn, 1, OneWord::Ended)), [SessionEndAnswer::Refused], "Cancel didn't stop the shut down");

    let turn = count_asked(&act.start_session(vec![1], SessionEnding::new(8, olo_interface::SessionEnd::ShutDown)), 1).unwrap();
    act.counted(turn, 1, count(1, true, false));
    let said = act.session_cancelled(8);
    assert!(answers(&said).is_empty() && !closes(&said), "a cancelled session answered or closed: {}", said.len());
    assert!(!act.is_on(), "the app's act outlived the session's");
    assert!(count_asked(&act.start(vec![1], None), 1).is_some(), "Quit didn't start after a cancelled session");
}

/// A save that fails during Log Out refuses the session's end at once,
/// as its report says (“You’re still logged in”). The cancel that follows
/// leaves the report up to be read, and reading it answers nothing more.
/// Before, the session waited behind the report, its notice still asking.
#[test]
fn a_failed_save_refuses_the_session_at_once_and_its_report_stays() {
    let ending = SessionEnding::new(9, olo_interface::SessionEnd::LogOut);
    let mut act = TestAct::new();
    let turn = count_asked(&act.start_session(vec![1, 2], ending), 1).unwrap();
    act.counted(turn, 1, count(1, true, false));
    let said = act.counted(turn, 2, count(1, true, false));
    let turn = said
        .iter()
        .find_map(|word| match word {
            Do::Ask { turn, .. } => Some(*turn),
            _ => None,
        })
        .expect("two unsaved windows weren't asked about together");
    act.planned(turn, BTreeMap::new());
    let said = act.event(turn, SaveAllEvent::Done(SaveAllAnswer::Failed { new_files: Vec::new() }));
    assert_eq!(answers(&said), [SessionEndAnswer::Refused], "the session waited behind the failure report");
    assert!(!closes(&said));
    let said = act.session_cancelled(9);
    assert!(said.is_empty(), "the session's cancel took the report away or answered again: {}", said.len());
    assert!(act.is_on(), "the act ended before its report was read");
    let said = act.event(turn, SaveAllEvent::Closed);
    assert!(answers(&said).is_empty() && said.iter().any(|word| matches!(word, Do::Ended)), "reading the report answered the session again");
    assert!(!act.is_on());
}

/// Don’t Save, then Send (or Save Draft) at the same revision: the act
/// waits for the work under way rather than agree, which would end the
/// session part way through the send. Before, the token Don’t Save was
/// given at matched, and the app agreed at once.
#[test]
fn dont_save_never_covers_work_started_after_it() {
    let ending = SessionEnding::new(11, olo_interface::SessionEnd::LogOut);
    let mut act = TestAct::new();
    let turn = count_asked(&act.start_session(vec![1], ending), 1).unwrap();
    let (turn, _) = asked_one(&act.counted(turn, 1, count(5, true, false))).unwrap();
    let turn = count_asked(&act.one(turn, 1, OneWord::DontSave), 1).unwrap();
    // (Send pressed: the same text, being sent.)
    let said = act.counted(turn, 1, count(5, true, true));
    assert!(answers(&said).is_empty(), "the app agreed while its send was under way");
    assert!(said.iter().any(|w| matches!(w, Do::Tell(1, ToWindow::Waits(_)))), "the act doesn't wait for the send");
}

/// Two windows, the first counted with nothing unsaved while the second
/// finishes a save, and the first typed in before the second answers:
/// the app doesn't agree with the first window's count of before. Before,
/// it agreed, and the session ended with the new text unsaved.
#[test]
fn a_window_changed_after_its_count_is_counted_again_before_agreeing() {
    let ending = SessionEnding::new(12, olo_interface::SessionEnd::LogOut);
    let mut act = TestAct::new();
    let turn = count_asked(&act.start_session(vec![1, 2], ending), 1).unwrap();
    assert!(act.counted(turn, 1, count(1, false, false)).is_empty());
    // (Window 1 typed in now, at token 2; window 2's save goes through.)
    let said = act.counted(turn, 2, count(3, false, false));
    assert!(answers(&said).is_empty(), "the app agreed with a window's count from before it changed");
    let Some(Do::Tell(_, ToWindow::Watch(Some((turn, _))))) = said.iter().find(|w| matches!(w, Do::Tell(1, ToWindow::Watch(Some(_))))) else {
        panic!("window 1 wasn't asked whether it is where its count found it")
    };
    // (Window 2 says it is; window 1 that it isn't.)
    let turn = *turn;
    assert!(act.watching(turn, 2, true).is_empty());
    let said = act.watching(turn, 1, false);
    let turn = count_asked(&said, 1).expect("the changed window wasn't counted again");
    act.counted(turn, 1, count(2, true, false));
    let said = act.counted(turn, 2, count(3, false, false));
    assert_eq!(asked_one(&said).map(|(_, id)| id), Some(1), "the new text wasn't asked about");
}

/// A window opened during Log Out joins the act and is asked about; one
/// opened after the app agreed withdraws the agreement. Before, each
/// app counted the windows it had when the session asked, and the
/// session ended with a new window's text unsaved.
#[test]
fn a_window_opened_during_or_after_log_out_is_asked_about() {
    let ending = SessionEnding::new(13, olo_interface::SessionEnd::LogOut);
    let mut act = TestAct::new();
    let turn = count_asked(&act.start_session(vec![1], ending), 1).unwrap();
    let said = act.opened(2);
    assert_eq!(count_asked(&said, 2), Some(turn), "the window opened during the count wasn't counted");
    act.counted(turn, 1, count(1, false, false));
    let said = act.counted(turn, 2, count(1, true, false));
    assert_eq!(asked_one(&said).map(|(_, id)| id), Some(2));
    let (turn, _) = asked_one(&said).unwrap();
    let turn = count_asked(&act.one(turn, 2, OneWord::DontSave), 1).unwrap();
    act.counted(turn, 1, count(1, false, false));
    let said = act.counted(turn, 2, count(1, true, false));
    assert_eq!(answers(&still(&mut act, &said)), [SessionEndAnswer::Agreed]);
    assert_eq!(answers(&act.opened(3)), [SessionEndAnswer::Withdrew], "a window opened after agreeing left the agreement standing");
}
