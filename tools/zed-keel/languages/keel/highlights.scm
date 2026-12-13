; Comments
(line_comment) @comment
((line_comment) @comment.doc
  (#match? @comment.doc "^///"))
(block_comment) @comment

; Variables (base fallback)
(identifier) @variable

; Generic identifier heuristics (overridden by syntactic rules below)
((identifier) @type
  (#match? @type "^[A-Z][a-zA-Z0-9_]*$"))

((identifier) @type.builtin
  (#any-of? @type.builtin
    "Int" "Float" "Bool" "Byte" "String" "Bytes" "Unit"
    "Buf" "List" "Vec" "Map" "IntMap" "HeapMap" "HeapIntMap"
    "Set" "HeapSet" "Option" "Result" "Err"
    "Box" "Own" "Shared" "Weak" "Mutex" "RwLock" "Secret"
    "Self" "Task" "Chan"))

((identifier) @constant
  (#match? @constant "^[A-Z][A-Z0-9_]+$"))

((identifier) @constructor
  (#any-of? @constructor "Some" "None" "Ok" "Err"))

; Modules & imports
(module_path
  (identifier) @module)

(import_declaration
  alias: (identifier) @module)

; Types (after generic identifier heuristics so `Err` in type position is @type.builtin)
(type_identifier) @type

((type_identifier) @type.builtin
  (#any-of? @type.builtin
    "Int" "Float" "Bool" "Byte" "String" "Bytes" "Unit"
    "Buf" "List" "Vec" "Map" "IntMap" "HeapMap" "HeapIntMap"
    "Set" "HeapSet" "Option" "Result" "Err"
    "Box" "Own" "Shared" "Weak" "Mutex" "RwLock" "Secret"
    "Self" "Task" "Chan"))

(scoped_type_identifier
  path: (identifier) @module)

; Constants
(const_declaration
  name: (identifier) @constant)

; Enum variants
(enum_variant
  name: (identifier) @variant)

(enum_pattern
  variant: (identifier) @variant)

; Fields & properties
(field_declaration
  name: (identifier) @property)

(enum_variant_field
  name: (identifier) @property)

(struct_field_initializer
  name: (identifier) @property)

(field_expression
  field: (identifier) @property)

(field_expression
  field: (identifier) @variant
  (#match? @variant "^[A-Z][a-zA-Z0-9_]*$"))

(struct_literal
  name: (field_expression
    field: (identifier) @type))

(field_expression
  field: (tuple_index) @number)

(argument
  name: (identifier) @property)

; Parameters
(parameter
  name: (identifier) @variable.parameter)

(lambda_parameter
  name: (identifier) @variable.parameter)

; Special & builtin variables
(self_parameter) @variable.special
((identifier) @variable.special
  (#eq? @variable.special "self"))

(wildcard_pattern) @variable.builtin
((identifier) @variable.builtin
  (#eq? @variable.builtin "_"))

; Functions & methods
(function_declaration
  name: (identifier) @function)

(function_signature
  name: (identifier) @function)

(extern_function_declaration
  name: (identifier) @function)

(impl_declaration
  body: (declaration_list
    (function_declaration
      name: (identifier) @function.method)))

(trait_declaration
  body: (trait_declaration_list
    (function_declaration
      name: (identifier) @function.method)))

(trait_declaration
  body: (trait_declaration_list
    (function_signature
      name: (identifier) @function.method)))

(call_expression
  function: (identifier) @function.call)

(call_expression
  function: (field_expression
    field: (identifier) @function.method.call))

(call_expression
  function: (field_expression
    field: (identifier) @constructor
    (#match? @constructor "^[A-Z][a-zA-Z0-9_]*$")))

(call_expression
  function: (identifier) @constructor
  (#match? @constructor "^[A-Z][a-zA-Z0-9_]*$"))

(call_expression
  function: (identifier) @function.builtin
  (#any-of? @function.builtin
    "ok" "err" "assert" "assert_eq" "println" "print" "eprintln" "panic"))

; Keywords
[
  "module"
  "import"
  "as"
] @keyword.import

[
  "fn"
] @keyword.function

[
  "struct"
  "schema"
  "enum"
  "trait"
  "impl"
  "type"
  "opaque"
] @keyword.type

[
  (visibility_modifier)
  "mut"
  "inout"
  "extern"
  "unsafe"
] @keyword.modifier

[
  "let"
  "const"
  "capability"
  "defer"
  "with"
  "arena"
  "test"
] @keyword

[
  "if"
  "else"
  "match"
] @keyword.conditional

[
  "while"
  "for"
  "in"
  (break_statement)
  (continue_statement)
] @keyword.repeat

"return" @keyword.return

"catch" @keyword.exception

[
  "and"
  "or"
  "not"
] @keyword.operator

; Operators
[
  "+"
  "-"
  "*"
  "/"
  "%"
  "=="
  "!="
  "<"
  "<="
  ">"
  ">="
  "&&"
  "||"
  "!"
  "~"
  "&"
  "|"
  "^"
  "<<"
  ">>"
  ">>>"
  "="
  "+="
  "-="
  "*="
  "/="
  "|="
  "&="
  "^="
  ".."
  "..="
  "?"
  "??"
] @operator

; Punctuation
[
  "("
  ")"
  "["
  "]"
  "{"
  "}"
] @punctuation.bracket

[
  "."
  ","
  ":"
  ";"
  "->"
  "=>"
] @punctuation.delimiter

; Attributes (after keywords so @unsafe highlights as @attribute)
(attribute
  "@" @attribute
  name: _ @attribute)

; Literals
(integer_literal) @number
(float_literal) @number.float
(boolean_literal) @boolean
(char_literal) @character

(string_literal
  "\"" @string)
(string_content) @string

(raw_string_literal
  "\"\"\"" @string)
(raw_string_content) @string

(sql_literal
  "sql\"\"\"" @string.special
  "\"\"\"" @string.special)

(escape_sequence) @string.escape

; Interpolation delimiters (after punctuation.bracket)
(interpolation
  "{" @punctuation.special
  "}" @punctuation.special)
