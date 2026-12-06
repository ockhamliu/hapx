use super::*;

/// The literal brace group a **string key** token belongs to: the enclosing
/// brace for `{ 'm': … }`, and the brace containing the `[ … ]` for the
/// statically-computed `{ ['m']: … }`.
pub(crate) fn literal_group_of_string_key(tokens: &[Token], index: usize) -> Option<usize> {
    let mut group = enclosing_group(tokens, index)?;
    if tokens.get(group)?.kind == TokenKind::LBracket {
        group = enclosing_group(tokens, group)?;
    }
    (tokens.get(group)?.kind == TokenKind::LBrace).then_some(group)
}

pub(crate) fn contextual_string_key_identifier(
    tokens: &[Token],
    text: &str,
    index: usize,
) -> Option<Identifier> {
    let token = tokens.get(index)?;
    if token.kind != TokenKind::String {
        return None;
    }
    let raw = token_text(text, token.range);
    let name = raw.get(1..raw.len().checked_sub(1)?)?;
    let open = literal_group_of_string_key(tokens, index)?;
    let close = matching_group_end(tokens, open)?;
    let range = contextual_string_key_range(tokens, text, open, close, index, name)?;
    Some(Identifier {
        text: name.to_owned(),
        range,
    })
}

/// The **string-content range** of a quoted or statically-computed key of the
/// literal braced by `open`/`close`, when the token at `index` is that key and
/// its content spells `name`.
///
/// The shape is read at the literal's own top level: a direct key is preceded
/// by `{`/`,` and followed by `:`/`(`, and a computed key is the whole
/// `[ '…' ]` group followed by `:`. A string in a value position (`{ a: 'm' }`)
/// is no key.
pub(crate) fn contextual_string_key_range(
    tokens: &[Token],
    text: &str,
    open: usize,
    close: usize,
    index: usize,
    name: &str,
) -> Option<TextRange> {
    if tokens.get(index)?.kind != TokenKind::String {
        return None;
    }
    let raw = token_text(text, tokens[index].range);
    let inner = raw.get(1..raw.len().checked_sub(1)?)?;
    if inner != name {
        return None;
    }
    let mut depth = 0usize;
    for token in tokens.iter().take(index).skip(open + 1) {
        match token.kind {
            TokenKind::LParen | TokenKind::LBracket | TokenKind::LBrace => depth += 1,
            TokenKind::RParen | TokenKind::RBracket | TokenKind::RBrace => {
                depth = depth.saturating_sub(1);
            }
            _ => {}
        }
    }
    let direct = depth == 0
        && index > open
        && tokens
            .get(index - 1)
            .is_some_and(|token| matches!(token.kind, TokenKind::LBrace | TokenKind::Comma))
        && tokens
            .get(index + 1)
            .is_some_and(|token| matches!(token.kind, TokenKind::Colon | TokenKind::LParen));
    let computed = depth == 1
        && tokens
            .get(index.checked_sub(1)?)
            .is_some_and(|token| token.kind == TokenKind::LBracket)
        && tokens
            .get(index + 1)
            .is_some_and(|token| token.kind == TokenKind::RBracket)
        && tokens
            .get(index + 2)
            .is_some_and(|token| token.kind == TokenKind::Colon);
    if !direct && !computed {
        return None;
    }
    let start = u32::from(tokens[index].range.start()) + 1;
    let end = u32::from(tokens[index].range.end()).checked_sub(1)?;
    (end <= u32::from(tokens[close].range.start()))
        .then(|| TextRange::new(start.into(), end.into()))
}

/// The `=` whose initializer is the value object literal braced by
/// `open`/`close`, when that value is wrapped in parentheses that enclose
/// **exactly** the literal (`= ({ … })`, `= ((({ … })))`).
///
/// Each wrapper is proven by its own matching close, so a literal inside a
/// larger expression (`= (f(), { … })`) is not read as the initializer.
pub(crate) fn initializer_eq_before(
    tokens: &[Token],
    open: usize,
    close: usize,
) -> Option<(usize, usize)> {
    let mut inner = open;
    let mut outer = close;
    while let (Some(open_paren), Some(close_paren)) = (inner.checked_sub(1), outer.checked_add(1)) {
        if tokens.get(open_paren)?.kind != TokenKind::LParen
            || tokens.get(close_paren)?.kind != TokenKind::RParen
            || matching_group_end(tokens, open_paren) != Some(close_paren)
        {
            break;
        }
        inner = open_paren;
        outer = close_paren;
    }
    let eq = inner.checked_sub(1)?;
    (tokens.get(eq)?.kind == TokenKind::Eq).then_some((eq, outer))
}

