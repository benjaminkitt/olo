(comment) @comment
(string) @string
(escape) @string.escape
(number) @number
(boolean) @boolean
(operator) @keyword.operator
(keyword) @keyword
["fn" "type" "use" "par" "for" "in" "limit"] @keyword

; These two modifiers can also be ordinary names.
((identifier) @keyword . (keyword) @_stage
 (#eq? @keyword "flat") (#eq? @_stage "for"))
((identifier) @keyword . (keyword) @_stage
 (#eq? @keyword "repeat") (#eq? @_stage "scan"))

((identifier) @type (#match? @type "^[A-Z]"))
((identifier) @type.builtin (#any-of? @type.builtin
 "int" "unit" "bool" "str" "bytes" "float" "json" "secret" "channel"
 "child" "staging" "descent" "database" "shared"))
(call name: (identifier) @function.call)
((identifier) @constant.builtin (#any-of? @constant.builtin "None" "Some" "Ok" "Err"))
(member name: (identifier) @property)
(member name: (identifier) @function.call (parentheses))
(import (identifier) @module)
(label name: (identifier) @attribute)
(type_declaration name: (identifier) @type)
(function_declaration name: (identifier) @function)
