use super::{Class, Edit, Highlighter, by_name};

fn tokens(h: &mut Highlighter, text: &str) -> Vec<(String, Class)> {
    let parsed = h.job(text).unwrap().run();
    h.done(parsed);
    let root = h.tree.as_ref().unwrap().root_node();
    assert!(!root.has_error(), "{}", root.to_sexp());
    let mut tokens = Vec::new();
    let mut spans = Vec::new();
    let mut start = 0;
    for line in text.split_inclusive('\n') {
        h.classes(text, start..start + line.len(), &mut spans);
        tokens.extend(spans.iter().map(|(range, class)| (line[range.clone()].to_owned(), *class)));
        start += line.len();
    }
    tokens
}

#[test]
fn declarations_arguments_capabilities_and_contracts() {
    use Class::*;
    let source = r#"use std/stream
type parcel = { title: str, weight: int[1..64] }
type Outcome = Arrived(parcel) | Delayed
fn depot.pick<S>(items: Stream<parcel,S>) -> unit!str [IO,Stream,Pull<S>] {
  let next = stream.first(items)?
  match next { Some(item) => Ok(print(item.title)), None => Err("empty") }
}
fn enough(held: int) -> int req held >= 0 ens result >= 0 => held / 2
test "parcel" { enough(held: 16) == 8 && true }
"#;
    let got = tokens(&mut Highlighter::new(by_name("crumpet").unwrap()), source);
    for (word, class) in [
        ("use", Keyword),
        ("type", Keyword),
        ("parcel", Type),
        ("weight", Attribute),
        ("int", Type),
        ("..", Keyword),
        ("64", Number),
        ("pick", Function),
        ("Stream", Type),
        ("Pull", Type),
        ("first", Function),
        ("Some", Constant),
        ("Ok", Constant),
        ("None", Constant),
        ("Err", Constant),
        ("req", Keyword),
        (">=", Keyword),
        ("ens", Keyword),
        ("enough", Function),
        ("/", Keyword),
        ("test", Keyword),
        ("\"parcel\"", String),
        ("true", Constant),
    ] {
        assert!(got.contains(&(word.into(), class)), "Expected {word} as {class:?} in {got:?}");
    }
}

#[test]
fn stage_words_can_also_name_fields_functions_and_parameters() {
    use Class::*;
    let source = r#"fn shelf.scan(limit: int) -> unit {
  let flat = str.repeat("x", limit)
  let rows = flat for page in pages { page.entries }
  let work = par for [File] row in rows limit limit { store.scan(row) }
  repeat scan part in work from state = () { consume(part, state) }
}"#;
    let got = tokens(&mut Highlighter::new(by_name("crumpet").unwrap()), source);
    let count = |word: &str, class| got.iter().filter(|(w, c)| w == word && *c == class).count();
    for name in ["flat", "repeat", "scan", "limit"] {
        assert_eq!(count(name, Keyword), 1, "{name} in {got:?}");
    }
    assert_eq!(count("limit", Attribute), 1);
    assert_eq!(count("repeat", Function), 1);
    assert_eq!(count("scan", Function), 2);
    assert_eq!(count("entries", Function), 0);
}

#[test]
fn editing_a_quoted_slash_keeps_the_next_line_and_its_unicode_offsets() {
    use Class::*;
    let mut text = "fn title() -> str => \"// 海\"\r\nfn label() -> str => \"a\\tb\\\"c\"\n".to_owned();
    let mut h = Highlighter::new(by_name("crumpet").unwrap());
    let before = tokens(&mut h, &text);
    assert!(before.contains(&("\"// 海\"".into(), String)));
    assert!(!before.iter().any(|(_, class)| *class == Comment));
    let start = text.find("//").unwrap();
    let range = start..text.find('\r').unwrap();
    let typed = "海\" // note";
    h.edit(&Edit::in_text(&text, range.clone(), typed));
    text.replace_range(range, typed);
    let after = tokens(&mut h, &text);
    for (word, class) in [("// note", Comment), ("label", Function), ("\\t", Constant), ("\\\"", Constant)] {
        assert!(after.contains(&(word.into(), class)), "{after:?}");
    }
}
