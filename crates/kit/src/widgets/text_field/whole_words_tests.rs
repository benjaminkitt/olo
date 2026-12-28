use super::whole_words;

#[test]
fn a_cut_inside_a_word_goes_back_to_the_last_whole_one() {
    let names = "rustc, cargo, cc1, cmake, go, javac, gradle";
    // Cut inside "go" and inside "javac": back to the name before.
    assert_eq!(whole_words(names, "rustc, cargo, cc1, cmake, g…".into()).as_ref(), "rustc, cargo, cc1, cmake…");
    assert_eq!(whole_words(names, "rustc, cargo, cc1, cmake, go, jav…".into()).as_ref(), "rustc, cargo, cc1, cmake, go…");
    // Cut between names already (the kit's cut drops the comma): as it is.
    assert_eq!(whole_words(names, "rustc, cargo, cc1, cmake, go…".into()).as_ref(), "rustc, cargo, cc1, cmake, go…");
    // One long word, or a path: nowhere to go back to.
    assert_eq!(whole_words("/home/someone/a-very-long-name", "/home/someone/a-very-lo…".into()).as_ref(), "/home/someone/a-very-lo…");
    assert_eq!(whole_words("incomprehensibilities", "incompreh…".into()).as_ref(), "incompreh…");
    // Not cut at all: as it is.
    assert_eq!(whole_words("Olo", "Olo".into()).as_ref(), "Olo");
    // A sentence: at a word's end, its comma gone with it.
    assert_eq!(whole_words("Several words, then more of them", "Several words, then mo…".into()).as_ref(), "Several words, then…");
}

/// What the cut adds to a paint of a field that isn't being edited
/// and whose text runs past it (`jato dev test --release -p olo-kit
/// what_the_cut_costs -- --ignored --nocapture`).
#[test]
#[ignore = "a timing, to read"]
fn what_the_cut_costs() {
    use crate::style;
    use olo_interface::{Hsla, SharedString, TextRun, px};
    let ts = olo_interface::thread_text_system();
    let text: SharedString = "rustc, cargo, cc1, cc1plus, cc, c++, gcc, g++, clang, clang++, ld, ld.lld, lld, mold, ld.bfd, ld.gold, as, make, ninja, cmake, go, javac, gradle, npm, bun".into();
    let font = style::ui_font(olo_interface::FontWeight::NORMAL);
    let run = |len| TextRun { len, font: font.clone(), color: Hsla::default(), background_color: None, underline: None, strikethrough: None, size: None };
    let once = || {
        let shown = whole_words(&text, style::fit_with(&ts, text.clone(), style::PLAIN_SIZE, &font, px(620.0)));
        ts.shape_line(shown.clone(), px(style::PLAIN_SIZE), &[run(shown.len())], None).width
    };
    let whole = || ts.shape_line(text.clone(), px(style::PLAIN_SIZE), &[run(text.len())], None).width;
    assert!(once() < px(620.0) && whole() > px(620.0));
    let n = 20_000;
    let t = std::time::Instant::now();
    for _ in 0..n {
        std::hint::black_box(whole());
    }
    let plain = t.elapsed();
    let t = std::time::Instant::now();
    for _ in 0..n {
        std::hint::black_box(once());
    }
    let cut = t.elapsed();
    println!("the line as it was painted: {:.2} µs; the cut besides: {:.2} µs", plain.as_secs_f64() * 1e6 / f64::from(n), cut.as_secs_f64() * 1e6 / f64::from(n));
}