/// What follows the literal (and its parentheses) at the initializer position.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum LiteralValueBoundary {
    /// `;`, `,`, `)`, `]`, `}`, end of file or the shared ASI declaration
    /// boundary: the literal is the whole initializer value.
    Value,
    /// `.member`, `as T`, `satisfies T` or a binary operator: the literal is a
    /// subexpression, so the declarator's annotation types something else.
    Subexpression,
    /// Anything else — an ASI-following statement, an unexpected token: no
    /// proof either way.
    Unknown,
}

/// Classify what follows the initializer literal at `outer` (the literal or its
/// innermost wrapping parenthesis).
pub(crate) fn literal_value_boundary(
    tokens: &[Token],
    text: &str,
    outer: usize,
) -> LiteralValueBoundary {
    let Some(next) = tokens.get(outer + 1) else {
        return LiteralValueBoundary::Value;
    };
    if crate::syntax::ends_declaration(tokens, text, outer + 1) {
        return LiteralValueBoundary::Value;
    }
    match next.kind {
        TokenKind::Semi
        | TokenKind::Comma
        | TokenKind::RParen
        | TokenKind::RBracket
        | TokenKind::RBrace
        | TokenKind::Eof => LiteralValueBoundary::Value,
        TokenKind::Dot | TokenKind::QuestionDot => LiteralValueBoundary::Subexpression,
        TokenKind::Ident => match token_text(text, next.range) {
            "as" | "satisfies" => LiteralValueBoundary::Subexpression,
            _ => LiteralValueBoundary::Unknown,
        },
        TokenKind::Plus
        | TokenKind::Minus
        | TokenKind::Star
        | TokenKind::StarStar
        | TokenKind::Slash
        | TokenKind::Percent
        | TokenKind::Amp
        | TokenKind::AmpAmp
        | TokenKind::Pipe
        | TokenKind::PipePipe
        | TokenKind::Caret
        | TokenKind::Question
        | TokenKind::QuestionQuestion
        | TokenKind::Eq
        | TokenKind::EqEq
        | TokenKind::EqEqEq
        | TokenKind::BangEq
        | TokenKind::BangEqEq
        | TokenKind::Lt
        | TokenKind::LtEq
        | TokenKind::Gt
        | TokenKind::GtEq
        | TokenKind::LtLt
        | TokenKind::GtGt
        | TokenKind::GtGtGt
        | TokenKind::Arrow
        | TokenKind::Exclamation
        | TokenKind::PlusPlus
        | TokenKind::MinusMinus => LiteralValueBoundary::Subexpression,
        _ => LiteralValueBoundary::Unknown,
    }
}

/// Whether the declarator whose `=` is at `eq` writes a type annotation over a
/// **binding pattern** head (`const { a }: Count = …`, `const [a]: Count = …`),
/// including a composite annotation (`Count | null`).
///
/// This reader only recognizes the shape so the caller can refuse it: the
/// pattern's annotation types the value, so a key of the value literal may be
/// the member's, and answering the declaration and the read without the key
/// would be the partial edit the rule forbids.
pub(crate) fn pattern_annotation_before(tokens: &[Token], eq: usize) -> bool {
    let Some(mut cursor) = eq.checked_sub(1) else {
        return false;
    };
    let mut depth = 0usize;
    let mut angles = 0usize;
    while let Some(token) = tokens.get(cursor) {
        match token.kind {
            TokenKind::RParen | TokenKind::RBracket | TokenKind::RBrace => depth += 1,
            TokenKind::LParen | TokenKind::LBracket | TokenKind::LBrace => {
                if depth == 0 {
                    return false;
                }
                depth -= 1;
            }
            TokenKind::Gt => angles += 1,
            TokenKind::GtGt => angles += 2,
            TokenKind::GtGtGt => angles += 3,
            TokenKind::Lt => angles = angles.saturating_sub(1),
            TokenKind::Colon if depth == 0 && angles == 0 => {
                return cursor.checked_sub(1).is_some_and(|previous| {
                    matches!(
                        tokens[previous].kind,
                        TokenKind::RBrace | TokenKind::RBracket
                    )
                });
            }
            TokenKind::Semi | TokenKind::Eq | TokenKind::Comma if depth == 0 && angles == 0 => {
                return false;
            }
            _ => {}
        }
        let Some(previous) = cursor.checked_sub(1) else {
            return false;
        };
        cursor = previous;
    }
    false
}

