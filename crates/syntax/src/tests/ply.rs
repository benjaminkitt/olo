use super::*;

#[test]
fn ply_names_and_mesh_headers() {
    let ply = by_name("Ply").unwrap();
    assert_eq!(ply.id, "ply");
    assert_eq!(by_name("PLY3"), Some(ply));
    assert_eq!(by_name("checks.ply"), Some(ply));
    assert_eq!(detect(Path::new("example.PLY"), "app Count {"), Some(ply));
    assert_eq!(detect(Path::new("run"), "#!/usr/bin/env ply3"), Some(ply));
    for header in ["ply", "ply\nformat ascii 1.0", "ply\r\nformat binary_little_endian 1.0", "\u{feff}PLY\r"] {
        assert_eq!(detect(Path::new("model.ply"), header), None, "{header:?}");
    }
    assert_eq!(by_name("otalk").unwrap().id, "otalk");
}

#[test]
fn a_ply_check_and_its_callbacks() {
    use Class::*;
    let source = r#"record Card { title: Text }
fn formatCard(item: Card) -> Text { item.title }
view show(item: Card) for line deck.open {
    Button(formatCard(item), press: () => select(item))
    Slider(0.5, change: v => volume = v)
}
check deck.open "Open a card" {
    click("Next")
    expect screen.has("Second")
}"#;
    for lang in ["ply", "otalk"] {
        let mut h = parsed(by_name(lang).unwrap(), source);
        assert!(!h.tree.as_ref().unwrap().root_node().has_error());
        let tokens = classes(&mut h, source);
        for (text, class) in [
            ("record", Keyword),
            ("Card", Type),
            ("Text", Type),
            ("formatCard", Function),
            ("show", Function),
            ("press", Attribute),
            ("change", Attribute),
            ("=>", Keyword),
            ("select", Function),
            ("deck.open", Function),
            ("click", Function),
            ("expect", Keyword),
            ("has", Function),
        ] {
            assert!(tokens.iter().any(|(t, c)| t == text && *c == class), "{lang} {text:?} in {tokens:?}");
        }
    }
}

#[test]
fn parentheses_after_a_keyword_do_not_make_it_a_call() {
    let source = "if (ready) { return (twice(3) + 1) } while (ready) { advance() }";
    for lang in ["ply", "otalk"] {
        let mut h = parsed(by_name(lang).unwrap(), source);
        let tokens = classes(&mut h, source);
        for word in ["if", "return", "while"] {
            assert!(tokens.contains(&(word.to_owned(), Class::Keyword)), "{lang} {tokens:?}");
        }
        assert!(tokens.contains(&("twice".to_owned(), Class::Function)), "{lang} {tokens:?}");
    }
}

#[test]
fn ply_escapes_interpolation_and_raw_text() {
    use Class::*;
    let source = r##"let label = "Cost \{ {total("Item {n + 1}")} €"
let literal = #"{items[0]} and "quote""#
/* No interpolation {n + 1} */
let colors = [#fb9, #fcff00, #00112233]
for i in 0..<10 { pause(1_000ms); pause(1.25h) }"##;
    let mut h = parsed(by_name("ply").unwrap(), source);
    assert!(!h.tree.as_ref().unwrap().root_node().has_error());
    let tokens = classes(&mut h, source);
    for (text, class) in [
        (r#""Cost "#, String),
        (r"\{", Constant),
        ("total", Function),
        (r#""Item "#, String),
        ("1", Number),
        (r##"#"{items[0]} and "quote""#"##, String),
        ("/* No interpolation {n + 1} */", Comment),
        ("#fb9", Constant),
        ("#fcff00", Constant),
        ("#00112233", Constant),
        ("0", Number),
        ("10", Number),
        ("1_000ms", Number),
        ("1.25h", Number),
    ] {
        assert!(tokens.iter().any(|(t, c)| t == text && *c == class), "{text:?} in {tokens:?}");
    }
}

#[test]
fn editing_a_ply_string_keeps_the_next_declaration() {
    let lang = by_name("ply").unwrap();
    let mut text = String::from("let label = \"Hello {name}\"\nfn next() -> Int { 3 }\n");
    let mut h = parsed(lang, &text);
    let quote = text.find("\"\n").unwrap();
    for (range, replacement) in [(quote..quote + 1, ""), (quote..quote, " 👋\"")] {
        h.edit(&Edit::in_text(&text, range.clone(), replacement));
        text.replace_range(range, replacement);
        let job = h.job(&text).unwrap();
        h.done(job.run());
        let tokens = classes(&mut h, &text);
        assert!(tokens.iter().any(|(t, c)| t == "next" && *c == Class::Function), "{tokens:?}");
        assert_eq!(tokens, classes(&mut parsed(lang, &text), &text));
    }
    assert!(!h.tree.as_ref().unwrap().root_node().has_error());
}
