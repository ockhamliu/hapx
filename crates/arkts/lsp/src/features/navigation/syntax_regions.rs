//! Brace/bracket region readers: the byte spans of a body, an initializer and
//! an expression.
//!
//! [`member_body_brace`], [`matching_brace`], [`brace_range`],
//! [`type_body_body_brace`], [`inner_expression_end`], [`expression_end`],
//! [`declarator_initializer_span`], [`declaration_initializer`],
//! [`declaration_initializer_is_value`]. Each answers a `(usize, usize)` or
//! `TextRange` over a token run — none of them looks at a symbol.
//!
//! Depends on: [`tokens`](super::tokens), [`type_syntax`](super::type_syntax).

use super::{
    tokens::{is_member_modifier, matching_group_end, matching_group_start, token_text},
    type_annotation::annotation_chain,
    type_syntax::expression_end,
};
use crate::analysis::receiver::parameter_list_end;
use crate::analysis::sdk_surface::initializer_is_callable;
use crate::analysis::snapshot::AnalysisSnapshot;
use crate::analysis::symbol::Symbol;
use crate::syntax::{Token, TokenKind};
use crate::text::TextRange;
use std::path::Path;

/// The brace group of `class`'s own body: the `{` whose matching `}` ends the
/// body symbol's span (the fallback reads the first brace after the body's own
/// name token that still ends inside that span). `None` when the token list
/// does not carry it, in which case the `this` proof refuses rather than
/// guesses which brace is the body's ([`Navigation::this_receiver_proof`]).
pub(super) fn type_body_body_brace(tokens: &[Token], class: &Symbol) -> Option<usize> {
    if let Some(close) = tokens
        .iter()
        .position(|token| token.kind == TokenKind::RBrace && token.range.end() == class.range.end())
    {
        return matching_group_start(tokens, close);
    }
    let name = tokens
        .iter()
        .position(|token| token.range == class.name_range)?;
    let mut depth = 0usize;
    for (index, token) in tokens.iter().enumerate().skip(name + 1) {
        match token.kind {
            TokenKind::LBrace if depth == 0 => {
                let close = matching_group_end(tokens, index)?;
                return (tokens[close].range.end() <= class.range.end()).then_some(index);
            }
            TokenKind::LParen | TokenKind::LBracket | TokenKind::LBrace => depth += 1,
            TokenKind::RParen | TokenKind::RBracket | TokenKind::RBrace => {
                depth = depth.saturating_sub(1);
            }
            _ => {}
        }
    }
    None
}

/// The token index range a brace body opens at `open` occupies, as a
/// [`TextRange`] over the **tokens inside and including the braces** — the shape
/// [`Navigation::returned_value_is_type_body`] scans for `return`s.
pub(super) fn brace_range(tokens: &[Token], open: usize, close: usize) -> TextRange {
    TextRange::new(tokens[open].range.start(), tokens[close].range.end())
}

/// The braces of the **body** of a member or function whose header ends before
/// `from`, searched up to `limit`.
///
/// The body brace is the first `{` at structural depth zero that does **not**
/// continue a type: a brace group that follows `:`, `(`, `[`, `<`, `,`, `|`,
/// `&`, `=>`, `=`, `?`, `.` or `@` is a *type* group — the object type of
/// `f(): {{ a: Box }} {{ … }}`, of `f(): ({{ a: Box }}) {{ … }}`, of
/// `f(): Map<string, {{ a: Box }}> {{ … }}` or of `f(): () => {{ a: Box }}` —
/// while the body's own `{` follows the header's `)`, the annotation's last
/// type token, a `}`, a `>` or another brace.
///
/// That distinction is the whole point of the accessor: taking the first `{` at
/// depth zero read a **return annotation's** brace group as the body, so the
/// body's `return` was never proved and the shape answered a partial edit
/// (`R0-MEMBER-VALUE-EXPORT-METHOD-BODY-RESIDUAL`).
///
/// `None` when the header has no brace body — a concise arrow, an overload
/// signature, or a brace that never closes.
pub(super) fn member_body_brace(
    tokens: &[Token],
    from: usize,
    limit: usize,
) -> Option<(usize, usize)> {
    let mut index = from;
    let mut depth = 0usize;
    while index <= limit {
        match tokens.get(index)?.kind {
            TokenKind::LParen | TokenKind::LBracket => depth += 1,
            TokenKind::RParen | TokenKind::RBracket => depth = depth.saturating_sub(1),
            TokenKind::LBrace if depth == 0 => {
                let continues_type = index.checked_sub(1).is_some_and(|before| {
                    matches!(
                        tokens[before].kind,
                        TokenKind::Colon
                            | TokenKind::LParen
                            | TokenKind::LBracket
                            | TokenKind::Lt
                            | TokenKind::Comma
                            | TokenKind::Pipe
                            | TokenKind::Amp
                            | TokenKind::Arrow
                            | TokenKind::Eq
                            | TokenKind::Question
                            | TokenKind::Dot
                            | TokenKind::At
                    )
                });
                if !continues_type {
                    return matching_brace(tokens, index, limit).map(|close| (index, close));
                }
            }
            _ => {}
        }
        index += 1;
    }
    None
}

