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
