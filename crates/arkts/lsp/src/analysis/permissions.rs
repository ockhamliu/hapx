//! SDK permission requirements at call sites (reference `tsCheck` 28079).

use std::collections::BTreeSet;

use crate::analysis::body::{Body, Expr, ExprId, Lit};
use crate::analysis::diagnostics::{Diagnostic, DiagnosticCode, Severity};
use crate::analysis::sdk_surface::{
    AnnotationKind, ApiVersion, SdkSurface, SurfaceDecl, SurfaceSignature, SurfaceType,
    VersionRange,
};
use crate::text::TextRange;

#[derive(Debug, Clone, PartialEq, Eq)]
enum PermissionExpr {
    Permission(String),
    And(Box<PermissionExpr>, Box<PermissionExpr>),
    Or(Box<PermissionExpr>, Box<PermissionExpr>),
}

impl PermissionExpr {
    fn satisfied_by(&self, granted: &BTreeSet<String>) -> bool {
        match self {
            PermissionExpr::Permission(permission) => granted.contains(permission),
            PermissionExpr::And(left, right) => {
                left.satisfied_by(granted) && right.satisfied_by(granted)
            }
            PermissionExpr::Or(left, right) => {
                left.satisfied_by(granted) || right.satisfied_by(granted)
            }
        }
    }
}

pub(crate) fn diagnostic_for(
    surface: &SdkSurface<'_, '_>,
    declarations: &[SurfaceDecl],
    granted: &BTreeSet<String>,
    range: TextRange,
    compile: ApiVersion,
    body: &Body,
    args: &[ExprId],
) -> Option<Diagnostic> {
    diagnostic_for_impl(
        surface,
        declarations,
        granted,
        range,
        compile,
        args.len(),
        Some((body, args)),
    )
}

/// A property read that resolved to an SDK declaration.
///
/// Properties carry the same structured annotations as calls, but they have no
/// signature or argument list. The active block at the compile level decides
/// which permission expression applies.
pub(crate) fn diagnostic_for_read(
    surface: &SdkSurface<'_, '_>,
    declarations: &[SurfaceDecl],
    granted: &BTreeSet<String>,
    range: TextRange,
    compile: ApiVersion,
) -> Option<Diagnostic> {
    diagnostic_from_declarations(surface, declarations, granted, range, compile)
}

/// Token-scanned overload check where the argument count is known but the HIR
/// argument expressions are not. Literal-typed overloads stay unselected
/// because this form cannot prove which literal selected them.
pub(crate) fn diagnostic_for_arity(
    surface: &SdkSurface<'_, '_>,
    declarations: &[SurfaceDecl],
    granted: &BTreeSet<String>,
    range: TextRange,
    compile: ApiVersion,
    arg_count: usize,
) -> Option<Diagnostic> {
    diagnostic_for_impl(
        surface,
        declarations,
        granted,
        range,
        compile,
        arg_count,
        None,
    )
}

fn diagnostic_for_impl(
    surface: &SdkSurface<'_, '_>,
    declarations: &[SurfaceDecl],
    granted: &BTreeSet<String>,
    range: TextRange,
    compile: ApiVersion,
    arg_count: usize,
    arguments: Option<(&Body, &[ExprId])>,
) -> Option<Diagnostic> {
    let mut selected = Vec::new();
    for declaration in declarations {
        let signatures = surface.call_signatures_of_decl(declaration)?;
        let signature_declarations = surface.call_signature_declarations(declaration);
        if !signatures.complete || signatures.signatures.len() != signature_declarations.len() {
            return None;
        }
        for (signature, declaration) in signatures
            .signatures
            .iter()
            .zip(signature_declarations.iter())
        {
            if arity_matches(signature, arg_count)
                && arguments_match_signature(signature, arguments)
                && !selected.iter().any(|found: &SurfaceDecl| {
                    found.module.path == declaration.module.path
                        && found.name_range == declaration.name_range
                })
            {
                selected.push(declaration.clone());
            }
        }
    }
    if selected.is_empty() {
        return None;
    }
    diagnostic_from_declarations(surface, &selected, granted, range, compile)
}