/// The index of the `}` matching the `{` at `open`, searched up to `limit`.
pub(super) fn matching_brace(tokens: &[Token], open: usize, limit: usize) -> Option<usize> {
    let mut depth = 0usize;
    let mut index = open;
    while index <= limit {
        match tokens.get(index)?.kind {
            TokenKind::LBrace => depth += 1,
            TokenKind::RBrace => {
                depth = depth.checked_sub(1)?;
                if depth == 0 {
                    return Some(index);
                }
            }
            _ => {}
        }
        index += 1;
    }
    None
}

/// The last token of the expression in `[start, end]` with **redundant wrapping
/// parentheses** removed (`(new Box())` → the inner `)`): a concise arrow body
/// may be parenthesised, and the outer `)` alone proves nothing. Stops as soon
/// as the span is not one fully parenthesised group, so a call's own arguments
/// are never descended into.
pub(super) fn inner_expression_end(tokens: &[Token], start: usize, end: usize) -> usize {
    let mut start = start;
    let mut end = end;
    loop {
        if tokens.get(start).map(|token| token.kind) != Some(TokenKind::LParen)
            || tokens.get(end).map(|token| token.kind) != Some(TokenKind::RParen)
        {
            return end;
        }
        let Some(close) = parameter_list_end(tokens, start) else {
            return end;
        };
        if close != end || close <= start + 1 {
            return end;
        }
        start += 1;
        end -= 1;
    }
}

/// The token span of the initializer of the declarator whose name token is at
/// `name_index`, as `(first, last)`, read **past any annotation** — including
/// one this layer cannot parse. [`declaration_initializer`] resolves the
/// annotation with [`annotation_chain`] first, so a union or a function type
/// makes it give up on the whole declarator and the `new Box()` right beside it
/// goes unread; that discarded initializer is one half of
/// `R0-MEMBER-VALUE-EXPORT-ANNOTATION-GAP`. The span (rather than only its last
/// token) is what lets the expression-initializer clause read a **function
/// body** inside it (`R0-MEMBER-VALUE-EXPORT-EXPRESSION-INITIALIZER-GAP`).
///
/// The declarator's own `=` is the first depth-zero `=` — never the `>` half of
/// an arrow ([`TokenKind::Arrow`] is one token), never an `=` inside a parameter
/// list or a type argument. `None` for a declarator that has no initializer, and
/// for one whose next `;`/`,` arrives first.
pub(super) fn declarator_initializer_span(
    tokens: &[Token],
    text: &str,
    name_index: usize,
) -> Option<(usize, usize)> {
    let mut index = name_index + 1;
    if tokens
        .get(index)
        .is_some_and(|token| matches!(token.kind, TokenKind::Question | TokenKind::Exclamation))
    {
        index += 1;
    }
    let mut depth = 0usize;
    let mut angles = 0usize;
    while let Some(token) = tokens.get(index) {
        match token.kind {
            TokenKind::LParen | TokenKind::LBracket | TokenKind::LBrace => depth += 1,
            TokenKind::RParen | TokenKind::RBracket | TokenKind::RBrace => {
                if depth == 0 {
                    return None;
                }
                depth -= 1;
            }
            TokenKind::Lt => angles += 1,
            TokenKind::Gt => angles = angles.saturating_sub(1),
            TokenKind::GtGt => angles = angles.saturating_sub(2),
            TokenKind::GtGtGt => angles = angles.saturating_sub(3),
            TokenKind::Eq if depth == 0 && angles == 0 => {
                let start = index + 1;
                let end = expression_end(tokens, start)?;
                return Some((start, asi_expression_end(tokens, text, start, end)));
            }
            TokenKind::Semi | TokenKind::Comma if depth == 0 && angles == 0 => return None,
            _ => {}
        }
        index += 1;
    }
    None
}

