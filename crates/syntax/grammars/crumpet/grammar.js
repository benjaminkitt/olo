// Crumpet 2 highlighting. Group the names whose role depends on nearby
// syntax and leave expressions editable without a complete function body.
export default grammar({
  name: "crumpet",
  word: $ => $.identifier,
  extras: $ => [/\s/, $.comment],
  rules: {
    source_file: $ => repeat($._item),
    _item: $ => choice(
      $.import, $.type_declaration, $.function_declaration, $.parallel_for,
      $.call, $.member, $.label, $.identifier, $.keyword, $.boolean,
      $.number, $.string, $.block, $.parentheses, $.brackets, $.operator, ",", ";", ":",
    ),
    block: $ => seq("{", repeat($._item), "}"),
    parentheses: $ => seq("(", repeat($._item), ")"),
    brackets: $ => seq("[", repeat($._item), "]"),

    import: $ => prec.right(seq("use", $.identifier, repeat(seq("/", $.identifier)))),
    type_declaration: $ => seq("type", field("name", $.identifier)),
    function_declaration: $ => prec.right(seq("fn", optional(seq($.identifier, ".")), field("name", $.identifier))),
    // A name after a dot can be a reserved word, as in regex.scan().
    member: $ => prec.right(seq(".", field("name", $.identifier), optional($.parentheses))),
    call: $ => prec(1, seq(field("name", $.identifier), $.parentheses)),
    label: $ => prec(1, seq(field("name", $.identifier), ":")),
    // Only the parallel loop reserves limit. The input can include calls,
    // lists or a whole block, each with its own identifiers.
    parallel_for: $ => prec.right(1, seq("par", "for", optional($.brackets), $.identifier, "in", repeat1($._item), "limit")),

    identifier: _ => /[A-Za-z_][A-Za-z_0-9]*/,
    keyword: _ => choice(
      "test", "let", "cell", "tx", "as", "if", "else", "match", "par", "race", "for", "fold",
      "in", "from", "scan", "unfold", "drain", "req", "ens", "mut", "while", "return",
    ),
    boolean: _ => choice("true", "false"),
    number: _ => /[0-9]+/,
    comment: _ => token(seq("//", /[^\r\n]*/)),
    // Inside quotes even a leading // belongs to the text.
    string: $ => seq('"', repeat(choice(token.immediate(prec(1, /[^"\\\r\n]+/)), $.escape)), token.immediate('"')),
    escape: _ => token.immediate(/\\[nrt"\\]/),
    operator: _ => choice(
      "==", "!=", "<=", ">=", "->", "=>", "..", "&&", "||", "++", "??",
      "=", "+", "-", "*", "/", "%", "!", "<", ">", "?", "|",
    ),
  },
});