fn diagnostic_from_declarations(
    surface: &SdkSurface<'_, '_>,
    declarations: &[SurfaceDecl],
    granted: &BTreeSet<String>,
    range: TextRange,
    compile: ApiVersion,
) -> Option<Diagnostic> {
    let mut expressions = Vec::new();
    let mut details = Vec::new();
    for declaration in declarations {
        let annotations = surface.decl_annotations(declaration)?;
        if !annotations.complete {
            return None;
        }
        let block_index = annotations.block_at(compile)?;
        let block = annotations.blocks.get(block_index)?;
        let mut active = Vec::new();
        let mut legacy = Vec::new();
        let mut found = false;
        for entry in block
            .entries
            .iter()
            .filter(|entry| entry.kind == AnnotationKind::Permission)
        {
            let (spelling, explicit_range) = permission_spelling(entry)?;
            let range = explicit_range.or_else(|| entry.range_in(block))?;
            let (expression, display) = parse_permission_requirement(&spelling)?;
            let detail = display.clone();
            if !details.contains(&detail) {
                details.push(detail);
            }
            if range.contains(compile) {
                active.push(expression);
            } else if range.to.is_some_and(|to| to < compile) {
                // Older SDKs retain a permission after its documented upper
                // bound while the declaration itself still exists. It remains
                // a requirement, but it must not become an any-of alternative
                // for a newer versioned requirement.
                legacy.push(expression);
            }
            found = true;
        }
        if !found {
            return None;
        }
        if !active.is_empty() {
            expressions.extend(active);
        } else if !legacy.is_empty() {
            expressions.extend(legacy);
        } else {
            // Every requirement starts in a future version.
            return None;
        }
    }
    if details.is_empty()
        || expressions
            .iter()
            .any(|expression| expression.satisfied_by(granted))
    {
        return None;
    }
    Some(Diagnostic::new(
        DiagnosticCode::PermissionNotDeclared,
        Severity::Warning,
        range,
        format!(
            "To use this API, you need to apply for the permissions: {}",
            details.join(", ")
        ),
    ))
}

fn permission_spelling(
    entry: &crate::analysis::sdk_surface::AnnotationEntry,
) -> Option<(String, Option<VersionRange>)> {
    let value = entry.display_value_multiline();
    let lowered = value.to_ascii_lowercase();
    let Some(open) = lowered.rfind("[since") else {
        return Some((value, None));
    };
    let tail = &value[open..];
    let range = VersionRange::parse_qualifier(tail)?;
    Some((value[..open].trim().to_owned(), Some(range)))
}

fn arguments_match_signature(
    signature: &SurfaceSignature,
    arguments: Option<(&Body, &[ExprId])>,
) -> bool {
    match arguments {
        Some((body, args)) => literal_arguments_match(signature, body, args),
        None => !signature_has_literal_parameters(signature),
    }
}

fn signature_has_literal_parameters(signature: &SurfaceSignature) -> bool {
    signature
        .parameters
        .iter()
        .any(|parameter| type_has_literal(&parameter.ty))
}

fn type_has_literal(ty: &SurfaceType) -> bool {
    match ty {
        SurfaceType::Literal(_) => true,
        SurfaceType::Union(options) => options.iter().any(type_has_literal),
        _ => false,
    }
}

fn arity_matches(signature: &SurfaceSignature, arg_count: usize) -> bool {
    let required = signature
        .parameters
        .iter()
        .filter(|parameter| !parameter.optional && !parameter.rest)
        .count();
    let rest = signature.parameters.iter().any(|parameter| parameter.rest);
    required <= arg_count && (rest || arg_count <= signature.parameters.len())
}

/// Whether the call's literal arguments select this overload.
///
/// An event-style API repeats one function for each string literal
/// (`on('locationChange', …)` and `on('locationError', …)`). Arity alone would
/// merge every overload and either miss the selected permission or borrow an
/// unrelated overload's requirement. A literal-typed parameter is therefore a
/// hard discriminator. Non-literal parameter types keep the arity answer, and
/// any unreadable argument leaves this overload unselected.
fn literal_arguments_match(signature: &SurfaceSignature, body: &Body, args: &[ExprId]) -> bool {
    signature
        .parameters
        .iter()
        .zip(args.iter())
        .all(|(parameter, argument)| {
            let Some(argument) = body.exprs.get(argument.index()) else {
                return false;
            };
            literal_type_accepts(&parameter.ty, argument)
        })
}

fn literal_type_accepts(ty: &SurfaceType, argument: &Expr) -> bool {
    match ty {
        SurfaceType::Literal(expected) => literal_equals(expected, argument),
        SurfaceType::Union(options) => options
            .iter()
            .any(|option| literal_type_accepts(option, argument)),
        _ => true,
    }
}

fn literal_equals(expected: &str, argument: &Expr) -> bool {
    match argument {
        Expr::Lit(Lit::Str(value)) => {
            unquote(expected).is_some_and(|expected| expected == value.as_ref())
        }
        Expr::Lit(Lit::Bool(value)) => expected == if *value { "true" } else { "false" },
        Expr::Lit(Lit::Null) => expected == "null",
        _ => false,
    }
}

fn unquote(value: &str) -> Option<&str> {
    let bytes = value.as_bytes();
    (bytes.len() >= 2 && matches!(bytes[0], b'\'' | b'"') && bytes.last() == Some(&bytes[0]))
        .then(|| &value[1..value.len() - 1])
}

#[cfg(test)]
fn parse_permission_expression(value: &str) -> Option<PermissionExpr> {
    parse_permission_requirement(value).map(|(expression, _)| expression)
}

