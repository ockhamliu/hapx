//! Post-parse checks for the explicit static ETS (ArkTS 1.2) grammar.
//!
//! The parser builds [`SyntaxKind::Decorator`] nodes for static ETS
//! annotation uses, with each argument as a structured expression node. This
//! module reads those nodes once the tree exists, so validation sees the same
//! shapes a consumer sees and can anchor a diagnostic on the exact value
//! expression instead of re-scanning tokens.
//!
//! Only the explicit [`LanguageMode::EtsStatic`](crate::LanguageMode::EtsStatic)
//! grammar calls [`validate_annotations`]; ordinary ArkTS 1.1, TypeScript and
//! JavaScript keep decorators as a flat token run and never reach this file.

use crate::error::{SyntaxError, SyntaxErrorKind};
use crate::green::{GreenElement, GreenNode};
use crate::kind::SyntaxKind;
use crate::lexer::TokenKind;
use crate::text::{TextPosition, TextRange};
use crate::tree;

/// Validate every static ETS annotation use in `root`.
///
/// An annotation takes one argument at most, and each value must be a
/// constant literal shape. Identifiers and member expressions are accepted
/// here because their constant-ness is a semantic check the syntax layer does
/// not own.
pub(super) fn validate_annotations(root: &GreenNode, errors: &mut Vec<SyntaxError>) {
    // Pre-order, source order, on a heap stack: the CST can be a 50k-term
    // member chain, and this walk runs on every explicit static parse even
    // when the file contains no annotation at all.
    let mut stack = vec![(root.clone(), TextPosition::new(0))];
    while let Some((node, start)) = stack.pop() {
        match node.kind() {
            SyntaxKind::Decorator => validate_decorator(
                &node,
                TextRange::new(start, start + node.text_len()),
                errors,
            ),
            SyntaxKind::AnnotationDeclaration => {
                validate_annotation_defaults(
                    &node,
                    TextRange::new(start, start + node.text_len()),
                    errors,
                );
            }
            _ => {}
        }
        let children = tree::children_with_ranges(&node, start);
        for (element, range) in children.into_iter().rev() {
            if let GreenElement::Node(child) = element {
                stack.push((child, range.start()));
            }
        }
    }
}

fn validate_decorator(node: &GreenNode, range: TextRange, errors: &mut Vec<SyntaxError>) {
    let arguments = direct_nodes(node, range.start());
    if let Some(second) = arguments.get(1) {
        push(
            errors,
            second.1,
            SyntaxErrorKind::EtsAnnotationSingleArgument,
            "Static ETS annotation parentheses accept one value or one named-argument object",
        );
    }
    let Some((argument, argument_range)) = arguments.first() else {
        return;
    };
    if argument.kind() == SyntaxKind::ObjectExpression {
        validate_named_argument_object(argument, *argument_range, errors);
    } else {
        validate_value(argument, *argument_range, errors);
    }
}

/// Validate a top-level named-argument object. The accepted spellings are
/// `key: value` and `key = value` (`EtsEquals`); every other property shape is
/// an argument that lacks an initializer.
fn validate_named_argument_object(
    node: &GreenNode,
    range: TextRange,
    errors: &mut Vec<SyntaxError>,
) {
    for (property, property_range) in direct_nodes(node, range.start()) {
        match property.kind() {
            SyntaxKind::PropertyAssignment => {
                if let Some((value, value_range)) =
                    direct_nodes(&property, property_range.start()).last()
                {
                    validate_value(value, *value_range, errors);
                } else {
                    invalid_value(errors, property_range);
                }
            }
            SyntaxKind::ShorthandPropertyAssignment => {
                if shorthand_has_equals(&property, property_range.start())
                    && let Some((value, value_range)) =
                        direct_nodes(&property, property_range.start()).last()
                {
                    validate_value(value, *value_range, errors);
                } else {
                    push(
                        errors,
                        property_range,
                        SyntaxErrorKind::EtsAnnotationArgumentInitializer,
                        "Static ETS annotation arguments must have initializers",
                    );
                }
            }
            SyntaxKind::FunctionDeclaration => push(
                errors,
                property_range,
                SyntaxErrorKind::EtsAnnotationArgumentInitializer,
                "Static ETS annotation arguments must have initializers",
            ),
            _ => invalid_value(errors, property_range),
        }
    }
}

/// Annotation declaration defaults are values too: the same value rule runs
/// on each `= <expr>` initializer in the body.
fn validate_annotation_defaults(node: &GreenNode, range: TextRange, errors: &mut Vec<SyntaxError>) {
    for (member, member_range) in direct_nodes(node, range.start()) {
        if member.kind() != SyntaxKind::FieldDeclaration {
            continue;
        }
        let mut after_equals = false;
        for (element, element_range) in tree::children_with_ranges(&member, member_range.start()) {
            match element {
                GreenElement::Token(token) if token.kind() == SyntaxKind::Token(TokenKind::Eq) => {
                    after_equals = true;
                }
                GreenElement::Node(child) if after_equals => {
                    validate_value(&child, element_range, errors);
                    after_equals = false;
                }
                _ => {}
            }
        }
    }
}

