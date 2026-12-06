//! Source-shape and expression facts for a contextual object-property value.
//!
//! These helpers stay separate from the object-key readers so the feature
//! module remains within the navigation-family structure limit.

use super::{
    super::{
        Navigation, ObjectLiteralContext,
        tokens::{enclosing_group, token_text},
    },
    CallContextualKeyMember, InferredCallContextualKeyMember,
    contextual_shape::contextual_key_value_span,
};
use crate::analysis::infer::expr_type_in_file_with_module_body;
use crate::analysis::module_graph::LoadedModule;
use crate::analysis::scope::lookup_symbol;
use crate::analysis::sdk_surface::SurfaceType;
use crate::analysis::semantics::Semantics;
use crate::syntax::{Token, TokenKind};
use std::sync::Arc;

impl Navigation<'_> {
    /// The type a value object literal writes for its own key when no call or
    /// written type proves a contextual member.
    pub(crate) fn inferred_object_literal_property(
        &self,
        file: &Arc<LoadedModule>,
        tokens: &[Token],
        index: usize,
        name: &str,
    ) -> Option<InferredCallContextualKeyMember> {
        if tokens.get(index)?.kind != TokenKind::String {
            return None;
        }
        let object = enclosing_group(tokens, index)?;
        if enclosing_group(tokens, object)
            .is_some_and(|parent| tokens[parent].kind == TokenKind::LParen)
        {
            return None;
        }
        let (_, context) = self.contextual_object_key_context(file, tokens, index, name)?;
        if !matches!(context, ObjectLiteralContext::Inferred)
            && self.contextual_member(file, name, context).is_some()
        {
            return None;
        }
        let semantics =
            Semantics::with_graph_and_cache(self.snapshot, &self.graph, self.sdk_modules.clone());
        self.inferred_call_contextual_key_member(&semantics, file, tokens, index, name)
    }

    pub(super) fn inferred_call_contextual_key_member(
        &self,
        semantics: &Semantics<'_, '_>,
        file: &Arc<LoadedModule>,
        tokens: &[Token],
        index: usize,
        name: &str,
    ) -> Option<InferredCallContextualKeyMember> {
        let file_id = self.snapshot.file_id_for_path(&file.path)?;
        let (value_start, value_end) = contextual_key_value_span(tokens, index)?;
        let text = file.document.text();
        let ty = contextual_expression_type(
            semantics,
            file,
            file_id,
            tokens,
            text,
            value_start,
            value_end,
        )?;
        Some(InferredCallContextualKeyMember {
            name: name.to_owned(),
            ty,
        })
    }
}

/// Deterministic scalar typing for a property value written in ArkUI DSL. The
/// UI declaration surface is not always lowered as an ordinary expression, but
/// these token shapes have one TypeScript type independent of that lowering.
fn direct_value_type(tokens: &[Token], start: usize, text: &str) -> Option<String> {
    let token = tokens.get(start)?;
    match token.kind {
        TokenKind::Number => Some("number".to_owned()),
        TokenKind::String | TokenKind::Template | TokenKind::TemplateHead => {
            Some("string".to_owned())
        }
        TokenKind::Minus | TokenKind::Plus
            if tokens
                .get(start + 1)
                .is_some_and(|next| next.kind == TokenKind::Number) =>
        {
            Some("number".to_owned())
        }
        TokenKind::Ident => match token_text(text, token.range) {
            "true" | "false" => Some("boolean".to_owned()),
            _ => None,
        },
        _ => None,
    }
}

fn is_builtin_resource_call(file: &LoadedModule, start: crate::text::TextPosition) -> bool {
    lookup_symbol(
        &file.scope,
        start,
        "$r",
        file.namespaces.namespace_at(start),
    )
    .is_none()
}

pub(super) fn shared_multiple_value_type(
    candidates: &[CallContextualKeyMember],
    tokens: &[Token],
    text: &str,
    key: usize,
) -> Option<String> {
    let first = candidates.first()?;
    if !candidates
        .iter()
        .all(|candidate| candidate.member.ty == first.member.ty)
    {
        return None;
    }
    let (start, end) = contextual_key_value_span(tokens, key)?;
    source_function_type(&first.member.ty, tokens, text, start, end)
}