/// Whether the declaration whose name token is at `name_index` is a **value**
/// declaration — one whose own `=` introduces a value (`const b = …`, a class
/// field `box = new Box()`, a parameter default) rather than a **type alias**
/// (`type Alias = typeof C`).
///
/// The walk stops at the first token that is no declaration keyword: a `{`, `;`,
/// `,` or `(` means a class field, a parameter or a destructured binding, all of
/// which are value positions.
fn declaration_initializer_is_value(tokens: &[Token], text: &str, name_index: usize) -> bool {
    let mut index = name_index;
    let mut steps = 0;
    while index > 0 && steps < 8 {
        index -= 1;
        steps += 1;
        match tokens[index].kind {
            TokenKind::Ident => {
                let word = token_text(text, tokens[index].range);
                match word {
                    "type" => return false,
                    "const" | "let" | "var" => return true,
                    _ if is_member_modifier(word)
                        || matches!(word, "declare" | "export" | "default") =>
                    {
                        continue;
                    }
                    _ => return true,
                }
            }
            TokenKind::LBrace
            | TokenKind::Semi
            | TokenKind::Comma
            | TokenKind::LParen
            | TokenKind::RBrace => return true,
            _ => continue,
        }
    }
    true
}

/// The last token of the initializer of the declarator whose name token is at
/// `name_index`: the expression after `=`, read past an optional annotation.
///
/// `None` for a **type alias** (`type Alias = typeof C`): its `=` introduces a
/// *type*, not a value, and reading it as one answers the wrong side — the alias
/// `x: Alias` names the class object, while the value flow would call the same
/// expression's class **name** an instance-typed declarator's initializer. The
/// static-side behavior is pinned in `tests/analysis/member_static_scope.rs`.
pub(super) fn declaration_initializer(
    tokens: &[Token],
    text: &str,
    name_index: usize,
) -> Option<usize> {
    let start = declaration_initializer_start(tokens, text, name_index)?;
    let end = expression_end(tokens, start)?;
    Some(asi_expression_end(tokens, text, start, end))
}

/// The token an initializer ends at when automatic semicolon insertion
/// terminates it: the last token before a line break at bracket depth zero that
/// separates a complete expression from the next statement.
///
/// [`expression_end`] only stops at explicit `;`/`,`/closing groups and the
/// lexer emits no newline token, so an ASI-terminated declarator
/// (`let box = new Box()` with no `;`) would otherwise read the following
/// statement into the same expression and prove no receiver. A token pair is
/// that boundary only when the left token can end an expression, the right one
/// can start a statement, and the gap between them contains a newline; a line
/// that starts with `.`, `?`, an operator, or a continuation word (`as`,
/// `instanceof`, `in`, `of`, `keyof`, `is`, `satisfies`, `extends`,
/// `implements`) continues the expression and never cuts it.
pub(super) fn asi_expression_end(tokens: &[Token], text: &str, start: usize, end: usize) -> usize {
    let mut depth = 0usize;
    let mut last = start;
    for index in start..=end {
        let token = &tokens[index];
        match token.kind {
            TokenKind::LParen | TokenKind::LBracket | TokenKind::LBrace => depth += 1,
            TokenKind::RParen | TokenKind::RBracket | TokenKind::RBrace => {
                if depth == 0 {
                    return last;
                }
                depth -= 1;
            }
            TokenKind::Semi | TokenKind::Comma if depth == 0 => return last,
            _ => {}
        }
        if depth == 0
            && index < end
            && expression_token_ends(token, text)
            && statement_token_starts(&tokens[index + 1], text)
            && text[usize::from(token.range.end())..usize::from(tokens[index + 1].range.start())]
                .contains('\n')
        {
            return index;
        }
        last = index;
    }
    last
}

/// Whether `token` can be the last token of a complete expression. Reserved
/// words stay [`TokenKind::Ident`], so a word that only continues or introduces
/// an expression is excluded by spelling.
fn expression_token_ends(token: &Token, text: &str) -> bool {
    match token.kind {
        TokenKind::Ident => !matches!(
            token_text(text, token.range),
            "as" | "instanceof"
                | "in"
                | "of"
                | "typeof"
                | "new"
                | "await"
                | "yield"
                | "delete"
                | "void"
                | "keyof"
                | "is"
                | "satisfies"
                | "extends"
                | "implements"
                | "return"
                | "const"
                | "let"
                | "var"
                | "if"
                | "else"
                | "for"
                | "while"
                | "do"
                | "switch"
                | "case"
                | "default"
                | "break"
                | "continue"
                | "throw"
                | "try"
                | "catch"
                | "finally"
                | "class"
                | "function"
                | "interface"
                | "type"
                | "enum"
                | "namespace"
                | "module"
                | "import"
                | "export"
                | "declare"
                | "abstract"
                | "public"
                | "private"
                | "protected"
                | "static"
                | "readonly"
                | "override"
                | "get"
                | "set"
                | "constructor"
        ),
        TokenKind::Number
        | TokenKind::BigInt
        | TokenKind::String
        | TokenKind::Regex
        | TokenKind::Template
        | TokenKind::TemplateTail
        | TokenKind::PrivateIdent
        | TokenKind::RParen
        | TokenKind::RBracket
        | TokenKind::RBrace
        | TokenKind::PlusPlus
        | TokenKind::MinusMinus => true,
        _ => false,
    }
}

