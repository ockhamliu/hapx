; Tree-sitter syntax highlights for ArkTS/ArkUI in Zed.

; Comments
(comment) @comment
((comment) @comment.doc
  (#match? @comment.doc "^/\\*\\*"))
(hash_bang_line) @comment

; Strings, templates and regular expressions
(string) @string
(template_string) @string
(regex) @string.regex
(escape_sequence) @string.escape

; Literals
(number) @number
(true) @boolean
(false) @boolean
(null) @constant @constant.builtin
(undefined) @constant @constant.builtin
(this) @variable.special
(super) @variable.special

; Type positions (generic first; declarations below override their own name)
(type_identifier) @type
(predefined_type) @type @type.builtin
(struct_declaration name: (type_identifier) @type)
(class_declaration name: (type_identifier) @type)
(abstract_class_declaration name: (type_identifier) @type)
(interface_declaration name: (type_identifier) @type)
(enum_declaration name: (identifier) @type)
(type_alias_declaration name: (type_identifier) @type)
(internal_module name: (identifier) @namespace)
(module name: (identifier) @namespace)
(namespace_import (identifier) @namespace)
(namespace_export (identifier) @namespace)

; Generic identifier/property captures. Everything more specific is below, so
; `Text('x').fontSize(30)` and `this.foo()` still read as members, not plain
; variables or properties.
(identifier) @variable
(property_identifier) @property
(private_property_identifier) @property

; Functions, methods and constructors
(function_declaration name: (identifier) @function)
(generator_function_declaration name: (identifier) @function)
(function_signature name: (identifier) @function)
(method_definition name: (property_identifier) @function @function.method)
(method_signature name: (property_identifier) @function @function.method)
(call_expression function: (identifier) @function)
(call_expression
  function: (member_expression property: (property_identifier) @function @function.method))
(new_expression constructor: (identifier) @constructor)

; Variables and parameters
(variable_declarator name: (identifier) @variable)
(required_parameter pattern: (identifier) @variable.parameter)
(required_parameter name: (identifier) @variable.parameter)
(optional_parameter pattern: (identifier) @variable.parameter)
(optional_parameter name: (identifier) @variable.parameter)
(shorthand_property_identifier) @variable
(property_signature name: (property_identifier) @property)

; Decorators: @Entry, @Component, @State, @Builder, @Watch, ...
(decorator "@" @punctuation.special)
(decorator (identifier) @attribute)

; ArkUI declarative UI: Column() { ... }, Text('x').fontSize(30), .width('100%')
(arkui_component_expression function: (identifier) @constructor)
(arkui_component_expression
  property: (property_identifier) @function @function.method)
(leading_dot_expression "." @punctuation.delimiter)

; Keywords
[
  "abstract"
  "as"
  "async"
  "await"
  "break"
  "case"
  "catch"
  "class"
  "const"
  "continue"
  "debugger"
  "declare"
  "default"
  "do"
  "else"
  "enum"
  "export"
  "extends"
  "finally"
  "for"
  "from"
  "function"
  "get"
  "if"
  "implements"
  "import"
  "interface"
  "is"
  "keyof"
  "lazy"
  "let"
  "namespace"
  "new"
  "of"
  "override"
  "private"
  "protected"
  "public"
  "readonly"
  "return"
  "satisfies"
  "set"
  "static"
  "struct"
  "switch"
  "throw"
  "try"
  "type"
  "var"
  "while"
  "with"
  "yield"
] @keyword

; Operators. Field-scoped token lists, because a `(_)` wildcard is impossible
; in these fields (they only admit anonymous tokens) and because an unqualified
; `<`/`>` would steal the angle brackets of generics.
(binary_expression
  operator: [
    "!="
    "!=="
    "%"
    "&"
    "&&"
    "*"
    "**"
    "+"
    "-"
    "/"
    "<"
    "<<"
    "<="
    "=="
    "==="
    ">"
    ">="
    ">>"
    ">>>"
    "??"
    "^"
    "in"
    "instanceof"
    "|"
    "||"
  ] @operator)
(unary_expression
  operator: [
    "!"
    "+"
    "-"
    "delete"
    "typeof"
    "void"
    "~"
  ] @operator)
(augmented_assignment_expression
  operator: [
    "%="
    "&&="
    "&="
    "**="
    "*="
    "+="
    "-="
    "/="
    "<<="
    ">>="
    ">>>="
    "??="
    "^="
    "|="
    "||="
  ] @operator)
(update_expression
  operator: [
    "++"
    "--"
  ] @operator)
(ternary_expression
  "?" @operator
  ":" @operator)
(assignment_expression "=" @operator)
(arrow_function "=>" @operator)

; Punctuation
["(" ")" "[" "]" "{" "}"] @punctuation.bracket
(type_arguments "<" @punctuation.bracket ">" @punctuation.bracket)
["," ";" ":"] @punctuation.delimiter
["." "?."] @punctuation.delimiter
"..." @punctuation.special
