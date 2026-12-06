; Delimiter-owned ranges include ArkUI component bodies as well as ordinary
; blocks, objects, argument lists and arrays. Do not capture the whole ArkUI
; expression: chained modifiers can extend past the body's closing brace.
; End before the closing delimiter so it aligns with the opening line.
(_
  "{"
  "}" @end) @indent

(_
  "["
  "]" @end) @indent

(_
  "("
  ")" @end) @indent
