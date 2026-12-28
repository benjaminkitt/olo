// Ply and otalk share the tokens in crates/otalk-lang/src/lex.rs.
// Group declarations and calls, but let a half-written expression
// stand on its own while the person edits the rest of the line.
export default grammar({
  name: "ply",
  word: $ => $.identifier,
  rules: {
    source_file: $ => repeat($._item),
    _item: $ => choice(
      $.comment, $.block_comment, $.string, $.raw_string, $.number, $.color,
      $.identifier, $.keyword, $.declaration, $.check, $.call,
      $.block, $.parentheses, $.brackets, $.operator, ":", "=>", "->",
    ),
    block: $ => seq("{", repeat($._item), "}"),
    parentheses: $ => seq("(", repeat($._item), ")"),
    brackets: $ => seq("[", repeat($._item), "]"),
    declaration: $ => prec.right(2, seq(
      choice("app", "record", "kind", "enum", "extend", "lens", "fn", "action", "task", "view", "on"),
      field("name", $.identifier),
    )),
    check: $ => prec.right(2, seq("check", field("name", $.rule_id))),
    rule_id: _ => token(prec(1, /[A-Za-z_][A-Za-z_0-9]*(\.[A-Za-z_][A-Za-z_0-9]*)*/)),
    call: $ => prec(1, seq(field("name", $.identifier), $.parentheses)),
    identifier: _ => /[A-Za-z_][A-Za-z_0-9]*/,
    // A view can start with “view for line” and have no name.
    keyword: _ => choice("app", "record", "kind", "enum", "extend", "lens", "fn", "action", "task", "view", "on", "check", "for"),
    number: _ => /[0-9][0-9_]*(\.[0-9][0-9_]*)?(ms|s|sec|min|h|d|days?|weeks?)?/,
    color: _ => /#[a-fA-F0-9]{3}([a-fA-F0-9]{3}([a-fA-F0-9]{2})?)?/,
    comment: _ => token(seq(choice("//", "#!"), /[^\r\n]*/)),
    block_comment: _ => seq("/*", repeat(choice(token.immediate(/[^*]+/), token.immediate("*"))), token.immediate("*/")),
    raw_string: _ => seq('#"', repeat(choice(token.immediate(/[^"]+/), token.immediate('"'))), token.immediate('"#')),
    // While the closing quote is missing the next line is still code.
    string: $ => seq('"', repeat(choice($._text, $.escape, $.interpolation)), token.immediate(choice('"', /\\?\r?\n/))),
    _text: _ => token.immediate(/[^"\\{\r\n]+/),
    escape: _ => token.immediate(/\\[^\r\n]/),
    interpolation: $ => seq(token.immediate("{"), repeat($._item), "}"),
    operator: _ => choice(
      "...", "..<", "==", "!=", "<=", ">=", "&&", "||", "??", "?.",
      "+=", "-=", "*=", "/=", "%=", "<", ">", ",", ";", ".", "=", "+",
      "-", "*", "/", "%", "!", "?", "|",
    ),
  },
});