/// Whether `token` can begin a statement: a name, a literal or a decorator. A
/// continuation word does not — the line above it is still the same expression.
fn statement_token_starts(token: &Token, text: &str) -> bool {
    match token.kind {
        TokenKind::Ident => !matches!(
            token_text(text, token.range),
            "as" | "instanceof"
                | "in"
                | "of"
                | "keyof"
                | "is"
                | "satisfies"
                | "extends"
                | "implements"
        ),
        TokenKind::Number
        | TokenKind::BigInt
        | TokenKind::String
        | TokenKind::Template
        | TokenKind::TemplateHead
        | TokenKind::At => true,
        _ => false,
    }
}

/// The **first token** of the initializer whose last token
/// [`declaration_initializer`] answers: the token after the declarator's own
/// `=`, past an annotation [`annotation_chain`] resolves.
///
/// Split out because the initializer's **end** is not a boundary on its own:
/// [`expression_end`] stops only at an explicit `;`/`,`/closing group, and the
/// lexer emits no newline token, so an ASI-terminated declarator
/// (`const f = makeHolder` with no `;`) would otherwise run into the next
/// statement's name. A reader that must stay inside **one** declarator starts
/// here and requires an explicit terminator right after the span it reads
/// (`Navigation::initializer_alias_declaration`).
pub(super) fn declaration_initializer_start(
    tokens: &[Token],
    text: &str,
    name_index: usize,
) -> Option<usize> {
    if !declaration_initializer_is_value(tokens, text, name_index) {
        return None;
    }
    let mut index = name_index + 1;
    if tokens
        .get(index)
        .is_some_and(|token| matches!(token.kind, TokenKind::Question | TokenKind::Exclamation))
    {
        index += 1;
    }
    if tokens
        .get(index)
        .is_some_and(|token| token.kind == TokenKind::Colon)
    {
        let (_, end) = annotation_chain(tokens, text, index)?;
        index = end + 1;
    }
    if tokens.get(index)?.kind != TokenKind::Eq {
        return None;
    }
    Some(index + 1)
}

/// Whether the local declarator at `name_index` is initialized by a function
/// value. Its body describes the function's call result, not the value's
/// members, so member lookup must not project the body as the declarator type.
pub(super) fn declaration_initializer_is_callable(
    snapshot: &AnalysisSnapshot,
    path: &Path,
    tokens: &[Token],
    text: &str,
    name_index: usize,
) -> bool {
    let (Some(start), Some(end)) = (
        declaration_initializer_start(tokens, text, name_index),
        declaration_initializer(tokens, text, name_index),
    ) else {
        return false;
    };
    initializer_is_callable(snapshot, path, tokens, start, end)
}

/// Whether the declarator writes its value type with `:` before `=`.
///
/// The annotation owns the binding's member surface even when its initializer
/// is a function expression. Callable guards ask this first and let the
/// annotation reader decide the answer.
pub(super) fn declaration_has_value_annotation(tokens: &[Token], name_index: usize) -> bool {
    let mut index = name_index + 1;
    while tokens
        .get(index)
        .is_some_and(|token| matches!(token.kind, TokenKind::Question | TokenKind::Exclamation))
    {
        index += 1;
    }
    tokens.get(index).map(|token| token.kind) == Some(TokenKind::Colon)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::syntax::lex;

    fn declaration_of(source: &str, name: &str) -> usize {
        let tokens = lex(source).tokens;
        tokens
            .iter()
            .position(|token| token_text(source, token.range) == name)
            .expect("the declarator name token")
    }

    #[test]
    fn asi_terminates_an_initializer_before_the_next_statement() {
        let source = "function f() {\n  let box = new Box()\n  box.run()\n}\n";
        let tokens = lex(source).tokens;
        let declaration = declaration_of(source, "box");
        let end = declaration_initializer(&tokens, source, declaration).expect("initializer");
        assert_eq!(token_text(source, tokens[end].range), ")");
    }

    #[test]
    fn a_line_break_that_continues_the_expression_is_not_asi() {
        for (source, expected) in [
            (
                "function f() {\n  let box = new Box()\n    .value\n}\n",
                "value",
            ),
            (
                "function f() {\n  let box = new Box()\n    as Box\n}\n",
                "Box",
            ),
            ("function f() {\n  let box = new Box(\n    1\n  )\n}\n", ")"),
        ] {
            let tokens = lex(source).tokens;
            let declaration = declaration_of(source, "box");
            let end = declaration_initializer(&tokens, source, declaration).expect("initializer");
            assert_eq!(
                token_text(source, tokens[end].range),
                expected,
                "{source:?} ended at {:?}",
                token_text(source, tokens[end].range)
            );
        }
    }
}
