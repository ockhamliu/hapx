//! Candidate re-lex/re-parse and semantic safety checks.
//!
//! A rendered candidate is not trusted because it was produced by the
//! formatter. It is parsed again with the same [`ParseConfig`], and it must
//! satisfy three independent contracts before it can be written:
//!
//! 1. the candidate parses with no syntax/lexical error and contains no
//!    recovered error node;
//! 2. its significant `(kind, text)` fingerprint is identical to the input's
//!    (after the documented maximal-munch canonicalisation in
//!    [`crate::Fingerprint`]);
//! 3. every automatic-semicolon-insertion-sensitive line break (`return`,
//!    `throw`, `break`, `continue`, `yield` and postfix `++`/`--`) is exactly
//!    where it was in the input.
//!
//! Only the original whitespace may change. A failed check returns a
//! structured error and no candidate text.

use arkts_syntax::error::SyntaxErrorKind;
use arkts_syntax::{
    GreenElement, GreenNode, SyntaxError, TextPosition, TokenKind, parse_with_config,
};
use arkts_syntax::{ParseConfig, SyntaxKind};

use crate::error::ArktsFormatError;
use crate::fingerprint::{Fingerprint, canonical_parts};

/// Re-parses `candidate` and enforces every safety contract against
/// `original`.
pub(crate) fn validate_candidate(
    original: &GreenNode,
    candidate: &str,
    config: ParseConfig,
) -> Result<(), ArktsFormatError> {
    let parsed = parse_with_config(candidate, config);
    if let Some(error) = parsed.errors.first() {
        return Err(ArktsFormatError::candidate(
            "re-parse",
            format!(
                "the candidate does not parse at byte {}: {}",
                usize::from(error.range.start()),
                error.message
            ),
        ));
    }
    if let Some(offset) = first_error_node(&parsed.green) {
        return Err(ArktsFormatError::candidate(
            "re-parse",
            format!("the candidate contains an error node at byte {offset}"),
        ));
    }

    let original_fingerprint = Fingerprint::from_tree(original);
    let candidate_fingerprint = Fingerprint::from_tree(&parsed.green);
    if original_fingerprint != candidate_fingerprint {
        return Err(ArktsFormatError::candidate(
            "fingerprint",
            describe_fingerprint_difference(&original_fingerprint, &candidate_fingerprint),
        ));
    }
    if original_fingerprint.concatenated_text() != candidate_fingerprint.concatenated_text() {
        return Err(ArktsFormatError::candidate(
            "token-text",
            "the significant-token text concatenation changed".to_owned(),
        ));
    }

    check_asi_boundaries(original, &parsed.green)?;
    Ok(())
}

/// The first recovered `Error`/`ErrorExpression` node in `tree`, with its byte
/// offset.
pub(crate) fn first_error_node(tree: &GreenNode) -> Option<usize> {
    let mut stack = vec![(tree.clone(), TextPosition::new(0))];
    while let Some((node, start)) = stack.pop() {
        if matches!(node.kind(), SyntaxKind::Error | SyntaxKind::ErrorExpression) {
            return Some(usize::from(start));
        }
        let mut offset = start;
        for child in node.children() {
            let end = offset + child.text_len();
            if let GreenElement::Node(child) = child {
                stack.push((child, offset));
            }
            offset = end;
        }
    }
    None
}

/// Byte offsets of every `GtEq` token inside a type-parameter list.
///
/// These are the only glued tokens the formatter repairs, and only when the
/// raw parse had a diagnostic and the repaired parse is completely clean.
pub(crate) fn generic_close_offsets(tree: &GreenNode) -> Vec<usize> {
    let mut offsets = Vec::new();
    let mut stack = vec![(tree.clone(), TextPosition::new(0))];
    while let Some((node, start)) = stack.pop() {
        let in_type_parameters = node.kind() == SyntaxKind::TypeParameterList;
        let mut offset = start;
        for child in node.children() {
            let end = offset + child.text_len();
            match child {
                GreenElement::Token(token) => {
                    if in_type_parameters
                        && token.kind() == SyntaxKind::Token(TokenKind::GtEq)
                        && token.text() == ">="
                    {
                        offsets.push(usize::from(offset));
                    }
                }
                GreenElement::Node(c) => stack.push((c, offset)),
            }
            offset = end;
        }
    }
    offsets.sort_unstable();
    offsets
}

