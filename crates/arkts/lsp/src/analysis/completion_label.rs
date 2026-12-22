//! Completion labels for declarations: the plain name is what an accepted
//! completion inserts, while the item's *label* is the declaration the
//! reference editor shows beside it.
//!
//! The reference (DevEco `deveco.apptool.ets`) labels a scope or import
//! candidate with the declaration's rendered head, not with the bare name:
//! `Logger: LoggerUtil`, `buttonInfo: ButtonInfoModel[]`, `BreakpointUtil<T>`,
//! `getSampleList(selector: string): SampleList[]`, `eval(x: string): any`.
//! The applied text stays the name (`insertText`/`textEdit`), so this module
//! renders only presentation; every caller keeps the name in `filter_text` so
//! prefix matching and the replacement range are unaffected.
//!
//! The rules are syntactic by design: a declaration's written annotation, its
//! own type parameters, the shape of a literal initializer, and a narrow
//! return-type projection over a declaration's body. The projection reads only
//! forms whose type is decidable without resolution (a literal, `new X()`, a
//! parameter or annotated local, a call to a module function with a written
//! return, an awaited `Promise`, an enum member, or arithmetic over those).
//! Everything else falls back to the bare name rather than guessing.

use crate::syntax::ast::ItemKind;

/// The declaration-body facts a label reads beyond the signature.
///
/// `present` records whether the site has a brace body at all (an ambient
/// declaration has none). `text` is the body source, braces included, when it
/// could be read. `returns` maps a module-level function name to its written
/// return annotation and `enums` names the module's enums; both are the only
/// cross-declaration facts the single-return rules use.
pub(crate) struct BodyFacts<'a> {
    pub present: bool,
    pub text: Option<&'a str>,
    pub returns: &'a [(String, String)],
    pub enums: &'a [String],
}

/// Render the label completion shows for one declaration.
///
/// `name` is the local spelling the item inserts (the import binding's alias
/// when the declaration reached this file through one); `signature` is the
/// declaration's source head, from its first modifier through its name,
/// parameters, return type or declared type. It may still carry `export`/
/// `declare`/decorator prefixes.
///
/// `body` carries only the fact that a body exists; callers that can read its
/// source use [`declaration_label_with_body`] so an inferred return can render.
#[cfg(test)]
pub(crate) fn declaration_label(
    kind: ItemKind,
    name: &str,
    signature: &str,
    body: Option<bool>,
) -> Option<String> {
    declaration_label_with_body(
        kind,
        name,
        signature,
        body.map(|present| BodyFacts {
            present,
            text: None,
            returns: &[],
            enums: &[],
        }),
    )
}

/// [`declaration_label`] with the declaration's readable body facts.
pub(crate) fn declaration_label_with_body(
    kind: ItemKind,
    name: &str,
    signature: &str,
    body: Option<BodyFacts<'_>>,
) -> Option<String> {
    let async_function = is_async_signature(signature);
    let signature = collapse(signature);
    let signature = strip_modifiers(&signature);
    let signature = signature.trim_end_matches(';').trim_end();
    let signature = match kind {
        ItemKind::Function
        | ItemKind::ArrowFunction
        | ItemKind::Class
        | ItemKind::Struct
        | ItemKind::Interface
        | ItemKind::Annotation
        | ItemKind::Enum
        | ItemKind::Namespace => before_body(signature),
        _ => signature,
    };
    match kind {
        ItemKind::Function => function_label(name, signature, body, async_function),
        ItemKind::ArrowFunction => function_label(name, signature, body, async_function),
        ItemKind::Class | ItemKind::Struct | ItemKind::Interface | ItemKind::Annotation => {
            type_label(name, signature)
        }
        ItemKind::Const | ItemKind::Let | ItemKind::Var | ItemKind::Field => {
            value_label(kind, name, signature)
        }
        ItemKind::Enum | ItemKind::EnumMember | ItemKind::Namespace | ItemKind::TypeAlias => {
            Some(name.to_owned())
        }
        _ => None,
    }
}

/// Whether the declaration carries `async` before its `function` keyword.
fn is_async_signature(signature: &str) -> bool {
    signature
        .split(|character: char| {
            !(character.is_alphanumeric() || character == '_' || character == '$')
        })
        .take_while(|word| *word != "function")
        .any(|word| word == "async")
}

/// Render a parameter's label (`selectedValues: string[]`). A parameter has no
/// [`ItemKind`] of its own; a default widens like a mutable binding.
pub(crate) fn parameter_label(name: &str, signature: &str) -> Option<String> {
    let signature = collapse(signature);
    let signature = strip_modifiers(&signature);
    value_label(ItemKind::Let, name, signature)
}

