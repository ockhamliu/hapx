use crate::analysis::sdk_surface::{SurfaceMember, SurfaceSignature, SurfaceType};
use crate::syntax::{Token, TokenKind};
use crate::text::TextRange;

pub(super) fn member_call_result_type(
    member: &SurfaceMember,
    argument_count: usize,
) -> Option<SurfaceType> {
    let callable: Vec<_> = member
        .signatures
        .iter()
        .filter(|signature| !signature.has_body)
        .collect();
    let selected: Vec<_> = callable
        .iter()
        .copied()
        .filter(|signature| signature_accepts_arity(signature, argument_count))
        .collect();
    if !callable.is_empty() && selected.is_empty() {
        return None;
    }
    let mut result = None;
    for signature in selected {
        let next = match signature.result {
            crate::analysis::receiver::CallResult::Direct => signature.ret.clone(),
            crate::analysis::receiver::CallResult::Wrapped(
                crate::analysis::receiver::ResultWrapper::Async,
            ) => SurfaceType::Name {
                path: vec!["Promise".to_string()],
                args: vec![signature.ret.clone()],
            },
            crate::analysis::receiver::CallResult::Wrapped(
                crate::analysis::receiver::ResultWrapper::Promise
                | crate::analysis::receiver::ResultWrapper::Sequence,
            ) => signature.ret.clone(),
        };
        if result.as_ref().is_some_and(|held| held != &next) {
            return None;
        }
        result = Some(next);
    }
    if result.is_none()
        && let SurfaceType::Function { ret, .. } = &member.ty
    {
        result = Some((**ret).clone());
    }
    result
}

fn signature_accepts_arity(signature: &SurfaceSignature, argument_count: usize) -> bool {
    let required = signature
        .parameters
        .iter()
        .filter(|parameter| !parameter.optional && !parameter.rest)
        .count();
    let rest = signature.parameters.iter().any(|parameter| parameter.rest);
    required <= argument_count && (rest || argument_count <= signature.parameters.len())
}

pub(super) fn call_argument_count(tokens: &[Token], open: usize, close: usize) -> Option<usize> {
    if tokens.get(open)?.kind != TokenKind::LParen
        || tokens.get(close)?.kind != TokenKind::RParen
        || close <= open
    {
        return None;
    }
    if close == open + 1 {
        return Some(0);
    }
    let mut parentheses = 0usize;
    let mut brackets = 0usize;
    let mut braces = 0usize;
    let mut arguments = 1usize;
    for token in &tokens[open + 1..close] {
        match token.kind {
            TokenKind::LParen => parentheses += 1,
            TokenKind::RParen => parentheses = parentheses.checked_sub(1)?,
            TokenKind::LBracket => brackets += 1,
            TokenKind::RBracket => brackets = brackets.checked_sub(1)?,
            TokenKind::LBrace => braces += 1,
            TokenKind::RBrace => braces = braces.checked_sub(1)?,
            TokenKind::Comma if parentheses == 0 && brackets == 0 && braces == 0 => {
                arguments += 1;
            }
            _ => {}
        }
    }
    (parentheses == 0 && brackets == 0 && braces == 0).then_some(arguments)
}

pub(super) fn token_text_for_range(text: &str, range: TextRange) -> Option<&str> {
    text.get(usize::from(range.start())..usize::from(range.end()))
}

/// The type name a local declaration writes, or the class its `new`
/// initializer constructs.
pub(super) fn declaration_type_owner(
    text: &str,
    tokens: &[Token],
    declaration: usize,
) -> Option<String> {
    let mut index = declaration + 1;
    while matches!(
        tokens.get(index).map(|token| token.kind),
        Some(TokenKind::Question | TokenKind::Exclamation)
    ) {
        index += 1;
    }
    if tokens.get(index).map(|token| token.kind) == Some(TokenKind::Colon) {
        return written_type_owner(text, tokens, index + 1);
    }
    let equal = tokens
        .iter()
        .enumerate()
        .skip(index)
        .take_while(|(_, token)| {
            !matches!(
                token.kind,
                TokenKind::Semi | TokenKind::Comma | TokenKind::RParen
            )
        })
        .find(|(_, token)| token.kind == TokenKind::Eq)
        .map(|(index, _)| index)?;
    initializer_type_owner(text, tokens, equal + 1)
        .or_else(|| initializer_asserted_type_owner(text, tokens, equal + 1))
}

/// The type owner written on the declarator itself, before its initializer.
pub(super) fn declaration_annotation_owner(
    text: &str,
    tokens: &[Token],
    declaration: usize,
) -> Option<String> {
    let mut index = declaration + 1;
    while matches!(
        tokens.get(index).map(|token| token.kind),
        Some(TokenKind::Question | TokenKind::Exclamation)
    ) {
        index += 1;
    }
    (tokens.get(index)?.kind == TokenKind::Colon)
        .then(|| written_type_owner(text, tokens, index + 1))
        .flatten()
}

