; Tree-sitter highlighting for JSON5.
;

(comment) @comment

(string) @string

(number) @number

[(true) (false)] @boolean

(null) @constant.builtin

(identifier) @property

(member
  name: (string) @property.json_key)

["{" "}" "[" "]"] @punctuation.bracket

["," ":"] @punctuation.delimiter