/// Inserts the one space a type-parameter list needs between `>` and `=`.
///
/// The caller already checked that every offset names a `>=` token inside a
/// type-parameter list. Offsets are applied from the end so earlier offsets
/// stay valid.
pub(crate) fn repair_generic_closers(source: &str, offsets: &[usize]) -> Option<String> {
    let mut repaired = source.to_owned();
    for offset in offsets.iter().rev().copied() {
        if repaired.as_bytes().get(offset..offset + 2) != Some(b">=") {
            return None;
        }
        repaired.replace_range(offset + 1..offset + 1, " ");
    }
    Some(repaired)
}

fn check_asi_boundaries(
    original: &GreenNode,
    candidate: &GreenNode,
) -> Result<(), ArktsFormatError> {
    let original_tokens = hazard_tokens(original);
    let candidate_tokens = hazard_tokens(candidate);
    if original_tokens.len() != candidate_tokens.len() {
        return Err(ArktsFormatError::candidate(
            "asi",
            "the token count changed while checking line-start semantics".to_owned(),
        ));
    }
    for (index, (before, after)) in original_tokens
        .iter()
        .zip(candidate_tokens.iter())
        .enumerate()
    {
        if index == 0 {
            continue;
        }
        let previous = &original_tokens[index - 1];
        // Restricted productions are checked on the boundary *after* the
        // keyword (`return` / `throw` / …) and *before* a postfix update
        // operator. The boundary after `++`/`--` is an ordinary statement
        // boundary: it may move onto its own line without changing ASI.
        let restricted = (is_restricted_keyword(previous) && can_start_operand(before))
            || before.kind == SyntaxKind::Token(TokenKind::PlusPlus)
            || before.kind == SyntaxKind::Token(TokenKind::MinusMinus);
        if restricted && before.newline_before != after.newline_before {
            return Err(ArktsFormatError::candidate(
                "asi",
                format!(
                    "line break before token {index} ({:?}) after {:?} changed from {} to {}; the input relies on automatic semicolon insertion",
                    before.text,
                    original_tokens[index - 1].text,
                    before.newline_before,
                    after.newline_before
                ),
            ));
        }
    }
    Ok(())
}

fn can_start_operand(token: &HazardToken) -> bool {
    !matches!(
        token.text.as_str(),
        ";" | "," | ")" | "]" | "}" | "else" | "catch" | "finally" | "case" | "default"
    )
}

fn is_restricted_keyword(token: &HazardToken) -> bool {
    matches!(
        token.text.as_str(),
        "return" | "throw" | "break" | "continue" | "yield"
    )
}

#[derive(Clone, Debug)]
struct HazardToken {
    kind: SyntaxKind,
    text: String,
    newline_before: bool,
}

fn hazard_tokens(tree: &GreenNode) -> Vec<HazardToken> {
    let mut out = Vec::new();
    let mut newline = false;
    for (token, _) in arkts_syntax::tree::tokens_with_ranges(tree, TextPosition::new(0)) {
        let kind = token.kind();
        let text = token.text();
        if kind == SyntaxKind::Whitespace {
            newline |= text.contains('\n') || text.contains('\r');
            continue;
        }
        if kind.is_trivia() {
            // A line terminator inside a block comment participates in ASI
            // just like one in whitespace.
            newline |= text.contains('\n') || text.contains('\r');
            continue;
        }
        let mut first = true;
        match canonical_parts(kind, text) {
            Some(parts) => {
                for (part, part_kind) in parts {
                    out.push(HazardToken {
                        kind: SyntaxKind::Token(*part_kind),
                        text: (*part).to_owned(),
                        newline_before: newline && first,
                    });
                    first = false;
                }
            }
            None => out.push(HazardToken {
                kind,
                text: text.to_owned(),
                newline_before: newline,
            }),
        }
        newline = false;
    }
    out
}