/// Keep the source callable's parameter names while reading their types from
/// the one function type every contextual branch agrees on.
fn source_function_type(
    ty: &SurfaceType,
    tokens: &[Token],
    text: &str,
    start: usize,
    end: usize,
) -> Option<String> {
    let (parameters, ret) = match ty {
        SurfaceType::Function { parameters, ret } => (parameters.as_slice(), ret.as_ref()),
        SurfaceType::Union(members) => {
            let mut function = None;
            for member in members {
                if matches!(
                    member,
                    SurfaceType::Name { path, .. }
                        if path.as_slice() == ["undefined"]
                ) {
                    continue;
                }
                let SurfaceType::Function { parameters, ret } = member else {
                    return None;
                };
                if function.is_some() {
                    return None;
                }
                function = Some((parameters.as_slice(), ret.as_ref()));
            }
            function?
        }
        _ => return None,
    };
    if tokens.get(start)?.kind != TokenKind::LParen {
        return None;
    }
    let mut depth = 0usize;
    let mut close = None;
    for (index, token) in tokens.iter().enumerate().take(end + 1).skip(start) {
        match token.kind {
            TokenKind::LParen => depth += 1,
            TokenKind::RParen => {
                depth = depth.checked_sub(1)?;
                if depth == 0 {
                    close = Some(index);
                    break;
                }
            }
            _ => {}
        }
    }
    let close = close?;
    let mut names = Vec::new();
    let mut expect_name = true;
    let mut nested = 0usize;
    for token in tokens.iter().take(close).skip(start + 1) {
        match token.kind {
            TokenKind::LParen | TokenKind::LBracket | TokenKind::LBrace => nested += 1,
            TokenKind::RParen | TokenKind::RBracket | TokenKind::RBrace => {
                nested = nested.checked_sub(1)?
            }
            TokenKind::Comma if nested == 0 => expect_name = true,
            TokenKind::Ident if nested == 0 && expect_name => {
                names.push(token_text(text, token.range).to_owned());
                expect_name = false;
            }
            TokenKind::Colon if nested == 0 => {}
            _ => {}
        }
    }
    if names.len() != parameters.len()
        || parameters.iter().any(|parameter| {
            matches!(
                parameter,
                SurfaceType::Missing | SurfaceType::Opaque(_) | SurfaceType::Parameter(_)
            )
        })
    {
        return None;
    }
    Some(format!(
        "({}) => {}",
        names
            .into_iter()
            .zip(parameters)
            .map(|(name, parameter)| format!("{name}: {}", callable_parameter_type(parameter)))
            .collect::<Vec<_>>()
            .join(", "),
        ret.display()
    ))
}

fn callable_parameter_type(ty: &SurfaceType) -> String {
    let SurfaceType::Object(members) = ty else {
        return ty.display();
    };
    format!(
        "{{\n{}}}",
        members
            .iter()
            .map(|member| {
                format!(
                    "    {}{}: {};\n",
                    member.name,
                    if member.optional { "?" } else { "" },
                    member.ty.display()
                )
            })
            .collect::<Vec<_>>()
            .join("")
    )
}

fn effective_type(display: String) -> Option<String> {
    (!matches!(display.as_str(), "" | "undefined" | "unknown" | "error")).then_some(display)
}

/// The type of one object-property initializer. Full expression projection is
/// tried first. A top-level arithmetic expression is then folded from its
/// operands, which keeps UI-DSL coordinates out of body inference while still
/// resolving forms such as `CommonConstants.PADDING / 3`. Literal fallbacks
/// cover the scalar shapes the UI parser does not lower as ordinary bodies.
fn contextual_expression_type(
    semantics: &Semantics<'_, '_>,
    file: &Arc<LoadedModule>,
    file_id: crate::base_db::FileId,
    tokens: &[Token],
    text: &str,
    start: usize,
    end: usize,
) -> Option<String> {
    if start > end {
        return None;
    }
    if let Some((operator, left_end, right_start)) = top_level_arithmetic(tokens, start, end) {
        let left =
            contextual_expression_type(semantics, file, file_id, tokens, text, start, left_end);
        let right =
            contextual_expression_type(semantics, file, file_id, tokens, text, right_start, end);
        match operator {
            TokenKind::Star | TokenKind::Slash | TokenKind::Percent | TokenKind::Minus
                if right.as_deref() == Some("number") =>
            {
                return Some("number".to_owned());
            }
            TokenKind::Plus => {
                if left.as_deref() == Some("string") || right.as_deref() == Some("string") {
                    return Some("string".to_owned());
                }
                if left.as_deref() == Some("number") && right.as_deref() == Some("number") {
                    return Some("number".to_owned());
                }
            }
            _ => {}
        }
        return None;
    }
    if let Some(ty) = direct_value_type(tokens, start, text) {
        return Some(ty);
    }
    if tokens[start].kind == TokenKind::Ident
        && token_text(text, tokens[start].range) == "$r"
        && tokens
            .get(start + 1)
            .is_some_and(|next| next.kind == TokenKind::LParen)
        && is_builtin_resource_call(file, tokens[start].range.start())
    {
        return Some("Resource".to_owned());
    }
    let projected = semantics
        .surface()
        .project_expression(file, text, tokens, end)
        .and_then(|projected| effective_type(projected.ty.display()));
    if let Some(ty) = &projected
        && !ty.starts_with('{')
    {
        return Some(ty.clone());
    }
    if let Some(inferred) = expr_type_in_file_with_module_body(
        // The caller owns the snapshot for this request; this recursion reads
        // only already published body facts and provider I/O remains zero.
        semantics.snapshot,
        file_id,
        tokens[end].range.start(),
    )
    .filter(|inferred| !inferred.is_recovery)
    .and_then(|inferred| effective_type(inferred.display))
    {
        return Some(inferred);
    }
    projected
}

fn top_level_arithmetic(
    tokens: &[Token],
    start: usize,
    end: usize,
) -> Option<(TokenKind, usize, usize)> {
    let mut depth = 0usize;
    for (index, token) in tokens.iter().enumerate().take(end + 1).skip(start) {
        match token.kind {
            TokenKind::LParen | TokenKind::LBracket | TokenKind::LBrace => depth += 1,
            TokenKind::RParen | TokenKind::RBracket | TokenKind::RBrace if depth > 0 => {
                depth -= 1;
            }
            TokenKind::Star | TokenKind::Slash | TokenKind::Percent | TokenKind::Plus
                if depth == 0 && index > start =>
            {
                return Some((token.kind, index.checked_sub(1)?, index + 1));
            }
            TokenKind::Minus if depth == 0 && index > start => {
                return Some((token.kind, index.checked_sub(1)?, index + 1));
            }
            _ => {}
        }
    }
    None
}
