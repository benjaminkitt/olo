; Ply and otalk use the same braces for blocks and string interpolation.
(comment) @comment
(block_comment) @comment
(string) @string
(raw_string) @string
(escape) @string.escape
(interpolation) @embedded
(number) @number
(color) @constant

(keyword) @keyword
["app" "record" "kind" "enum" "extend" "lens" "fn" "action" "task" "view" "on" "check" "=>" "->"] @keyword
((identifier) @keyword (#any-of? @keyword
  "state" "keep" "setting" "let" "var" "offer" "static" "needs" "because"
  "convert" "from" "where" "hide" "writes" "must" "unique" "in" "is"
  "if" "else" "return" "while" "break" "continue" "match" "case"
  "when" "default" "start" "expect" "add" "change" "delete" "menus" "busy"
  "opens" "also_opens" "effect" "reads"))
((keyword) @_for . (identifier) @keyword (#eq? @_for "for") (#any-of? @keyword "line" "lines" "good"))
((identifier) @keyword . (string) (#any-of? @keyword "title" "icon" "category"))
((identifier) @constant.builtin (#any-of? @constant.builtin "true" "false" "none"))
((identifier) @type (#match? @type "^[A-Z]"))
(call name: (identifier) @function.call
  (#not-any-of? @function.call "if" "while" "return" "match" "expect" "when" "case" "in"))
(declaration ["app" "record" "kind" "enum" "extend" "lens"] name: (identifier) @type)
(declaration ["fn" "action" "task" "view" "on"] name: (identifier) @function)
(check name: (rule_id) @function)
([(identifier) (keyword)] @attribute . ":")