fn describe_fingerprint_difference(original: &Fingerprint, candidate: &Fingerprint) -> String {
    let limit = original.tokens().len().min(candidate.tokens().len());
    for index in 0..limit {
        if original.tokens()[index] != candidate.tokens()[index] {
            return format!(
                "token {index} changed from ({:?}, {:?}) to ({:?}, {:?})",
                original.tokens()[index].kind,
                original.tokens()[index].text,
                candidate.tokens()[index].kind,
                candidate.tokens()[index].text
            );
        }
    }
    format!(
        "token count changed from {} to {}",
        original.tokens().len(),
        candidate.tokens().len()
    )
}

/// Whether a parser diagnostic came from the lexer.
pub(crate) fn is_lexical_error(error: &SyntaxError) -> bool {
    matches!(
        error.kind,
        Some(
            SyntaxErrorKind::LexInvalidCharacter
                | SyntaxErrorKind::LexUnterminatedString
                | SyntaxErrorKind::LexUnterminatedTemplate
                | SyntaxErrorKind::LexInvalidNumber
                | SyntaxErrorKind::LexUnterminatedComment
                | SyntaxErrorKind::LexCommaExpected
                | SyntaxErrorKind::LexTokenExpected
                | SyntaxErrorKind::LexDigitExpected
                | SyntaxErrorKind::LexHexDigitExpected
                | SyntaxErrorKind::LexBinaryDigitExpected
                | SyntaxErrorKind::LexOctalDigitExpected
                | SyntaxErrorKind::LexNumericSeparatorNotAllowed
                | SyntaxErrorKind::LexConsecutiveNumericSeparators
                | SyntaxErrorKind::LexUnicodeEscapeInvalid
                | SyntaxErrorKind::LexUnicodeEscapeValueOutOfRange
                | SyntaxErrorKind::LexUnterminatedUnicodeEscape
                | SyntaxErrorKind::LexBigIntExponentialNotation
                | SyntaxErrorKind::LexBigIntMustBeInteger
        )
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use arkts_syntax::parse_with_config;

    fn javascript(source: &str) -> arkts_syntax::ParseOutput {
        parse_with_config(source, ParseConfig::javascript())
    }

    #[test]
    fn removing_a_return_newline_is_rejected_even_with_equal_tokens() {
        let original = javascript("function f(){return\n1}");
        assert!(original.errors.is_empty());
        let error = validate_candidate(
            &original.green,
            "function f(){return 1}",
            ParseConfig::javascript(),
        )
        .expect_err("joining return and its value must be refused");
        assert!(
            matches!(&error, ArktsFormatError::Candidate { check, .. } if *check == "asi"),
            "{error:?}"
        );
    }

    #[test]
    fn preserving_the_return_newline_is_accepted() {
        let original = javascript("function f(){return\n1}");
        validate_candidate(
            &original.green,
            "function f() {\n  return\n  1\n}",
            ParseConfig::javascript(),
        )
        .expect("whitespace-only changes are valid");
    }

    #[test]
    fn changing_a_significant_token_is_rejected() {
        let original = javascript("const a = 1;");
        let error = validate_candidate(&original.green, "const a = 2;", ParseConfig::javascript())
            .expect_err("a changed literal must be refused");
        assert!(
            matches!(&error, ArktsFormatError::Candidate { check, .. } if *check == "fingerprint"),
            "{error:?}"
        );
    }

    #[test]
    fn dropping_a_comment_is_rejected() {
        let original = javascript("const a = 1; // keep\n");
        let error =
            validate_candidate(&original.green, "const a = 1;\n", ParseConfig::javascript())
                .expect_err("a dropped comment must be refused");
        assert!(
            matches!(&error, ArktsFormatError::Candidate { check, .. } if *check == "fingerprint"),
            "{error:?}"
        );
    }
}
