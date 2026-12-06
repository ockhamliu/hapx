//! DevEco's `ui-consistent-check` rule.
//!
//! The rule recommends system resources for literal values that the SDK's
//! UI-consistency table already publishes:
//!
//! * `colorConsistentWarning` for `ResourceColor` attributes carrying a
//!   table-listed color;
//! * `vpAndPxSizeWarning` for the four bordered-size attributes carrying a
//!   table-listed `vp` or `px` value;
//! * `vpSizeWarning` for `padding` carrying a table-listed `vp` value.
//!
//! The value table and the `ResourceColor` attribute names are both facts from
//! the verified DevEco 26.0.0.851 SDK. Rules read only calls inside a `struct`
//! or an `@Builder`/`@Styles`/`@Extend`/`@AnimatableExtend` declaration, as
//! `ace-server` does. The value table's absence keeps the rules silent.

use crate::analysis::arkui::{ArkUiHir, ComponentDeclKind};
use crate::analysis::diagnostics::{Diagnostic, DiagnosticCode, Severity};
use crate::analysis::semantics::{MemberLookup, Members, Semantics, Signatures};
use crate::analysis::snapshot::AnalysisSnapshot;
use crate::base_db::FileId;
use crate::resources::ConsistentResources;
use crate::syntax::green::{GreenElement, GreenNode};
use crate::syntax::kind::SyntaxKind;
use crate::syntax::lexer::{Token, TokenKind, lex};
use crate::syntax::tree::{child_nodes, children_with_ranges, unquote_string};
use crate::syntax::{ParseConfig, ParseOutput};
use crate::text::{TextPosition, TextRange};

const COLOR_MESSAGE: &str = "It is recommended that you use layered parameters for easier color mode switching and theme color changing.";
const SIZE_MESSAGE: &str = "It is recommended that you use layered parameters for polymorphism development and resolution adaptation.";

const VP_AND_PX_ATTRIBUTES: &[&str] = &[
    "borderWidth",
    "borderRadius",
    "outlineWidth",
    "outlineRadius",
];

/// Run the UI-consistency rule for one parsed ArkTS document.
pub fn diagnostics(
    snapshot: &AnalysisSnapshot,
    file_id: FileId,
    parsed: &ParseOutput,
    config: ParseConfig,
    resources: &ConsistentResources,
) -> Vec<Diagnostic> {
    if resources.is_empty() {
        return Vec::new();
    }
    let hir = snapshot.arkui_hir_of_output(parsed, config);
    let semantics = snapshot.semantics();
    let tokens: Vec<Token> = lex(&parsed.green.text())
        .tokens
        .into_iter()
        .filter(|token| token.kind != TokenKind::Eof)
        .collect();
    diagnostics_from_hir(&hir, file_id, parsed, resources, &semantics, &tokens)
}

/// Run the rule over an ArkUI HIR already shared by the diagnostic pipeline.
pub(crate) fn diagnostics_from_hir(
    hir: &ArkUiHir,
    file_id: FileId,
    parsed: &ParseOutput,
    resources: &ConsistentResources,
    semantics: &Semantics<'_, '_>,
    tokens: &[Token],
) -> Vec<Diagnostic> {
    if hir.metadata.is_empty()
        && hir.builder_defs.is_empty()
        && hir.styles_defs.is_empty()
        && hir.extend_defs.is_empty()
    {
        return Vec::new();
    }
    let Some(path) = semantics.snapshot.path(file_id) else {
        return Vec::new();
    };
    let graph = semantics.graph();
    let Some(main) = graph.load(&path) else {
        return Vec::new();
    };
    let text = parsed.green.text();
    let mut out = Vec::new();
    for component in &hir.components {
        if !inside_rule_scope(hir, component.range) {
            continue;
        }
        for attribute in &component.attributes {
            for (index, argument) in attribute.args.iter().enumerate() {
                push_literal_diagnostic(
                    &attribute.name,
                    argument.range,
                    argument.text.trim(),
                    resources,
                    parameter_accepts_resource_color(
                        semantics,
                        &main,
                        &text,
                        tokens,
                        attribute.name_range,
                        index,
                        parsed,
                    ),
                    &mut out,
                );
            }
        }
    }
    for (call, range) in call_nodes(&parsed.green) {
        if !inside_rule_scope(hir, range) {
            continue;
        }
        let children = children_with_ranges(&call, range.start());
        let Some((callee, _)) = children
            .iter()
            .find(|(child, _)| matches!(child, GreenElement::Node(_)))
        else {
            continue;
        };
        let GreenElement::Node(callee) = callee else {
            continue;
        };
        let Some((attribute, name_range)) = member_name(callee, range.start()) else {
            continue;
        };
        for (index, (argument, _, argument_range)) in
            child_nodes(&children).into_iter().skip(1).enumerate()
        {
            if argument.kind() != SyntaxKind::LiteralExpression {
                continue;
            }
            let Some((value, value_range)) = string_literal(&argument, argument_range) else {
                continue;
            };
            push_literal_diagnostic(
                &attribute,
                value_range,
                &value,
                resources,
                parameter_accepts_resource_color(
                    semantics, &main, &text, tokens, name_range, index, parsed,
                ),
                &mut out,
            );
        }
    }
    out.sort_by_key(|diagnostic| diagnostic.range.start());
    out.dedup_by(|left, right| left.code == right.code && left.range == right.range);
    out
}

