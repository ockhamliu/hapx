//! Omitted receivers in `@Extend` and `@Styles` attribute chains.

use super::{
    super::tokens::{matching_group_start, token_text},
    super::visible_declaration_at,
};
use crate::analysis::module_graph::LoadedModule;
use crate::analysis::sdk_surface::{SdkSurface, SignatureSurface};
use crate::analysis::semantics::Semantics;
use crate::syntax::tree::first_significant_token;
use crate::syntax::{GreenElement, GreenNode, SyntaxKind, Token, TokenKind};
use crate::text::{TextPosition, TextRange};
use std::sync::Arc;

const COMMON_ATTRIBUTE_BASE: &str = "CommonAttribute";

/// Resolve the implicit receiver named by `@Extend(Component)` or the generic
/// base shared by `@Styles`.
pub(crate) fn implicit_attribute_base(
    snapshot: &crate::analysis::snapshot::AnalysisSnapshot,
    surface: &SdkSurface<'_, '_>,
    file: &Arc<LoadedModule>,
    tokens: &[Token],
    callee_end: usize,
    allow_closed: bool,
) -> Option<String> {
    let callee = tokens.get(callee_end)?;
    let dot = callee_end.checked_sub(1)?;
    if callee.kind != TokenKind::Ident
        || !tokens
            .get(dot)
            .is_some_and(|token| matches!(token.kind, TokenKind::Dot | TokenKind::QuestionDot))
    {
        return None;
    }
    if !allow_closed && !file.open {
        return None;
    }
    let parsed = snapshot.parse_uri(&file.uri)?;
    let at = callee.range.start();
    if has_omitted_receiver(&parsed.output.green, callee.range) {
        let hir = snapshot.arkui_hir_of(&parsed, parsed.key.config);
        return hir
            .extend_defs
            .iter()
            .find(|definition| definition.range.contains(at))
            .and_then(|definition| definition.component.clone())
            .or_else(|| {
                hir.styles_defs
                    .iter()
                    .any(|definition| definition.range.contains(at))
                    .then_some(COMMON_ATTRIBUTE_BASE.to_owned())
            });
    }

    let close = dot.checked_sub(1)?;
    let open = matching_group_start(tokens, close)?;
    if tokens.get(open)?.kind != TokenKind::LParen || tokens.get(close)?.kind != TokenKind::RParen {
        return None;
    }
    let extension = open.checked_sub(1)?;
    if tokens.get(extension)?.kind != TokenKind::Ident {
        return None;
    }
    let receiver_end = open.checked_sub(3)?;
    let text = file.document.text();
    let extension_name = token_text(text, tokens[extension].range);
    let symbol = visible_declaration_at(
        &file.scope,
        tokens[extension].range.start(),
        extension_name,
        file.namespaces
            .namespace_at(tokens[extension].range.start()),
    )?;
    if !symbol
        .decorators
        .iter()
        .any(|name| matches!(name.as_str(), "Extend" | "AnimatableExtend" | "Styles"))
    {
        return None;
    }
    let hir = snapshot.arkui_hir_of(&parsed, parsed.key.config);
    let extended = hir
        .extend_defs
        .iter()
        .find(|definition| definition.name_range == symbol.name_range)
        .and_then(|definition| definition.component.clone());
    if let Some(base) = extended {
        return surface
            .transparent_extend_receiver(file, text, tokens, extension, receiver_end, 0)
            .then_some(base);
    }
    hir.styles_defs
        .iter()
        .any(|definition| definition.name_range == symbol.name_range)
        .then_some(COMMON_ATTRIBUTE_BASE.to_owned())
}

/// A leading-dot ArkUI chain has no receiver node before its first dot.
pub(crate) fn has_omitted_receiver(root: &GreenNode, range: TextRange) -> bool {
    let mut node = root.clone();
    let mut start = TextPosition::new(0);
    loop {
        let mut cursor = start;
        let child = node.children().into_iter().find(|child| {
            let end = cursor + child.text_len();
            if range.start() < end {
                true
            } else {
                cursor = end;
                false
            }
        });
        match child {
            Some(GreenElement::Node(child)) => {
                node = child;
                start = cursor;
            }
            Some(GreenElement::Token(_)) => {
                return first_significant_token(&node, start)
                    .is_some_and(|(token, _)| token.kind() == SyntaxKind::Token(TokenKind::Dot));
            }
            None => return false,
        }
    }
}

pub(super) fn implicit_attribute_context(
    semantics: &Semantics<'_, '_>,
    snapshot: &crate::analysis::snapshot::AnalysisSnapshot,
    file: &Arc<LoadedModule>,
    tokens: &[Token],
    callee_end: usize,
) -> Option<(Arc<LoadedModule>, SignatureSurface)> {
    let callee = tokens.get(callee_end)?;
    let text = file.document.text();
    let member_name = token_text(text, callee.range);
    let surface = semantics.surface();
    let base = implicit_attribute_base(snapshot, &surface, file, tokens, callee_end, false)?;
    let (declaration, signatures) =
        surface.implicit_attribute_signatures(file, &base, member_name)?;
    Some((declaration.module, signatures))
}