fn parse_permission_requirement(value: &str) -> Option<(PermissionExpr, String)> {
    let tokens = permission_tokens(value)?;
    let mut parser = PermissionParser {
        tokens: tokens.clone(),
        index: 0,
        depth: 0,
    };
    let expression = parser.parse_or()?;
    if parser
        .tokens
        .get(parser.index)
        .is_some_and(|token| token.text == ")")
    {
        return None;
    }
    let first = tokens.first()?;
    let last = tokens.get(parser.index.checked_sub(1)?)?;
    let display = value.get(first.start..last.end)?.trim().to_owned();
    Some((expression, display))
}

#[derive(Clone)]
struct PermissionToken {
    text: String,
    start: usize,
    end: usize,
}

fn permission_tokens(value: &str) -> Option<Vec<PermissionToken>> {
    let mut tokens = Vec::new();
    let mut current = String::new();
    let mut start = 0usize;
    for (offset, character) in value.char_indices() {
        if character.is_whitespace() {
            if !current.is_empty() {
                tokens.push(PermissionToken {
                    text: std::mem::take(&mut current),
                    start,
                    end: offset,
                });
            }
        } else if matches!(character, '(' | ')') {
            if !current.is_empty() {
                tokens.push(PermissionToken {
                    text: std::mem::take(&mut current),
                    start,
                    end: offset,
                });
            }
            tokens.push(PermissionToken {
                text: character.to_string(),
                start: offset,
                end: offset + character.len_utf8(),
            });
        } else {
            if current.is_empty() {
                start = offset;
            }
            current.push(character);
        }
    }
    if !current.is_empty() {
        tokens.push(PermissionToken {
            text: current,
            start,
            end: value.len(),
        });
    }
    (!tokens.is_empty()).then_some(tokens)
}

struct PermissionParser {
    tokens: Vec<PermissionToken>,
    index: usize,
    depth: usize,
}

impl PermissionParser {
    fn parse_or(&mut self) -> Option<PermissionExpr> {
        let mut expression = self.parse_and()?;
        while self.peek("or") {
            self.index += 1;
            let right = self.parse_and()?;
            expression = PermissionExpr::Or(Box::new(expression), Box::new(right));
        }
        Some(expression)
    }

    fn parse_and(&mut self) -> Option<PermissionExpr> {
        let mut expression = self.parse_atom()?;
        while self.peek("and") {
            self.index += 1;
            let right = self.parse_atom()?;
            expression = PermissionExpr::And(Box::new(expression), Box::new(right));
        }
        Some(expression)
    }

    fn parse_atom(&mut self) -> Option<PermissionExpr> {
        if self.depth >= 64 {
            return None;
        }
        if self.peek("(") {
            self.index += 1;
            self.depth += 1;
            let expression = self.parse_or()?;
            self.depth -= 1;
            if !self.peek(")") {
                return None;
            }
            self.index += 1;
            return Some(expression);
        }
        let token = self.tokens.get(self.index)?;
        let token = token.text.as_str();
        if token == ")" || token.eq_ignore_ascii_case("and") || token.eq_ignore_ascii_case("or") {
            return None;
        }
        self.index += 1;
        Some(PermissionExpr::Permission(token.to_owned()))
    }

    fn peek(&self, expected: &str) -> bool {
        self.tokens
            .get(self.index)
            .is_some_and(|token| token.text.eq_ignore_ascii_case(expected))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn granted(values: &[&str]) -> BTreeSet<String> {
        values.iter().map(|value| (*value).to_owned()).collect()
    }

    #[test]
    fn permission_expressions_honor_precedence_parentheses_and_all() {
        let expression =
            parse_permission_expression("A and (B or C)").expect("the expression parses");
        assert!(expression.satisfied_by(&granted(&["A", "B"])));
        assert!(!expression.satisfied_by(&granted(&["A"])));
        assert!(!expression.satisfied_by(&granted(&["B", "C"])));

        let expression =
            parse_permission_expression("A or B and C").expect("the expression parses");
        assert!(expression.satisfied_by(&granted(&["A"])));
        assert!(!expression.satisfied_by(&granted(&["B"])));
        assert!(expression.satisfied_by(&granted(&["B", "C"])));
    }

    #[test]
    fn malformed_permission_expressions_fail_closed() {
        assert!(parse_permission_expression("A and").is_none());
        assert!(parse_permission_expression("(A or B").is_none());
        assert!(parse_permission_expression("").is_none());
    }

    #[test]
    fn continuation_lines_keep_expression_breaks_and_drop_documentation_prose() {
        let (expression, display) =
            parse_permission_requirement("A or (A and\nB)").expect("the expression continues");
        assert!(expression.satisfied_by(&granted(&["A"])));
        assert_eq!(display, "A or (A and\nB)");

        let (expression, display) =
            parse_permission_requirement("A\nThis field also describes the result.")
                .expect("prose after a complete expression is documentation");
        assert!(expression.satisfied_by(&granted(&["A"])));
        assert_eq!(display, "A");
    }
}