fn push_literal_diagnostic(
    attribute: &str,
    range: TextRange,
    raw: &str,
    resources: &ConsistentResources,
    parameter_accepts_resource_color: bool,
    out: &mut Vec<Diagnostic>,
) {
    let value = if matches!(raw.as_bytes(), [b'\'', .., b'\''] | [b'"', .., b'"']) {
        unquote_string(raw)
    } else {
        raw.into()
    };
    let diagnostic = if parameter_accepts_resource_color
        && is_color_literal(&value)
        && resources.resolve(&value).is_some()
    {
        Some((DiagnosticCode::ArkUiColorConsistent, COLOR_MESSAGE))
    } else if attribute == "padding" && is_vp_literal(&value) && resources.resolve(&value).is_some()
    {
        Some((DiagnosticCode::ArkUiVpSize, SIZE_MESSAGE))
    } else if VP_AND_PX_ATTRIBUTES.contains(&attribute)
        && is_vp_or_px_literal(&value)
        && resources.resolve(&value).is_some()
    {
        Some((DiagnosticCode::ArkUiVpAndPxSize, SIZE_MESSAGE))
    } else {
        None
    };
    if let Some((code, message)) = diagnostic {
        out.push(Diagnostic::new(
            code,
            Severity::Warning,
            range,
            message.to_string(),
        ));
    }
}

fn parameter_accepts_resource_color(
    semantics: &Semantics<'_, '_>,
    main: &std::sync::Arc<crate::analysis::module_graph::LoadedModule>,
    text: &str,
    tokens: &[Token],
    name_range: TextRange,
    parameter_index: usize,
    parsed: &ParseOutput,
) -> bool {
    let name = &text[usize::from(name_range.start())..usize::from(name_range.end())];
    if let Some(name_index) = tokens.iter().position(|token| token.range == name_range)
        && let Some(dot_index) = name_index.checked_sub(1)
        && matches!(
            tokens[dot_index].kind,
            TokenKind::Dot | TokenKind::QuestionDot
        )
        && let Some(receiver_end) = dot_index.checked_sub(1)
        && let Members::Set(set) = semantics.members_of_expression(main, text, tokens, receiver_end)
        && let MemberLookup::One(member) = set.lookup(name)
        && let Signatures::Set(signatures) = semantics.signature_of(member)
        && signatures.signatures().iter().any(|signature| {
            signature
                .parameters()
                .get(parameter_index)
                .is_some_and(|parameter| is_resource_color_type(&parameter.ty().display()))
        })
    {
        return true;
    }
    declared_parameter_accepts_resource_color(parsed, text, name_range, name, parameter_index)
}

fn is_resource_color_type(display: &str) -> bool {
    display.contains("ResourceColor")
        || ["Color", "Resource", "string"]
            .into_iter()
            .all(|name| display.contains(name))
}

fn declared_parameter_accepts_resource_color(
    parsed: &ParseOutput,
    text: &str,
    call_range: TextRange,
    name: &str,
    parameter_index: usize,
) -> bool {
    let Some(container) = enclosing_struct(&parsed.module.items, call_range.start()) else {
        return false;
    };
    let mut candidates = Vec::new();
    collect_named_functions(&container.members, name, &mut candidates);
    let [candidate] = candidates.as_slice() else {
        return false;
    };
    candidate
        .signature
        .as_ref()
        .and_then(|signature| signature.parameters.get(parameter_index))
        .and_then(|parameter| parameter.type_range)
        .is_some_and(|range| {
            text.get(usize::from(range.start())..usize::from(range.end()))
                .is_some_and(is_resource_color_type)
        })
}