/// Collapse whitespace runs to one space, so a signature written across lines
/// renders on one line.
fn collapse(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

const MODIFIERS: &[&str] = &[
    "export",
    "default",
    "declare",
    "abstract",
    "async",
    "public",
    "private",
    "protected",
    "readonly",
    "static",
    "override",
    "const",
    "let",
    "var",
    "function",
    "class",
    "struct",
    "interface",
    "enum",
    "namespace",
    "module",
    "type",
    "annotation",
];

/// The declaration's head: everything before its body brace. A nested
/// function or class bound by the scope tree has no [`ItemEntry`] to read a
/// pre-body signature from, so its own span is cut here.
///
/// [`ItemEntry`]: crate::analysis::item_tree::ItemEntry
fn before_body(signature: &str) -> &str {
    let bytes = signature.as_bytes();
    let mut depth = 0usize;
    let mut quote = None;
    let mut escaped = false;
    for (index, byte) in bytes.iter().copied().enumerate() {
        if let Some(active) = quote {
            if escaped {
                escaped = false;
            } else if byte == b'\\' {
                escaped = true;
            } else if byte == active {
                quote = None;
            }
            continue;
        }
        match byte {
            b'\'' | b'"' | b'`' => quote = Some(byte),
            b'(' | b'[' | b'<' => depth += 1,
            b')' | b']' | b'>' => depth = depth.saturating_sub(1),
            b'{' if depth == 0 => return &signature[..index],
            _ => {}
        }
    }
    signature
}

/// Drop a declaration's leading decorators and modifiers: `@Builder export
/// declare function f` → `f`, `export class C<T>` → `C<T>`.
fn strip_modifiers(signature: &str) -> &str {
    let mut rest = signature.trim_start();
    loop {
        if let Some(after) = rest.strip_prefix('@') {
            let name_end = after
                .find(|character: char| {
                    !(character.is_alphanumeric()
                        || character == '_'
                        || character == '$'
                        || character == '.')
                })
                .unwrap_or(after.len());
            rest = after[name_end..].trim_start();
            if let Some(after_open) = rest.strip_prefix('(') {
                rest = matching_close(after_open, '(', ')')
                    .map_or(rest, |close| after_open[close + 1..].trim_start());
            }
            continue;
        }
        let word_end = rest
            .find(|character: char| {
                !(character.is_alphanumeric() || character == '_' || character == '$')
            })
            .unwrap_or(rest.len());
        let word = &rest[..word_end];
        if MODIFIERS.contains(&word) {
            rest = rest[word_end..].trim_start();
            continue;
        }
        return rest;
    }
}

/// The leading identifier (the declaration's own name token).
fn leading_ident(text: &str) -> Option<(&str, &str)> {
    let start = text.len() - text.trim_start().len();
    let text = &text[start..];
    let first = text.chars().next()?;
    if !(first.is_alphabetic() || first == '_' || first == '$') {
        return None;
    }
    let end = text
        .find(|character: char| {
            !(character.is_alphanumeric() || character == '_' || character == '$')
        })
        .unwrap_or(text.len());
    Some((&text[..end], &text[end..]))
}

/// Render a function head. A written return type wins. Without one, an ambient
/// declaration is `void`; a body is projected through [`inferred_return`],
/// which answers only for the decidable body shapes and keeps the bare name for
/// everything else.
fn function_label(
    name: &str,
    signature: &str,
    body: Option<BodyFacts<'_>>,
    async_function: bool,
) -> Option<String> {
    let (_, after_name) = leading_ident(signature)?;
    let mut rest = after_name.trim_start();
    let generics = if let Some(inner) = rest.strip_prefix('<') {
        let close = matching_angle(inner)?;
        let generics = &inner[..close];
        rest = inner[close + 1..].trim_start();
        format!("<{generics}>")
    } else {
        String::new()
    };
    let after_open = rest.strip_prefix('(')?;
    let close = matching_close(after_open, '(', ')')?;
    let parameters = &after_open[..close];
    let tail = after_open[close + 1..].trim_start();
    let returns = tail
        .strip_prefix(':')
        .map_or_else(String::new, |returns| returns.trim().to_owned());
    let returns = if returns.is_empty() {
        match body {
            // An unreadable site cannot decide whether the declaration is
            // ambient, so the label stays bare.
            None => return None,
            Some(facts) if !facts.present => "void".to_owned(),
            Some(facts) => inferred_return(&facts, parameters, async_function)?,
        }
    } else {
        reference_type_spelling(&returns)
    };
    Some(format!(
        "{name}{generics}({}): {returns}",
        optional_parameters(parameters)
    ))
}

/// The return type of a body, or `None` when its shape is not decidable.
///
/// A body with no value return is `void`. A body with exactly one value return
/// at its top level is that expression's type. Every other shape — several
/// returns, a return inside a branch, an attribute chain, an unresolved
/// expression — is left to the bare name.
fn inferred_return(
    facts: &BodyFacts<'_>,
    parameters: &str,
    async_function: bool,
) -> Option<String> {
    let body = facts.text?.trim();
    let inner = body.strip_prefix('{')?.strip_suffix('}')?;
    let body = strip_comments(inner);
    let body = body.trim();
    if body.is_empty() {
        return Some(async_return("void", async_function));
    }
    // An `@Extend` body is an attribute chain (`.width(…)…`), not statements.
    if body.starts_with('.') {
        return None;
    }
    let returns = returns_in(body);
    let values: Vec<_> = returns
        .iter()
        .filter(|(_, expression)| !expression.trim().is_empty())
        .collect();
    if values.is_empty() {
        return Some(async_return("void", async_function));
    }
    if values.len() != 1 || values[0].0 != 0 {
        return None;
    }
    let inferred = expression_type(&values[0].1, parameters, body, facts, 0)?;
    Some(async_return(
        &reference_type_spelling(&inferred),
        async_function,
    ))
}

/// `async` wraps a non-`Promise` return in the promise the reference shows.
fn async_return(returned: &str, async_function: bool) -> String {
    if async_function && !returned.starts_with("Promise<") {
        format!("Promise<{returned}>")
    } else {
        returned.to_owned()
    }
}

/// `a: T = 1, b = 2` → `a?: T, b?`: a default makes the parameter optional and
/// its annotation stays verbatim (widening a default's inferred type is the
/// checker's answer, not this projection's).
fn optional_parameters(parameters: &str) -> String {
    split_top_level(parameters, ',')
        .into_iter()
        .map(|parameter| {
            let parameter = parameter.trim();
            if parameter.is_empty() {
                return String::new();
            }
            let Some(default) = top_level_byte(parameter, b'=') else {
                return parameter.to_owned();
            };
            if parameter.as_bytes().get(default + 1) == Some(&b'>') {
                return parameter.to_owned();
            }
            let prefix = parameter[..default].trim_end();
            if prefix.ends_with('?') || prefix.contains("?:") {
                prefix.to_owned()
            } else if let Some(colon) = prefix.find(':') {
                format!("{}?{}", &prefix[..colon], &prefix[colon..])
            } else {
                match initializer_type(ItemKind::Let, parameter[default + 1..].trim()) {
                    Some(ty) => format!("{prefix}?: {ty}"),
                    None => format!("{prefix}?"),
                }
            }
        })
        .filter(|parameter| !parameter.is_empty())
        .collect::<Vec<_>>()
        .join(", ")
}

fn type_label(name: &str, signature: &str) -> Option<String> {
    let (_, after_name) = leading_ident(signature)?;
    let rest = after_name.trim_start();
    let generics = if let Some(inner) = rest.strip_prefix('<') {
        let close = matching_angle(inner)?;
        let parameters = &inner[..close];
        // The reference instantiates a defaulted type argument
        // (`BusinessError<void>`); this projection cannot, so the bare name is
        // safer than a default that would be presented as the instantiation.
        if split_top_level(parameters, ',')
            .iter()
            .any(|parameter| top_level_byte(parameter, b'=').is_some())
        {
            return None;
        }
        format!("<{parameters}>")
    } else {
        String::new()
    };
    Some(format!("{name}{generics}"))
}

fn value_label(kind: ItemKind, name: &str, signature: &str) -> Option<String> {
    let (_, after_name) = leading_ident(signature)?;
    let mut rest = after_name.trim_start();
    let optional = if let Some(after_mark) = rest.strip_prefix('?') {
        rest = after_mark.trim_start();
        "?"
    } else {
        ""
    };
    if let Some(after_colon) = rest.strip_prefix(':') {
        let end = top_level_end(after_colon)
            .min(top_level_assign(after_colon).unwrap_or(after_colon.len()));
        let declared = &after_colon[..end];
        let declared = declared.trim();
        if declared.is_empty() {
            return None;
        }
        return Some(format!(
            "{name}{optional}: {}",
            reference_type_spelling(declared)
        ));
    }
    let initializer = rest.strip_prefix('=')?.trim_start();
    let initializer = &initializer[..top_level_end(initializer)];
    let ty = initializer_type(kind, initializer)?;
    Some(format!("{name}{optional}: {ty}"))
}

/// The end of the first top-level declarator fragment: a `,`, `;` or the
/// declaration's end. Nesting (`()`, `[]`, `{}`, `<>`) and string literals are
/// skipped, so an object literal's members and an arrow's `=>` do not split it.
fn top_level_end(text: &str) -> usize {
    let bytes = text.as_bytes();
    let mut depth = 0usize;
    let mut quote = None;
    let mut escaped = false;
    let mut index = 0usize;
    while index < bytes.len() {
        let byte = bytes[index];
        if let Some(active) = quote {
            if escaped {
                escaped = false;
            } else if byte == b'\\' {
                escaped = true;
            } else if byte == active {
                quote = None;
            }
            index += 1;
            continue;
        }
        match byte {
            b'\'' | b'"' | b'`' => quote = Some(byte),
            b'(' | b'[' | b'{' => depth += 1,
            b')' | b']' | b'}' => depth = depth.saturating_sub(1),
            b'<' => depth += 1,
            // An arrow's `=>` is not a generic's close.
            b'>' if bytes.get(index + 1) != Some(&b'=') => {
                depth = depth.saturating_sub(1);
            }
            b',' | b';' if depth == 0 => return index,
            _ => {}
        }
        index += 1;
    }
    text.len()
}

/// The type a literal initializer pins down without resolution. `const` keeps
/// the literal's own type (`"[VideoPlayer]"`, `39.5`); a mutable binding
/// widens it (`string`, `number`); `new X(…)` names `X`; an array literal
/// takes its element's widened type.
fn initializer_type(kind: ItemKind, initializer: &str) -> Option<String> {
    let initializer = initializer.trim();
    let initializer = initializer
        .strip_suffix(';')
        .unwrap_or(initializer)
        .trim_end();
    if let Some(after_new) = initializer.strip_prefix("new ") {
        let (path, _) = leading_path(after_new)?;
        return Some(path);
    }
    if initializer.starts_with('[') {
        let inner = initializer.strip_prefix('[')?.strip_suffix(']')?;
        let elements = split_top_level(inner, ',');
        let first = elements.first()?.trim();
        if first.is_empty() {
            return None;
        }
        // Array element literals widen: `['a']` is `string[]`, not `'a'[]`.
        let element = initializer_type(ItemKind::Let, first)?;
        return Some(format!("{element}[]"));
    }
    if initializer.starts_with('{') {
        return None;
    }
    let widen = |literal: &str, widened: &str| {
        if kind == ItemKind::Const {
            literal.to_owned()
        } else {
            widened.to_owned()
        }
    };
    if let Some(literal) = string_literal(initializer) {
        return Some(widen(literal, "string"));
    }
    if initializer.starts_with('`') {
        return Some("string".to_owned());
    }
    if initializer == "true" || initializer == "false" {
        return Some(widen(initializer, "boolean"));
    }
    if is_number_literal(initializer) {
        return Some(widen(initializer, "number"));
    }
    None
}

/// A qualified identifier path (`PreferencesUtil`, `image.PixelMap`).
fn leading_path(text: &str) -> Option<(String, &str)> {
    let text = text.trim_start();
    let end = text
        .find(|character: char| {
            !(character.is_alphanumeric()
                || character == '_'
                || character == '$'
                || character == '.')
        })
        .unwrap_or(text.len());
    let path = &text[..end];
    let path = path.strip_suffix('.').unwrap_or(path);
    (!path.is_empty()).then_some((path.to_owned(), &text[end..]))
}

fn string_literal(text: &str) -> Option<&str> {
    if !(text.starts_with('"') || text.starts_with('\'')) {
        return None;
    }
    let quote = text.as_bytes()[0];
    let end = text.as_bytes()[1..]
        .iter()
        .position(|byte| *byte == quote)?;
    // Only a literal that is the whole initializer has a literal type.
    (text[1 + end + 1..].trim().is_empty()).then_some(text)
}

fn is_number_literal(text: &str) -> bool {
    let text = text.strip_prefix('-').unwrap_or(text);
    !text.is_empty()
        && text.chars().all(|character| {
            character.is_ascii_digit()
                || matches!(
                    character,
                    '.' | 'e' | 'E' | 'x' | 'X' | 'a'..='f' | 'A'..='F'
                )
        })
        && text.chars().any(|character| character.is_ascii_digit())
}

/// The byte index of the first `close` that balances `text`'s opening
/// delimiter, where `text` starts *after* that opening delimiter. `None` when
/// unbalanced.
fn matching_close(text: &str, open: char, close: char) -> Option<usize> {
    let mut depth = 0usize;
    let mut quote = None;
    let mut escaped = false;
    for (offset, character) in text.char_indices() {
        if let Some(active) = quote {
            if escaped {
                escaped = false;
            } else if character == '\\' {
                escaped = true;
            } else if character == active {
                quote = None;
            }
            continue;
        }
        if character == '\'' || character == '"' || character == '`' {
            quote = Some(character);
        } else if character == open {
            depth += 1;
        } else if character == close {
            if depth == 0 {
                return Some(offset);
            }
            depth -= 1;
        }
    }
    None
}

/// The byte index of `text`'s matching `>`, where `text` is the text after the
/// opening `<`.
fn matching_angle(text: &str) -> Option<usize> {
    let mut depth = 0usize;
    let mut quote = None;
    let mut escaped = false;
    for (offset, character) in text.char_indices() {
        if let Some(active) = quote {
            if escaped {
                escaped = false;
            } else if character == '\\' {
                escaped = true;
            } else if character == active {
                quote = None;
            }
            continue;
        }
        match character {
            '\'' | '"' | '`' => quote = Some(character),
            '<' => depth += 1,
            '>' => {
                if depth == 0 {
                    return Some(offset);
                }
                depth -= 1;
            }
            _ => {}
        }
    }
    None
}

fn split_top_level(text: &str, separator: char) -> Vec<&str> {
    let mut parts = Vec::new();
    let mut start = 0usize;
    let mut depth = 0usize;
    let mut quote = None;
    let mut escaped = false;
    for (offset, character) in text.char_indices() {
        if let Some(active) = quote {
            if escaped {
                escaped = false;
            } else if character == '\\' {
                escaped = true;
            } else if character == active {
                quote = None;
            }
            continue;
        }
        match character {
            '\'' | '"' | '`' => quote = Some(character),
            '(' | '[' | '{' | '<' => depth += 1,
            ')' | ']' | '}' | '>' => depth = depth.saturating_sub(1),
            _ if character == separator && depth == 0 => {
                parts.push(&text[start..offset]);
                start = offset + character.len_utf8();
            }
            _ => {}
        }
    }
    parts.push(&text[start..]);
    parts
}

/// The first top-level `=` that is an assignment, not an arrow's `=>`.
fn top_level_assign(text: &str) -> Option<usize> {
    let bytes = text.as_bytes();
    let mut depth = 0usize;
    let mut quote = None;
    let mut escaped = false;
    for (index, byte) in bytes.iter().copied().enumerate() {
        if let Some(active) = quote {
            if escaped {
                escaped = false;
            } else if byte == b'\\' {
                escaped = true;
            } else if byte == active {
                quote = None;
            }
            continue;
        }
        match byte {
            b'\'' | b'"' | b'`' => quote = Some(byte),
            b'(' | b'[' | b'{' | b'<' => depth += 1,
            b')' | b']' | b'}' | b'>' => depth = depth.saturating_sub(1),
            b'=' if depth == 0 && bytes.get(index + 1) != Some(&b'>') => return Some(index),
            _ => {}
        }
    }
    None
}

/// The first top-level `needle` byte, skipping nesting and literals.
fn top_level_byte(text: &str, needle: u8) -> Option<usize> {
    let bytes = text.as_bytes();
    let mut depth = 0usize;
    let mut quote = None;
    let mut escaped = false;
    for (index, byte) in bytes.iter().copied().enumerate() {
        if let Some(active) = quote {
            if escaped {
                escaped = false;
            } else if byte == b'\\' {
                escaped = true;
            } else if byte == active {
                quote = None;
            }
            continue;
        }
        match byte {
            b'\'' | b'"' | b'`' => quote = Some(byte),
            b'(' | b'[' | b'{' | b'<' => depth += 1,
            b')' | b']' | b'}' | b'>' => depth = depth.saturating_sub(1),
            _ if byte == needle && depth == 0 => return Some(index),
            _ => {}
        }
    }
    None
}

/// Remove `//` and `/* … */` comments while preserving strings and templates,
/// so statement scanning cannot mistake a comment for a declaration.
fn strip_comments(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut characters = text.char_indices().peekable();
    let mut quote = None;
    let mut escaped = false;
    while let Some((_, character)) = characters.next() {
        if let Some(active) = quote {
            out.push(character);
            if escaped {
                escaped = false;
            } else if character == '\\' {
                escaped = true;
            } else if character == active {
                quote = None;
            }
            continue;
        }
        if matches!(character, '\'' | '"' | '`') {
            quote = Some(character);
            out.push(character);
            continue;
        }
        if character == '/' {
            match characters.peek().map(|(_, next)| *next) {
                Some('/') => {
                    characters.next();
                    for (_, next) in characters.by_ref() {
                        if next == '\n' {
                            out.push('\n');
                            break;
                        }
                    }
                    continue;
                }
                Some('*') => {
                    characters.next();
                    let mut previous = '\0';
                    for (_, next) in characters.by_ref() {
                        if previous == '*' && next == '/' {
                            break;
                        }
                        previous = next;
                    }
                    out.push(' ');
                    continue;
                }
                _ => {}
            }
        }
        out.push(character);
    }
    out
}

/// Every `return` in `body`: its enclosing brace depth (0 is the function's own
/// statement level) and its expression (empty for a bare `return;`).
fn returns_in(body: &str) -> Vec<(usize, String)> {
    let bytes = body.as_bytes();
    let mut returns = Vec::new();
    let mut depth = 0usize;
    let mut quote = None;
    let mut escaped = false;
    let mut index = 0usize;
    while index < bytes.len() {
        let byte = bytes[index];
        if let Some(active) = quote {
            if escaped {
                escaped = false;
            } else if byte == b'\\' {
                escaped = true;
            } else if byte == active {
                quote = None;
            }
            index += 1;
            continue;
        }
        match byte {
            b'\'' | b'"' | b'`' => {
                quote = Some(byte);
                index += 1;
            }
            b'{' => {
                depth += 1;
                index += 1;
            }
            b'}' => {
                depth = depth.saturating_sub(1);
                index += 1;
            }
            _ if word_at(bytes, index, "return") => {
                let mut start = index + "return".len();
                while start < bytes.len() && bytes[start].is_ascii_whitespace() {
                    start += 1;
                }
                if start < bytes.len() && bytes[start] == b';' {
                    returns.push((depth, String::new()));
                    index = start + 1;
                    continue;
                }
                let (expression, next) = statement_expression(body, start);
                returns.push((depth, expression));
                index = next;
            }
            _ => index += 1,
        }
    }
    returns
}

/// The expression starting at `start`, up to the statement's `;`, its line end
/// or the closing brace of its block.
fn statement_expression(body: &str, start: usize) -> (String, usize) {
    let bytes = body.as_bytes();
    let mut depth = 0usize;
    let mut quote = None;
    let mut escaped = false;
    let mut index = start;
    while index < bytes.len() {
        let byte = bytes[index];
        if let Some(active) = quote {
            if escaped {
                escaped = false;
            } else if byte == b'\\' {
                escaped = true;
            } else if byte == active {
                quote = None;
            }
            index += 1;
            continue;
        }
        match byte {
            b'\'' | b'"' | b'`' => quote = Some(byte),
            b'(' | b'[' | b'{' => depth += 1,
            b')' | b']' => depth = depth.saturating_sub(1),
            b'}' if depth == 0 => break,
            b'}' => depth = depth.saturating_sub(1),
            b';' if depth == 0 => {
                index += 1;
                break;
            }
            b'\n' if depth == 0 => {
                index += 1;
                break;
            }
            _ => {}
        }
        index += 1;
    }
    (body[start..index].trim().to_owned(), index)
}

/// A whole-word match of `needle` at `index`.
fn word_at(bytes: &[u8], index: usize, needle: &str) -> bool {
    if !bytes[index..].starts_with(needle.as_bytes()) {
        return false;
    }
    let before_ok = index == 0 || !is_ident_byte(bytes[index - 1]);
    let after = index + needle.len();
    let after_ok = after >= bytes.len() || !is_ident_byte(bytes[after]);
    before_ok && after_ok
}

fn is_ident_byte(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'$'
}

/// The type of one return expression, or `None` when the expression is outside
/// the decidable subset.
fn expression_type(
    expression: &str,
    parameters: &str,
    body: &str,
    facts: &BodyFacts<'_>,
    depth: usize,
) -> Option<String> {
    if depth > 8 {
        return None;
    }
    let mut expression = expression.trim();
    expression = expression
        .strip_suffix(';')
        .unwrap_or(expression)
        .trim_end();
    while expression.starts_with('(') {
        let close = matching_close(&expression[1..], '(', ')')?;
        if close + 2 != expression.len() {
            break;
        }
        expression = expression[1..1 + close].trim();
    }
    if expression.is_empty() {
        return None;
    }
    if let Some(rest) = expression.strip_prefix("await ") {
        let awaited = expression_type(rest, parameters, body, facts, depth + 1)?;
        return Some(unwrap_promise(&awaited));
    }
    if let Some(rest) = expression.strip_prefix("new ") {
        return leading_path(rest).map(|(path, _)| path);
    }
    if expression.starts_with('`') && expression.ends_with('`') && expression.len() > 1 {
        return Some("string".to_owned());
    }
    if string_literal(expression).is_some() {
        return Some("string".to_owned());
    }
    if expression == "true" || expression == "false" {
        return Some("boolean".to_owned());
    }
    if is_number_literal(expression) {
        return Some("number".to_owned());
    }
    if expression == "NaN" || expression == "Infinity" {
        return Some("number".to_owned());
    }
    if expression.starts_with('[') && expression.ends_with(']') {
        let inner = &expression[1..expression.len() - 1];
        let mut element = None;
        for part in split_top_level(inner, ',') {
            let part = part.trim();
            if part.is_empty() {
                continue;
            }
            let ty = expression_type(part, parameters, body, facts, depth + 1)?;
            match &element {
                Some(existing) if existing != &ty => return None,
                Some(_) => {}
                None => element = Some(ty),
            }
        }
        return element.map(|ty| format!("{ty}[]"));
    }
    if expression.starts_with('{') {
        return None;
    }
    if let Some((at, _)) = top_level_operator(expression, &[" as "]) {
        let cast = expression[at + 4..].trim();
        return is_type_spelling(cast).then(|| cast.to_owned());
    }
    if let Some((at, operator)) = top_level_operator(expression, &["||", "&&"]) {
        let left = expression_type(&expression[..at], parameters, body, facts, depth + 1)?;
        let right = expression_type(
            &expression[at + operator.len()..],
            parameters,
            body,
            facts,
            depth + 1,
        )?;
        return (left == "boolean" && right == "boolean").then(|| "boolean".to_owned());
    }
    if top_level_operator(
        expression,
        &["===", "!==", "==", "!=", "<=", ">=", "<", ">"],
    )
    .is_some()
    {
        return Some("boolean".to_owned());
    }
    if let Some((at, operator)) = top_level_operator(expression, &["+", "-", "*", "/", "%"]) {
        let left = expression_type(&expression[..at], parameters, body, facts, depth + 1)?;
        let right = expression_type(
            &expression[at + operator.len()..],
            parameters,
            body,
            facts,
            depth + 1,
        )?;
        return match operator {
            "+" if left == "string" || right == "string" => Some("string".to_owned()),
            _ if left == "number" && right == "number" => Some("number".to_owned()),
            _ => None,
        };
    }
    if expression.starts_with('!') && !expression.starts_with("!=") {
        return Some("boolean".to_owned());
    }
    if let Some(rest) = expression.strip_prefix("typeof ") {
        expression_type(rest, parameters, body, facts, depth + 1)?;
        return Some("string".to_owned());
    }
    if let Some((callee, _arguments)) = call_parts(expression) {
        let declared = facts
            .returns
            .iter()
            .find(|(name, _)| name.as_str() == callee || callee.ends_with(&format!(".{name}")))
            .map(|(_, returns)| returns.as_str())?;
        return Some(declared.to_owned());
    }
    let (path, rest) = leading_path(expression)?;
    if !rest.trim().is_empty() {
        return None;
    }
    if let Some((namespace, member)) = path.split_once('.') {
        if member.is_empty() {
            return None;
        }
        return facts
            .enums
            .iter()
            .any(|name| name == namespace)
            .then(|| namespace.to_owned());
    }
    if let Some(ty) = local_type(body, &path, parameters, facts, depth) {
        return Some(ty);
    }
    parameter_types(parameters)
        .into_iter()
        .find(|(name, _)| name == &path)
        .map(|(_, ty)| ty)
}

/// The reference spells `Array<T>` as `T[]`; rewriting it here keeps scope
/// labels in the same spelling the member renderer already uses.
fn reference_type_spelling(spelled: &str) -> String {
    let spelled = spelled.trim();
    if let Some(inner) = spelled.strip_prefix("Array<")
        && let Some(close) = matching_angle(inner)
        && close + "Array<".len() + 1 == spelled.len()
    {
        return format!("{}[]", reference_type_spelling(&inner[..close]));
    }
    spelled.to_owned()
}

/// `Promise<T>` → `T`; every other spelling is unchanged.
fn unwrap_promise(spelled: &str) -> String {
    if let Some(inner) = spelled.strip_prefix("Promise<")
        && let Some(inner) = inner.strip_suffix('>')
        && !inner.contains('<')
    {
        return inner.trim().to_owned();
    }
    spelled.to_owned()
}

/// A call expression split into its callee path and argument text.
fn call_parts(expression: &str) -> Option<(&str, &str)> {
    let open = expression.find('(')?;
    if open == 0 {
        return None;
    }
    let close = matching_close(&expression[open + 1..], '(', ')')?;
    if open + 1 + close + 1 != expression.len() {
        return None;
    }
    let callee = expression[..open].trim();
    if callee.is_empty()
        || !callee
            .chars()
            .all(|character| character.is_alphanumeric() || matches!(character, '_' | '$' | '.'))
    {
        return None;
    }
    Some((callee, &expression[open + 1..open + 1 + close]))
}

/// Whether `text` looks like one written type path (no operators or calls).
fn is_type_spelling(text: &str) -> bool {
    !text.is_empty()
        && text.chars().all(|character| {
            character.is_alphanumeric()
                || matches!(
                    character,
                    '_' | '$' | '.' | '<' | '>' | '[' | ']' | '|' | ',' | ' '
                )
        })
}

/// Parse `a: T, b?: U, c = 1` into name/type pairs.
fn parameter_types(parameters: &str) -> Vec<(String, String)> {
    let mut types = Vec::new();
    for parameter in split_top_level(parameters, ',') {
        let parameter = parameter.trim();
        if parameter.is_empty() || parameter.starts_with("...") {
            continue;
        }
        if let Some(colon) = top_level_byte(parameter, b':') {
            let name = parameter[..colon].trim().trim_end_matches('?').trim();
            let mut annotation = &parameter[colon + 1..];
            if let Some(assign) = top_level_assign(annotation) {
                annotation = &annotation[..assign];
            }
            if !name.is_empty() && !annotation.trim().is_empty() {
                types.push((name.to_owned(), annotation.trim().to_owned()));
            }
            continue;
        }
        if let Some(assign) = top_level_assign(parameter) {
            let name = parameter[..assign].trim();
            if let Some(ty) = initializer_type(ItemKind::Let, parameter[assign + 1..].trim()) {
                types.push((name.to_owned(), ty));
            }
        }
    }
    types
}

/// The written or literal type of a local declared before the return.
fn local_type(
    body: &str,
    name: &str,
    parameters: &str,
    facts: &BodyFacts<'_>,
    depth: usize,
) -> Option<String> {
    let bytes = body.as_bytes();
    let mut index = 0usize;
    let mut quote = None;
    let mut escaped = false;
    let mut found: Option<String> = None;
    while index < bytes.len() {
        let byte = bytes[index];
        if let Some(active) = quote {
            if escaped {
                escaped = false;
            } else if byte == b'\\' {
                escaped = true;
            } else if byte == active {
                quote = None;
            }
            index += 1;
            continue;
        }
        if matches!(byte, b'\'' | b'"' | b'`') {
            quote = Some(byte);
            index += 1;
            continue;
        }
        let keyword = ["let", "const", "var"]
            .into_iter()
            .find(|keyword| word_at(bytes, index, keyword));
        let Some(keyword) = keyword else {
            index += 1;
            continue;
        };
        let mut cursor = index + keyword.len();
        while cursor < bytes.len() && bytes[cursor].is_ascii_whitespace() {
            cursor += 1;
        }
        let name_start = cursor;
        while cursor < bytes.len() && is_ident_byte(bytes[cursor]) {
            cursor += 1;
        }
        if &body[name_start..cursor] != name {
            index = cursor.max(index + 1);
            continue;
        }
        while cursor < bytes.len() && bytes[cursor].is_ascii_whitespace() {
            cursor += 1;
        }
        if bytes.get(cursor) == Some(&b'?') {
            cursor += 1;
            while cursor < bytes.len() && bytes[cursor].is_ascii_whitespace() {
                cursor += 1;
            }
        }
        let ty = match bytes.get(cursor) {
            Some(b':') => {
                let start = cursor + 1;
                let end = declaration_end(body, start);
                let end = top_level_assign(&body[start..end]).map_or(end, |at| start + at);
                let annotation = body[start..end].trim();
                (!annotation.is_empty()).then(|| annotation.to_owned())
            }
            Some(b'=') => {
                let start = cursor + 1;
                let end = declaration_end(body, start);
                expression_type(body[start..end].trim(), parameters, body, facts, depth + 1)
            }
            _ => None,
        };
        let Some(ty) = ty else {
            index = cursor.max(index + 1);
            continue;
        };
        match &found {
            Some(existing) if existing != &ty => return None,
            Some(_) => {}
            None => found = Some(ty),
        }
        index = cursor.max(index + 1);
    }
    found
}

/// The end of a type or initializer written after a declaration's `:`/`=`.
fn declaration_end(body: &str, start: usize) -> usize {
    let bytes = body.as_bytes();
    let mut depth = 0usize;
    let mut quote = None;
    let mut escaped = false;
    let mut index = start;
    while index < bytes.len() {
        let byte = bytes[index];
        if let Some(active) = quote {
            if escaped {
                escaped = false;
            } else if byte == b'\\' {
                escaped = true;
            } else if byte == active {
                quote = None;
            }
            index += 1;
            continue;
        }
        match byte {
            b'\'' | b'"' | b'`' => quote = Some(byte),
            b'(' | b'[' | b'{' | b'<' => depth += 1,
            b')' | b']' | b'>' => depth = depth.saturating_sub(1),
            b'}' if depth == 0 => break,
            b';' | b'\n' if depth == 0 => break,
            _ => {}
        }
        index += 1;
    }
    index
}

/// The rightmost top-level occurrence of any candidate operator.
fn top_level_operator<'a>(text: &str, candidates: &'a [&'a str]) -> Option<(usize, &'a str)> {
    let bytes = text.as_bytes();
    let mut depth = 0usize;
    let mut quote = None;
    let mut escaped = false;
    let mut best: Option<(usize, &'a str)> = None;
    let mut index = 0usize;
    while index < bytes.len() {
        let byte = bytes[index];
        if let Some(active) = quote {
            if escaped {
                escaped = false;
            } else if byte == b'\\' {
                escaped = true;
            } else if byte == active {
                quote = None;
            }
            index += 1;
            continue;
        }
        match byte {
            b'\'' | b'"' | b'`' => {
                quote = Some(byte);
                index += 1;
                continue;
            }
            b'(' | b'[' | b'{' => {
                depth += 1;
                index += 1;
                continue;
            }
            b')' | b']' | b'}' => {
                depth = depth.saturating_sub(1);
                index += 1;
                continue;
            }
            _ => {}
        }
        if depth == 0 {
            for candidate in candidates {
                if text[index..].starts_with(candidate)
                    && operator_boundary(text, index, candidate)
                    && best.is_none_or(|(at, _)| index > at)
                {
                    best = Some((index, candidate));
                }
            }
        }
        index += 1;
    }
    best
}

/// Whether an operator occurrence is not part of a longer token.
fn operator_boundary(text: &str, index: usize, operator: &str) -> bool {
    if operator == " as " {
        return true;
    }
    let bytes = text.as_bytes();
    let before_ok = index == 0 || !is_ident_byte(bytes[index - 1]);
    let after = index + operator.len();
    let after_ok = after >= bytes.len() || !is_ident_byte(bytes[after]);
    before_ok && after_ok
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A declaration with no body fact: a function without a return annotation
    /// renders the bare name, which is the conservative default.
    fn label(kind: ItemKind, name: &str, signature: &str) -> Option<String> {
        declaration_label(kind, name, signature, None)
    }

    #[test]
    fn a_function_renders_its_parameters_and_declared_return_type() {
        assert_eq!(
            label(
                ItemKind::Function,
                "getSampleList",
                "export function getSampleList(selector: string): SampleList[]"
            ),
            Some("getSampleList(selector: string): SampleList[]".to_owned())
        );
        assert_eq!(
            declaration_label(
                ItemKind::Function,
                "buildRouterModel",
                "export declare function buildRouterModel(routerName: string, param?: object);",
                Some(false)
            ),
            Some("buildRouterModel(routerName: string, param?: object): void".to_owned())
        );
    }

    #[test]
    fn a_default_parameter_becomes_an_optional_one() {
        assert_eq!(
            label(
                ItemKind::Function,
                "render",
                "function render(title: string = ')', flag = true, count: number = 1): void"
            ),
            Some("render(title?: string, flag?: boolean, count?: number): void".to_owned())
        );
    }

    #[test]
    fn a_generic_function_keeps_its_own_type_parameters() {
        assert_eq!(
            label(
                ItemKind::Function,
                "open",
                "export function open<T extends Object>(value: T): Promise<void>"
            ),
            Some("open<T extends Object>(value: T): Promise<void>".to_owned())
        );
    }

    #[test]
    fn a_declared_type_renders_beside_the_name() {
        assert_eq!(
            label(
                ItemKind::Const,
                "buttonInfo",
                "export const buttonInfo: ButtonInfoModel[] = []"
            ),
            Some("buttonInfo: ButtonInfoModel[]".to_owned())
        );
        assert_eq!(
            parameter_label("selectedValues", "selectedValues: string[]"),
            Some("selectedValues: string[]".to_owned())
        );
        assert_eq!(
            parameter_label("count", "count?: number"),
            Some("count?: number".to_owned())
        );
        assert_eq!(
            label(
                ItemKind::Const,
                "items",
                "export const items: Array<Item> = []"
            )
            .as_deref(),
            Some("items: Item[]")
        );
    }

    #[test]
    fn a_literal_initializer_renders_its_pinned_type() {
        assert_eq!(
            label(ItemKind::Const, "TAG", "const TAG = \"[VideoPlayer]\"").as_deref(),
            Some("TAG: \"[VideoPlayer]\"")
        );
        assert_eq!(
            label(ItemKind::Const, "INIT_LAT", "const INIT_LAT = 39.5").as_deref(),
            Some("INIT_LAT: 39.5")
        );
        assert_eq!(
            label(
                ItemKind::Const,
                "payEnum",
                "const payEnum = ['应付款', '实付款']"
            )
            .as_deref(),
            Some("payEnum: string[]")
        );
        assert_eq!(
            label(ItemKind::Let, "name", "let name = 'x'").as_deref(),
            Some("name: string")
        );
        assert_eq!(
            label(
                ItemKind::Const,
                "preferencesUtil",
                "const preferencesUtil = new PreferencesUtil()"
            )
            .as_deref(),
            Some("preferencesUtil: PreferencesUtil")
        );
    }

    #[test]
    fn a_generic_owner_renders_its_own_type_parameters_only() {
        assert_eq!(
            label(
                ItemKind::Class,
                "BreakpointUtil",
                "export class BreakpointUtil<T> implements IBreakpoint"
            )
            .as_deref(),
            Some("BreakpointUtil<T>")
        );
        assert_eq!(
            label(
                ItemKind::Interface,
                "BusinessError",
                "export interface BusinessError<T = void> extends Error"
            ),
            None
        );
        assert_eq!(
            label(
                ItemKind::Interface,
                "AsyncCallback",
                "export interface AsyncCallback<T, E = void>"
            ),
            None
        );
        assert_eq!(
            label(
                ItemKind::Interface,
                "ErrorCallback",
                "export interface ErrorCallback<T extends Error = BusinessError>"
            ),
            None
        );
        assert_eq!(
            label(ItemKind::Class, "DemoPage", "export struct DemoPage").as_deref(),
            Some("DemoPage")
        );
    }

    #[test]
    fn an_alias_renders_the_local_spelling_with_the_declaration_shape() {
        assert_eq!(
            label(
                ItemKind::Class,
                "BP",
                "export class BreakpointUtil<T> implements IBreakpoint"
            )
            .as_deref(),
            Some("BP<T>")
        );
    }

    #[test]
    fn a_decorated_declaration_ignores_the_decorator_prefix() {
        assert_eq!(
            declaration_label(
                ItemKind::Function,
                "AddFormMenuItem",
                "@Builder export declare function AddFormMenuItem(want: Want, options?: AddFormOptions);",
                Some(false)
            )
            .as_deref(),
            Some("AddFormMenuItem(want: Want, options?: AddFormOptions): void")
        );
    }

    #[test]
    fn a_body_without_a_return_annotation_keeps_the_bare_name() {
        assert_eq!(
            declaration_label(
                ItemKind::Function,
                "addition",
                "function addition(a: number, b: number) { return a + b; }",
                Some(true)
            ),
            None
        );
        assert_eq!(
            declaration_label(
                ItemKind::Function,
                "getFormatTime",
                "export function getFormatTime(value: string) { return value; }",
                Some(true)
            ),
            None
        );
        assert_eq!(
            label(ItemKind::Function, "ping", "declare function ping();"),
            None
        );
        assert_eq!(
            declaration_label(
                ItemKind::Function,
                "ping",
                "declare function ping();",
                Some(false)
            )
            .as_deref(),
            Some("ping(): void")
        );
        assert_eq!(
            declaration_label(
                ItemKind::Function,
                "count",
                "declare function count(): number;",
                Some(false)
            )
            .as_deref(),
            Some("count(): number")
        );
    }

    #[test]
    fn an_ambient_value_trims_its_terminator() {
        assert_eq!(
            label(ItemKind::Const, "FLAG", "declare const FLAG: boolean;").as_deref(),
            Some("FLAG: boolean")
        );
    }

    #[test]
    fn a_malformed_or_anonymous_head_falls_back_to_the_bare_name() {
        assert_eq!(
            label(ItemKind::Function, "f", "export function f(a: string"),
            None
        );
        assert_eq!(label(ItemKind::Class, "C", "export <T>"), None);
        assert_eq!(
            label(ItemKind::Const, "value", "const value = call()"),
            None
        );
        assert_eq!(
            label(ItemKind::Const, "value", "const value = { a: 1 }"),
            None
        );
    }

    #[test]
    fn an_unknown_initializer_type_never_invents_a_label() {
        assert_eq!(label(ItemKind::Let, "value", "let value = compute()"), None);
        assert_eq!(label(ItemKind::Const, "values", "const values = []"), None);
    }

    fn body_label(
        name: &str,
        signature: &str,
        body: &str,
        returns: &[(String, String)],
        enums: &[String],
    ) -> Option<String> {
        declaration_label_with_body(
            ItemKind::Function,
            name,
            signature,
            Some(BodyFacts {
                present: true,
                text: Some(body),
                returns,
                enums,
            }),
        )
    }

    #[test]
    fn a_body_without_a_value_return_renders_void() {
        assert_eq!(
            body_label(
                "AddressFormPageBuilder",
                "export function AddressFormPageBuilder()",
                "{ AddressFormPage(); }",
                &[],
                &[],
            )
            .as_deref(),
            Some("AddressFormPageBuilder(): void")
        );
        assert_eq!(
            body_label(
                "getCurrentLocation",
                "function getCurrentLocation(context: Context, callback: Function)",
                "{ reqPermissions(context).then(() => { return; }); }",
                &[],
                &[],
            )
            .as_deref(),
            Some("getCurrentLocation(context: Context, callback: Function): void")
        );
    }

    #[test]
    fn a_single_return_renders_its_expression_type() {
        assert_eq!(
            body_label(
                "getFormatTime",
                "function getFormatTime(value: string)",
                "{ return value; }",
                &[],
                &[],
            )
            .as_deref(),
            Some("getFormatTime(value: string): string")
        );
        assert_eq!(
            body_label("count", "function count()", "{ return 1; }", &[], &[]).as_deref(),
            Some("count(): number")
        );
        assert_eq!(
            body_label("flag", "function flag()", "{ return true; }", &[], &[]).as_deref(),
            Some("flag(): boolean")
        );
        assert_eq!(
            body_label(
                "build",
                "function build()",
                "{ return new Widget(); }",
                &[],
                &[],
            )
            .as_deref(),
            Some("build(): Widget")
        );
        assert_eq!(
            body_label(
                "local",
                "function local()",
                "{ let list: Sample[] = []; return list; }",
                &[],
                &[],
            )
            .as_deref(),
            Some("local(): Sample[]")
        );
        assert_eq!(
            body_label(
                "formatted",
                "function formatted()",
                "{ let value = 'x'; return value; }",
                &[],
                &[],
            )
            .as_deref(),
            Some("formatted(): string")
        );
    }

    #[test]
    fn a_single_return_uses_the_declared_return_of_a_call_or_enum() {
        let returns = [("load".to_owned(), "Promise<Item>".to_owned())];
        assert_eq!(
            body_label(
                "fetch",
                "async function fetch()",
                "{ return await load(); }",
                &returns,
                &[]
            )
            .as_deref(),
            Some("fetch(): Promise<Item>")
        );
        assert_eq!(
            body_label(
                "fetchNow",
                "function fetchNow()",
                "{ return load(); }",
                &returns,
                &[]
            )
            .as_deref(),
            Some("fetchNow(): Promise<Item>")
        );
        let enums = ["OrderStatus".to_owned()];
        assert_eq!(
            body_label(
                "status",
                "function status()",
                "{ return OrderStatus.PAID; }",
                &[],
                &enums,
            )
            .as_deref(),
            Some("status(): OrderStatus")
        );
    }

    #[test]
    fn an_async_body_wraps_a_non_promise_return() {
        assert_eq!(
            body_label(
                "load",
                "export async function load()",
                "{ return new Item(); }",
                &[],
                &[],
            )
            .as_deref(),
            Some("load(): Promise<Item>")
        );
    }

    #[test]
    fn an_undecidable_body_keeps_the_bare_name() {
        // A leading-dot `@Extend` body is an attribute chain, not a
        // value-returning statement.
        assert_eq!(
            body_label(
                "textStyle",
                "function textStyle()",
                "{ .width(1) }",
                &[],
                &[]
            ),
            None
        );
        // Several returns, even when they agree, stay conservative.
        assert_eq!(
            body_label(
                "addition",
                "function addition(a: number, b: number)",
                "{ try { return a + b; } catch (e) { return NaN; } }",
                &[],
                &[],
            ),
            None
        );
        // A return inside a branch does not decide the fall-through.
        assert_eq!(
            body_label(
                "maybe",
                "function maybe(flag: boolean)",
                "{ if (flag) { return 1; } }",
                &[],
                &[],
            ),
            None
        );
        // A call whose return is not written in the module stays unknown.
        assert_eq!(
            body_label(
                "other",
                "function other()",
                "{ return compute(); }",
                &[],
                &[]
            ),
            None
        );
    }
}