fn shorthand_has_equals(node: &GreenNode, start: TextPosition) -> bool {
    tree::tokens_with_ranges(node, start)
        .into_iter()
        .any(|(token, _)| token.kind() == SyntaxKind::Token(TokenKind::Eq))
}

/// Whether a node is one of the value shapes a static ETS annotation accepts.
fn validate_value(node: &GreenNode, range: TextRange, errors: &mut Vec<SyntaxError>) {
    match node.kind() {
        SyntaxKind::ParenthesizedExpression => {
            if let Some((child, child_range)) = direct_nodes(node, range.start()).first() {
                validate_value(child, *child_range, errors);
            } else {
                invalid_value(errors, range);
            }
        }
        SyntaxKind::ArrayExpression => {
            let mut expecting_element = true;
            for (element, element_range) in tree::children_with_ranges(node, range.start()) {
                match element {
                    GreenElement::Node(child) => {
                        if child.kind() == SyntaxKind::SpreadElement {
                            invalid_value(errors, element_range);
                        } else {
                            validate_value(&child, element_range, errors);
                        }
                        expecting_element = false;
                    }
                    GreenElement::Token(token)
                        if token.kind() == SyntaxKind::Token(TokenKind::Comma) =>
                    {
                        if expecting_element {
                            invalid_value(errors, element_range);
                        }
                        expecting_element = true;
                    }
                    _ => {}
                }
            }
        }
        // A nested object is not a constant annotation value. Only the
        // top-level argument is the named-argument object handled above.
        SyntaxKind::ObjectExpression => invalid_value(errors, range),
        SyntaxKind::LiteralExpression => {
            if !literal_is_constant(node, range) {
                invalid_value(errors, range);
            }
        }
        SyntaxKind::IdentifierExpression => {
            if !identifier_is_constant(node, range) {
                invalid_value(errors, range);
            }
        }
        SyntaxKind::TypeAssertionExpression => {
            // `value as T` is an `as` assertion; the angle spelling
            // `<T>value` shares HAPX's node kind and is not accepted.
            if !assertion_is_as(node, range) {
                invalid_value(errors, range);
            }
        }
        SyntaxKind::MemberExpression
        | SyntaxKind::ElementAccessExpression
        | SyntaxKind::BinaryExpression
        | SyntaxKind::PrefixUnaryExpression
        | SyntaxKind::ConditionalExpression
        | SyntaxKind::EtsInstanceOfExpression => {}
        _ => invalid_value(errors, range),
    }
}

fn assertion_is_as(node: &GreenNode, start: TextRange) -> bool {
    tree::children_with_ranges(node, start.start())
        .into_iter()
        .any(|(element, _)| matches!(element, GreenElement::Token(token) if token.text() == "as"))
}

/// Whether an identifier-shaped expression names a constant value. `this`,
/// `super` and `null` are distinct literal/expression kinds and are not valid
/// annotation values; the grammar keeps them on the identifier node, so the
/// spelling decides here.
fn identifier_is_constant(node: &GreenNode, start: TextRange) -> bool {
    tree::tokens_with_ranges(node, start.start())
        .into_iter()
        .find(|(token, _)| !token.kind().is_trivia())
        .is_some_and(|(token, _)| !matches!(token.text(), "this" | "super" | "null"))
}

/// Whether a literal expression is a string or numeric literal. Template,
/// regular-expression, bigint and character literals are not constant
/// annotation values.
fn literal_is_constant(node: &GreenNode, start: TextRange) -> bool {
    tree::tokens_with_ranges(node, start.start())
        .into_iter()
        .find(|(token, _)| !token.kind().is_trivia())
        .is_some_and(|(token, _)| {
            matches!(
                token.kind(),
                SyntaxKind::Token(TokenKind::String | TokenKind::Number)
            )
        })
}

fn invalid_value(errors: &mut Vec<SyntaxError>, range: TextRange) {
    push(
        errors,
        range,
        SyntaxErrorKind::EtsInvalidAnnotationValue,
        "Invalid value for annotation field; expected a constant literal in static ETS",
    );
}

fn push(errors: &mut Vec<SyntaxError>, range: TextRange, kind: SyntaxErrorKind, message: &str) {
    if errors
        .iter()
        .any(|error| error.range.start() == range.start())
    {
        return;
    }
    errors.push(SyntaxError::with_kind(range, kind, message));
}

/// The direct child nodes of `node`, with absolute ranges.
fn direct_nodes(node: &GreenNode, start: TextPosition) -> Vec<(GreenNode, TextRange)> {
    let mut nodes = Vec::new();
    for (element, range) in tree::children_with_ranges(node, start) {
        if let GreenElement::Node(child) = element {
            nodes.push((child, range));
        }
    }
    nodes
}