fn enclosing_struct(
    items: &[crate::syntax::ast::Item],
    position: TextPosition,
) -> Option<&crate::syntax::ast::Item> {
    items.iter().find_map(|item| {
        if !item.range.contains(position) {
            return None;
        }
        enclosing_struct(&item.members, position)
            .or_else(|| (item.kind == crate::syntax::ast::ItemKind::Struct).then_some(item))
    })
}

fn collect_named_functions<'a>(
    items: &'a [crate::syntax::ast::Item],
    name: &str,
    out: &mut Vec<&'a crate::syntax::ast::Item>,
) {
    for item in items {
        if item.kind == crate::syntax::ast::ItemKind::Function && item.name.as_deref() == Some(name)
        {
            out.push(item);
        }
        collect_named_functions(&item.members, name, out);
    }
}

fn inside_rule_scope(hir: &ArkUiHir, range: TextRange) -> bool {
    hir.metadata.iter().any(|metadata| {
        metadata.kind == ComponentDeclKind::Struct && metadata.range.contains_range(range)
    }) || hir
        .builder_defs
        .iter()
        .filter(|def| def.decorator.name == "Builder")
        .any(|def| def.range.contains_range(range))
        || hir
            .styles_defs
            .iter()
            .any(|def| def.range.contains_range(range))
        || hir
            .extend_defs
            .iter()
            .any(|def| def.range.contains_range(range))
}

fn call_nodes(root: &GreenNode) -> Vec<(GreenNode, TextRange)> {
    let mut out = Vec::new();
    let mut stack = vec![(root.clone(), TextPosition::from(0))];
    while let Some((node, start)) = stack.pop() {
        let range = TextRange::new(start, start + node.text_len());
        if node.kind() == SyntaxKind::CallExpression {
            out.push((node.clone(), range));
        }
        let mut offset = start;
        let mut children = Vec::new();
        for child in node.children() {
            let child_range = TextRange::new(offset, offset + child.text_len());
            offset = child_range.end();
            children.push((child, child_range.start()));
        }
        for (child, child_start) in children.into_iter().rev() {
            if let GreenElement::Node(child) = child {
                stack.push((child, child_start));
            }
        }
    }
    out
}

fn member_name(member: &GreenNode, start: TextPosition) -> Option<(String, TextRange)> {
    children_with_ranges(member, start)
        .into_iter()
        .rev()
        .find_map(|(child, child_range)| match child {
            GreenElement::Token(token) if token.kind() == SyntaxKind::Token(TokenKind::Ident) => {
                Some((token.text().to_string(), child_range))
            }
            _ => None,
        })
}

fn string_literal(literal: &GreenNode, range: TextRange) -> Option<(String, TextRange)> {
    let tokens: Vec<_> = children_with_ranges(literal, range.start());
    let (token, token_range) = tokens
        .into_iter()
        .find_map(|(child, child_range)| match child {
            GreenElement::Token(token) if token.kind() == SyntaxKind::Token(TokenKind::String) => {
                Some((token, child_range))
            }
            _ => None,
        })?;
    if !matches!(
        token.text().as_bytes(),
        [b'\'', .., b'\''] | [b'"', .., b'"']
    ) {
        return None;
    }
    Some((unquote_string(token.text()).to_string(), token_range))
}

fn is_color_literal(value: &str) -> bool {
    let rest = value
        .strip_prefix('#')
        .or_else(|| value.strip_prefix("0x"))
        .or_else(|| value.strip_prefix("0X"));
    let Some(rest) = rest else {
        return false;
    };
    if value.starts_with('#') {
        matches!(rest.len(), 3 | 4 | 6 | 8) && rest.bytes().all(|byte| byte.is_ascii_hexdigit())
    } else {
        rest.bytes().all(|byte| byte.is_ascii_hexdigit())
    }
}

fn is_vp_literal(value: &str) -> bool {
    numeric_unit(value, "vp")
}

fn is_vp_or_px_literal(value: &str) -> bool {
    numeric_unit(value, "vp") || numeric_unit(value, "px")
}

fn numeric_unit(value: &str, unit: &str) -> bool {
    let Some(number) = value.strip_suffix(unit) else {
        return false;
    };
    let mut parts = number.split('.');
    let Some(integer) = parts.next() else {
        return false;
    };
    let fraction = parts.next();
    parts.next().is_none()
        && !integer.is_empty()
        && integer.bytes().all(|byte| byte.is_ascii_digit())
        && fraction.is_none_or(|fraction| {
            !fraction.is_empty() && fraction.bytes().all(|byte| byte.is_ascii_digit())
        })
}