fn written_type_owner(text: &str, tokens: &[Token], start: usize) -> Option<String> {
    match tokens.get(start)?.kind {
        TokenKind::String => Some("String".to_string()),
        TokenKind::Number => Some("Number".to_string()),
        TokenKind::LBracket => Some("Array".to_string()),
        TokenKind::Ident => {
            let token = &tokens[start];
            let name = token_text_for_range(text, token.range)?;
            match name {
                "string" => Some("String".to_string()),
                "number" => Some("Number".to_string()),
                "boolean" => Some("Boolean".to_string()),
                _ if tokens.get(start + 1).map(|token| token.kind) == Some(TokenKind::LBracket) => {
                    Some("Array".to_string())
                }
                _ if matches!(
                    tokens.get(start + 1).map(|token| token.kind),
                    Some(TokenKind::Lt | TokenKind::Pipe)
                ) =>
                {
                    Some(name.to_string())
                }
                _ => {
                    let mut owner = name.to_string();
                    let mut index = start + 1;
                    while tokens.get(index).map(|token| token.kind) == Some(TokenKind::Dot) {
                        let next = tokens.get(index + 1)?;
                        if next.kind != TokenKind::Ident {
                            break;
                        }
                        owner.push('.');
                        owner.push_str(token_text_for_range(text, next.range)?);
                        index += 2;
                    }
                    Some(owner)
                }
            }
        }
        _ => None,
    }
}

fn initializer_type_owner(text: &str, tokens: &[Token], start: usize) -> Option<String> {
    let token = tokens.get(start)?;
    match token.kind {
        TokenKind::String | TokenKind::Template | TokenKind::TemplateHead => {
            Some("String".to_string())
        }
        TokenKind::Number | TokenKind::BigInt => Some("Number".to_string()),
        TokenKind::LBracket => Some("Array".to_string()),
        TokenKind::Ident => {
            let first = token_text_for_range(text, token.range)?;
            if first == "new" {
                written_type_owner(text, tokens, start + 1)
            } else {
                None
            }
        }
        _ => None,
    }
}

fn initializer_asserted_type_owner(text: &str, tokens: &[Token], start: usize) -> Option<String> {
    let mut depth = 0usize;
    for (index, token) in tokens.iter().enumerate().skip(start) {
        match token.kind {
            TokenKind::LParen | TokenKind::LBracket | TokenKind::LBrace => depth += 1,
            TokenKind::RParen | TokenKind::RBracket | TokenKind::RBrace => {
                if depth == 0 {
                    return None;
                }
                depth -= 1;
            }
            TokenKind::Semi | TokenKind::Comma if depth == 0 => return None,
            TokenKind::Ident
                if depth == 0 && token_text_for_range(text, token.range) == Some("as") =>
            {
                return written_type_owner(text, tokens, index + 1);
            }
            _ => {}
        }
    }
    None
}

/// The declaration named by an inferred type display.
pub(super) fn inferred_type_owner(display: &str) -> Option<String> {
    let display = display
        .trim()
        .trim_matches(|character| matches!(character, '(' | ')'));
    if has_top_level_operator(display) {
        return None;
    }
    if display.ends_with("[]") {
        return Some("Array".to_string());
    }
    if display.starts_with('"') || display.starts_with('\'') || display == "string" {
        return Some("String".to_string());
    }
    if display == "number" || display.chars().next()?.is_ascii_digit() {
        return Some("Number".to_string());
    }
    if matches!(display, "boolean" | "true" | "false") {
        return Some("Boolean".to_string());
    }
    let end = display
        .find(|character: char| {
            !(character.is_alphanumeric() || matches!(character, '_' | '$' | '.'))
        })
        .unwrap_or(display.len());
    let first = display.get(..end)?;
    if first.is_empty() || matches!(first, "unknown" | "never" | "void" | "any" | "undefined") {
        return None;
    }
    Some(first.to_string())
}

pub(super) fn has_top_level_operator(display: &str) -> bool {
    let mut depth = 0usize;
    for character in display.chars() {
        match character {
            '(' | '[' | '{' | '<' => depth += 1,
            ')' | ']' | '}' | '>' => depth = depth.saturating_sub(1),
            '|' | '&' if depth == 0 => return true,
            _ => {}
        }
    }
    false
}

pub(super) fn nullable_constituent(ty: &SurfaceType) -> Option<&SurfaceType> {
    let SurfaceType::Union(constituents) = ty else {
        return None;
    };
    let mut object = None;
    for constituent in constituents {
        if matches!(
            constituent,
            SurfaceType::Name { path, .. }
                if matches!(path.as_slice(), [name] if matches!(name.as_str(), "null" | "undefined"))
        ) {
            continue;
        }
        if object.replace(constituent).is_some() {
            return None;
        }
    }
    object
}