/// The first token of the **declarator or parameter annotation** whose `=` is
/// at `eq`, when the token run left of it spells `name: Type`.
///
/// The colon is found by scanning left at type depth zero, and a candidate is
/// accepted only when the token before it is a declarator head
/// ([`is_declarator_head`]) and [`declaration_type_region`] reads the annotation
/// from there to exactly the `=`. That double check is what keeps a
/// **conditional type's** inner colon (`boolean extends true ? Count : Other`)
/// from being read as the annotation's own: the token before that colon is `?`,
/// not a declarator head, so the scan continues left to the real annotation.
pub(crate) fn declarator_annotation_start(
    tokens: &[Token],
    text: &str,
    eq: usize,
) -> Option<usize> {
    let mut cursor = eq.checked_sub(1)?;
    let mut depth = 0usize;
    let mut angles = 0usize;
    while let Some(token) = tokens.get(cursor) {
        match token.kind {
            TokenKind::RParen | TokenKind::RBracket | TokenKind::RBrace => depth += 1,
            TokenKind::LParen | TokenKind::LBracket | TokenKind::LBrace => {
                if depth == 0 {
                    return None;
                }
                depth -= 1;
            }
            TokenKind::Gt => angles += 1,
            TokenKind::GtGt => angles += 2,
            TokenKind::GtGtGt => angles += 3,
            TokenKind::Lt => angles = angles.saturating_sub(1),
            TokenKind::Colon if depth == 0 && angles == 0 => {
                let mut name = cursor.checked_sub(1)?;
                if matches!(
                    tokens.get(name)?.kind,
                    TokenKind::Question | TokenKind::Exclamation
                ) {
                    name = name.checked_sub(1)?;
                }
                if tokens.get(name)?.kind == TokenKind::Ident
                    && is_declarator_head(tokens, text, name)
                    && let Some((start, end)) = declaration_type_region(tokens, name)
                    && (end == eq
                        || (end + 2 == eq
                            && tokens.get(end).map(|token| token.kind)
                                == Some(TokenKind::LBracket)
                            && tokens.get(end + 1).map(|token| token.kind)
                                == Some(TokenKind::RBracket)))
                {
                    return Some(start);
                }
            }
            TokenKind::Semi | TokenKind::Eq | TokenKind::Comma if depth == 0 && angles == 0 => {
                return None;
            }
            _ => {}
        }
        cursor = cursor.checked_sub(1)?;
    }
    None
}

/// Whether the identifier at `name` starts a declarator: the token before it is
/// a statement/declaration boundary, a declaration-modifier keyword, a
/// parameter-list opener, or the tail of a decorator (`@State value: T = …`).
fn is_declarator_head(tokens: &[Token], text: &str, name: usize) -> bool {
    let Some(previous) = name.checked_sub(1) else {
        return true;
    };
    match tokens[previous].kind {
        TokenKind::Semi
        | TokenKind::LBrace
        | TokenKind::RBrace
        | TokenKind::Comma
        | TokenKind::LParen => true,
        TokenKind::Ident => {
            let word = token_text(text, tokens[previous].range);
            matches!(
                word,
                "const"
                    | "let"
                    | "var"
                    | "public"
                    | "private"
                    | "protected"
                    | "readonly"
                    | "static"
                    | "declare"
                    | "abstract"
                    | "override"
                    | "async"
                    | "get"
                    | "set"
                    | "accessor"
            ) || (previous >= 1 && tokens[previous - 1].kind == TokenKind::At)
        }
        _ => crate::syntax::ends_declaration(tokens, text, name),
    }
}
