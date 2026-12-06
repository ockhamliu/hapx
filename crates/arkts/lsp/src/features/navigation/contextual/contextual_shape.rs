//! Pure source-shape readers for contextual object literal members.
//!
//! The navigation methods decide which written type or SDK signature owns a
//! literal. These helpers only classify token positions and project the
//! deterministic syntax surface around them.

use super::{CallContextualKeyMember, ParameterTypesRequest, SurfaceContext, UnionNarrowing};
use crate::features::navigation::type_annotation::declaration_type_region;

use crate::analysis::module_graph::LoadedModule;
use crate::analysis::sdk_surface::{
    SurfaceMemberShape, SurfaceSignature, SurfaceType, canonical_member_name,
};
use crate::analysis::semantics::Semantics;
use crate::analysis::ty::Verdict;
use crate::features::navigation::tokens::{
    GROUP_DEPTH, enclosing_group, identifier_chain, matching_group_end, token_text,
};
use crate::features::resolver::Identifier;
use crate::syntax::tree::children_with_ranges;
use crate::syntax::{GreenElement, GreenNode, ItemKind, SyntaxKind, Token, TokenKind};
use crate::text::{TextPosition, TextRange};
use std::sync::Arc;

mod literal;
mod member;
mod pattern;

pub(super) use self::literal::{
    SourceObjectMember, direct_literal_value_type, element_types, nested_literal_value_type,
    object_literal_members,
};
pub(super) use self::member::{SurfaceMemberChoice, definition_members, unique_surface_member};
use self::member::{definition_composite_has_unresolved_branch, sdk_optional_alias_argument};
pub(crate) use self::pattern::contextual_string_key_identifier;
pub(super) use self::pattern::{
    LiteralValueBoundary, contextual_string_key_range, declarator_annotation_start,
    initializer_eq_before, literal_group_of_string_key, literal_value_boundary,
    pattern_annotation_before,
};

pub(super) fn call_argument_index(
    root: &GreenNode,
    opener: TextRange,
    argument: TextRange,
) -> Option<usize> {
    let mut node = root.clone();
    let mut start = TextPosition::new(0);
    loop {
        let children = children_with_ranges(&node, start);
        if matches!(node.kind(), SyntaxKind::CallExpression | SyntaxKind::NewExpression)
            && let Some(open) = children.iter().position(|(child, range)| {
                *range == opener
                    && matches!(child, GreenElement::Token(token) if token.kind() == SyntaxKind::Token(TokenKind::LParen))
            })
        {
            // Direct children keep nested type-argument commas inside their
            // expression. A preceding spread has no proven fixed arity here.
            let mut position = 0;
            for (child, range) in &children[open + 1..] {
                match child {
                    GreenElement::Node(child) => {
                        if matches!(child.kind(), SyntaxKind::SpreadElement | SyntaxKind::Error) {
                            return None;
                        }
                        if range.contains_range(argument) {
                            return matches!(child.kind(), SyntaxKind::ObjectExpression | SyntaxKind::ArrayExpression)
                                .then_some(position);
                        }
                        position += 1;
                    }
                    GreenElement::Token(token)
                        if token.kind() == SyntaxKind::Token(TokenKind::RParen) => return None,
                    GreenElement::Token(_) => {}
                }
            }
            return None;
        }
        let (child, range) = children
            .into_iter()
            .find_map(|(child, range)| match child {
                GreenElement::Node(child) if range.contains_range(opener) => Some((child, range)),
                _ => None,
            })?;
        node = child;
        start = range.start();
    }
}

pub(super) fn direct_argument(
    tokens: &[Token],
    call_open: usize,
    expression_open: usize,
    expression_close: usize,
    call_close: usize,
) -> bool {
    expression_close < call_close
        && tokens
            .get(expression_open.wrapping_sub(1))
            .is_some_and(|token| {
                expression_open == call_open + 1 || matches!(token.kind, TokenKind::Comma)
            })
        && tokens
            .get(expression_close + 1)
            .is_some_and(|token| matches!(token.kind, TokenKind::Comma | TokenKind::RParen))
}

pub(super) fn direct_object_value(
    tokens: &[Token],
    object_open: usize,
    expression_open: usize,
    expression_close: usize,
    object_close: usize,
) -> bool {
    expression_close < object_close
        && tokens
            .get(expression_close + 1)
            .is_some_and(|token| matches!(token.kind, TokenKind::Comma | TokenKind::RBrace))
        && expression_open >= 2
        && tokens[expression_open - 1].kind == TokenKind::Colon
        && tokens
            .get(object_open + 1)
            .is_some_and(|_| expression_open > object_open)
}

pub(super) fn direct_array_element(
    tokens: &[Token],
    array_open: usize,
    expression_open: usize,
    expression_close: usize,
    array_close: usize,
) -> bool {
    expression_close < array_close
        && tokens
            .get(expression_open.wrapping_sub(1))
            .is_some_and(|token| {
                expression_open == array_open + 1 || token.kind == TokenKind::Comma
            })
        && tokens
            .get(expression_close + 1)
            .is_some_and(|token| matches!(token.kind, TokenKind::Comma | TokenKind::RBracket))
}

pub(super) fn argument_index(
    tokens: &[Token],
    parent_open: usize,
    expression_open: usize,
) -> usize {
    let mut depth = 0usize;
    let mut angle_depth = 0usize;
    let mut index = 0usize;
    for token in tokens.iter().take(expression_open).skip(parent_open + 1) {
        match token.kind {
            TokenKind::LParen | TokenKind::LBracket | TokenKind::LBrace => depth += 1,
            TokenKind::RParen | TokenKind::RBracket | TokenKind::RBrace => {
                depth = depth.saturating_sub(1);
            }
            TokenKind::Lt => angle_depth += 1,
            TokenKind::Gt => angle_depth = angle_depth.saturating_sub(1),
            TokenKind::GtGt => angle_depth = angle_depth.saturating_sub(2),
            TokenKind::GtGtGt => angle_depth = angle_depth.saturating_sub(3),
            TokenKind::Comma if depth == 0 && angle_depth == 0 => index += 1,
            _ => {}
        }
    }
    index
}

/// The `[start, end]` tokens of the direct initializer value after the object
/// key at `index`, including a statically-computed key and excluding shorthand
/// and method keys. Inference reads this expression to project the value the
/// literal actually wrote.
pub(super) fn contextual_key_value_span(tokens: &[Token], index: usize) -> Option<(usize, usize)> {
    let mut next = index.checked_add(1)?;
    if tokens.get(next)?.kind == TokenKind::RBracket {
        next += 1;
    }
    if tokens.get(next)?.kind != TokenKind::Colon {
        return None;
    }
    let start = next + 1;
    let first = tokens.get(start)?;
    if matches!(
        first.kind,
        TokenKind::Comma | TokenKind::RBrace | TokenKind::RParen | TokenKind::Eof
    ) {
        return None;
    }
    let mut depth = 0usize;
    for (index, token) in tokens.iter().enumerate().skip(start) {
        match token.kind {
            TokenKind::LParen | TokenKind::LBracket | TokenKind::LBrace => depth += 1,
            TokenKind::RParen | TokenKind::RBracket | TokenKind::RBrace if depth > 0 => {
                depth -= 1;
            }
            TokenKind::Comma | TokenKind::RBrace if depth == 0 => {
                return index.checked_sub(1).map(|end| (start, end));
            }
            _ => {}
        }
    }
    tokens.len().checked_sub(1).map(|end| (start, end))
}

pub(super) fn callee_is_constructed(tokens: &[Token], text: &str, callee_end: usize) -> bool {
    let Some((start, _)) = identifier_chain(tokens, callee_end) else {
        return false;
    };
    start
        .checked_sub(1)
        .is_some_and(|before| token_text(text, tokens[before].range) == "new")
}

/// Whether a competing union branch's `key` member can stand for the concrete
/// branch's declaration: same declaration position and a type that is not
/// provably unrelated.
///
/// A written alias such as `Callback<TextPickerResult>` is opaque to the
/// surface reader, so the relation can only prove a conflict, not equality.
/// Naming the key is what this check protects: a branch that narrows or widens
/// the concrete member still names it, while two unrelated types leave the
/// literal's key ambiguous.
fn union_branch_key_agrees(
    semantics: &Semantics<'_, '_>,
    target: &KeyTargetMember,
    member: &KeyTargetMember,
) -> bool {
    if member.module.path != target.module.path || member.name != target.name {
        return false;
    }
    if member.ty == target.ty {
        return true;
    }
    let relation = |source: &KeyTargetMember, destination: &KeyTargetMember| {
        semantics.surface_type_relation(
            &source.module,
            &source.ty,
            &destination.module,
            &destination.ty,
            destination.optional,
        )
    };
    // A branch may narrow or widen the concrete member and still name the
    // same key; only two provably unrelated types make the key's meaning
    // ambiguous.
    !(relation(target, member) == Some(Verdict::NotAssignable)
        && relation(member, target) == Some(Verdict::NotAssignable))
}

/// The first candidate when every unknown-fit overload declares `key` with the
/// same member type, so the literal's own unmodelled values cannot change what
/// the key names. A union parameter branch is expanded; repeated declarations
/// of that one member are the union spelling, not a disagreement.
///
/// An open shape (an unlisted-key allowance or an index signature) never
/// proves a key: it accepts the literal without declaring what the key means.
fn shared_unknown_key(
    semantics: &Semantics<'_, '_>,
    candidates: &[SurfaceContext],
    key: &str,
) -> Option<SurfaceContext> {
    let first = candidates.first()?.clone();
    if candidates[1..]
        .iter()
        .all(|candidate| union_contains(&candidate.ty, &first.ty))
    {
        // The concrete overload is one branch of every competing union, so its
        // key declaration is the only concrete meaning — but only while the
        // other branches name that key compatibly. A provably unrelated member
        // type makes the key ambiguous, so the whole group stays unresolved.
        //
        // A nested key (a literal inside a member literal) is resolved at the
        // next level; without a direct member to compare, this level keeps the
        // concrete overload that supplies the nested context.
        let Some(target) = key_target(semantics, &first, 0).and_then(|target| target.member(key))
        else {
            return Some(first);
        };
        for candidate in &candidates[1..] {
            for member in closed_key_members(semantics, candidate, key, 0)? {
                if !union_branch_key_agrees(semantics, &target, &member) {
                    return None;
                }
            }
        }
        return Some(first);
    }
    let target = closed_key_members(semantics, &first, key, 0)?
        .into_iter()
        .next()?;
    let agrees = |member: &KeyTargetMember| {
        member.module.path == target.module.path
            && member.name == target.name
            && member.ty == target.ty
    };
    for candidate in candidates {
        for member in closed_key_members(semantics, candidate, key, 0)? {
            if !agrees(&member) {
                return None;
            }
        }
    }
    Some(first)
}

/// Whether `ty` is `needle` or a union with `needle` as a branch.
fn union_contains(ty: &SurfaceType, needle: &SurfaceType) -> bool {
    match ty {
        SurfaceType::Union(elements) => elements
            .iter()
            .any(|element| union_contains(element, needle)),
        _ => ty == needle,
    }
}

/// Every object member `key` names in this closed context, expanding a union
/// into its branches. `None` when any branch is open or cannot name the key.
fn closed_key_members(
    semantics: &Semantics<'_, '_>,
    context: &SurfaceContext,
    key: &str,
    depth: usize,
) -> Option<Vec<KeyTargetMember>> {
    if depth >= GROUP_DEPTH {
        return None;
    }
    match &context.ty {
        SurfaceType::Union(elements) => {
            let mut members = Vec::new();
            for element in elements {
                let branch = SurfaceContext {
                    module: context.module.clone(),
                    ty: element.clone(),
                };
                let target = key_target(semantics, &branch, depth + 1)?;
                if target.allows_unlisted_keys || target.has_index_signature || !target.complete {
                    return None;
                }
                // A branch that provably lacks the key contributes no competing
                // declaration; the key can still only mean the branches that
                // declare it.
                if target.member(key).is_some() {
                    members.extend(closed_key_members(semantics, &branch, key, depth + 1)?);
                }
            }
            (!members.is_empty()).then_some(members)
        }
        _ => {
            let target = key_target(semantics, context, depth)?;
            if target.allows_unlisted_keys || target.has_index_signature {
                return None;
            }
            Some(vec![target.member(key)?])
        }
    }
}

pub(super) fn parameter_types(
    request: ParameterTypesRequest<'_, '_, '_>,
    out: &mut Vec<SurfaceContext>,
) {
    let ParameterTypesRequest {
        semantics,
        signatures,
        argument,
        component_call,
        module,
        source_module,
        members,
        key,
        union_narrowing,
    } = request;
    if !signatures.complete {
        return;
    }
    let component_call = component_call
        && signatures
            .signatures
            .iter()
            .all(signature_returns_component_attribute);
    // An ArkUI component can pair an empty-call signature with an options
    // signature. For that call shape, an overload with no slot at this argument
    // cannot have written the literal. Ordinary API overloads keep the
    // historical whole-group proof: an open structural competitor still leaves
    // the key unresolved.
    let arity_candidates = signatures
        .signatures
        .iter()
        .filter(|signature| {
            !component_call
                || signature.parameters.get(argument).is_some()
                || signature
                    .parameters
                    .last()
                    .is_some_and(|parameter| parameter.rest)
        })
        .collect::<Vec<_>>();
    let declared_signatures = arity_candidates
        .iter()
        .copied()
        .filter(|signature| !signature.has_body)
        .collect::<Vec<_>>();
    let signatures = if declared_signatures.is_empty() {
        arity_candidates
    } else {
        declared_signatures
    };
    let parameter_context = |signature: &SurfaceSignature| {
        let parameter = signature.parameters.get(argument).or_else(|| {
            signature
                .parameters
                .last()
                .filter(|parameter| parameter.rest)
        })?;
        let parameter_ty =
            sdk_optional_alias_argument(semantics, module, &parameter.ty).unwrap_or(&parameter.ty);
        (!matches!(
            parameter_ty,
            SurfaceType::Missing | SurfaceType::Opaque(_) | SurfaceType::Parameter(_)
        ))
        .then(|| SurfaceContext {
            module: module.clone(),
            ty: parameter_ty.clone(),
        })
    };
    let mut candidates = Vec::with_capacity(signatures.len());
    for signature in signatures {
        // A competing overload that does not state a modelled parameter can
        // still be selected. Publishing a sibling's context would guess the
        // call's declaration, so the whole group stays unresolved.
        let Some(candidate) = parameter_context(signature) else {
            return;
        };
        candidates.push(candidate);
    }
    if candidates.len() > 1 && candidates.windows(2).all(|pair| pair[0].ty == pair[1].ty) {
        out.push(candidates.remove(0));
        return;
    }
    if let [candidate] = candidates.as_slice() {
        out.push(match union_narrowing {
            UnionNarrowing::ByValue => {
                narrow_union_context(semantics, candidate, source_module, members)
            }
            UnionNarrowing::ShapeOnly => candidate.clone(),
        });
        return;
    }
    // Empty or incomplete key sets cannot distinguish overloads. In
    // particular, `None` means the literal contains a spread, computed key or
    // another shape this read cannot enumerate.
    let Some(members) = members.filter(|members| !members.is_empty()) else {
        return;
    };
    let fits = candidates
        .iter()
        .map(|candidate| surface_key_fit(semantics, candidate, source_module, members, 0))
        .collect::<Vec<_>>();
    let mut accounts = Vec::new();
    let mut unknowns = Vec::new();
    let mut value_rejections = Vec::new();
    let mut first_signature_is_accounts = false;
    let mut open_candidates = Vec::new();
    let mut unknown_shape = false;
    for (position, (candidate, fit)) in candidates.into_iter().zip(fits).enumerate() {
        if position == 0 && fit == SurfaceKeyFit::Accounts {
            first_signature_is_accounts = true;
        }
        match fit {
            SurfaceKeyFit::Accounts => {
                accounts.push(candidate);
            }
            SurfaceKeyFit::RejectsValue => {
                value_rejections.push(candidate);
            }
            SurfaceKeyFit::RejectsMissing | SurfaceKeyFit::RejectsKey => {}
            SurfaceKeyFit::OpenShape => open_candidates.push(candidate),
            SurfaceKeyFit::UnknownShape => unknown_shape = true,
            SurfaceKeyFit::UnknownValue => unknowns.push(candidate),
        }
    }
    if !open_candidates.is_empty() || unknown_shape {
        // An open sibling accepts the literal without naming the key, and an
        // incomplete sibling cannot prove the key absent; neither may be
        // narrowed away by another overload's key proof. A component's single
        // synthesized options shape is the exception only while no overload
        // proved the key: a proven declaration is the answer, and an open or
        // incomplete sibling must not displace it.
        if accounts.is_empty() || !component_call {
            let sole = open_candidates
                .first()
                .or_else(|| unknowns.first())
                .filter(|_| open_candidates.len() + unknowns.len() == 1);
            if let (true, Some(context)) = (component_call, sole) {
                out.push(context.clone());
            }
            return;
        }
    }
    if accounts.is_empty() && !unknowns.is_empty() {
        // An overload whose fit is unknown may still be the only overload that
        // can accept the literal: every sibling rejected the key, a required
        // member or this key's value. When several siblings stay unknown, only
        // a key the whole group declares identically is independent of the
        // value that could not be typed (`range: []`).
        let shared = shared_unknown_key(semantics, &unknowns, key);
        if let Some(context) = shared {
            out.push(context);
        }
        return;
    }
    let selected = accounts.first();
    let Some(first) = selected else {
        // Every overload rejected the declared shape by a proof this layer
        // completed. The literal's own fully typed members remain the honest
        // fallback; a single unmodelled member keeps the group unresolved.
        let source_shape = if members
            .iter()
            .all(|member| !member.checked || member.ty.is_some())
        {
            members
                .iter()
                .filter_map(|member| {
                    Some(SurfaceMemberShape {
                        name: member.name.clone(),
                        ty: member.ty.clone()?,
                        optional: false,
                        method: false,
                    })
                })
                .collect::<Vec<_>>()
        } else {
            Vec::new()
        };
        if !source_shape.is_empty() {
            out.push(SurfaceContext {
                module: source_module.clone(),
                ty: SurfaceType::Object(source_shape),
            });
        }
        return;
    };
    if accounts.len() == 1
        && !value_rejections.is_empty()
        && first_signature_is_accounts
        && value_rejections
            .iter()
            .any(|context| key_value_rejects(semantics, context, source_module, members, key))
        && let Some(member) = key_target(semantics, first, 0).and_then(|target| target.member(key))
    {
        // When the first overload applies but a later one rejects this key's
        // value type, the source property remains the narrowest honest answer.
        // A rejection elsewhere in the object does not displace the first
        // applicable declaration for this key.
        out.push(SurfaceContext {
            module: member.module.clone(),
            ty: SurfaceType::Object(vec![SurfaceMemberShape {
                name: member.name.clone(),
                ty: member.ty.clone(),
                optional: member.optional,
                method: false,
            }]),
        });
        return;
    }
    out.push(match union_narrowing {
        UnionNarrowing::ByValue => {
            narrow_union_context(semantics, first, source_module, Some(members))
        }
        UnionNarrowing::ShapeOnly => first.clone(),
    });
}

/// Keep the one union branch whose object shape accepts every written member.
/// A branch without the key or with an incompatible value cannot describe the
/// literal, even when another branch already proved the call overload.
fn narrow_union_context(
    semantics: &Semantics<'_, '_>,
    context: &SurfaceContext,
    source_module: &Arc<LoadedModule>,
    source: Option<&[SourceObjectMember]>,
) -> SurfaceContext {
    let Some(source) = source.filter(|source| !source.is_empty()) else {
        return context.clone();
    };
    let SurfaceType::Union(elements) = &context.ty else {
        return context.clone();
    };
    if definition_composite_has_unresolved_branch(semantics, context, 0) {
        return context.clone();
    }
    let mut accounts = elements.iter().filter(|element| {
        surface_key_fit(
            semantics,
            &SurfaceContext {
                module: context.module.clone(),
                ty: (*element).clone(),
            },
            source_module,
            source,
            0,
        ) == SurfaceKeyFit::Accounts
    });
    let Some(selected) = accounts.next() else {
        return context.clone();
    };
    if accounts.next().is_some() {
        return context.clone();
    }
    SurfaceContext {
        module: context.module.clone(),
        ty: selected.clone(),
    }
}

fn signature_returns_component_attribute(signature: &SurfaceSignature) -> bool {
    let Some((_, return_type)) = signature.label.rsplit_once("):") else {
        return false;
    };
    let name = return_type
        .trim()
        .split(['<', '[', '|'])
        .next()
        .unwrap_or_default()
        .rsplit('.')
        .next()
        .unwrap_or_default();
    name.ends_with("Attribute")
}

fn key_value_rejects(
    semantics: &Semantics<'_, '_>,
    context: &SurfaceContext,
    source_module: &Arc<LoadedModule>,
    source: &[SourceObjectMember],
    key: &str,
) -> bool {
    let Some(source) = source
        .iter()
        .find(|member| member.checked && member.name == key)
        .and_then(|member| member.ty.as_ref())
    else {
        return false;
    };
    let Some(target) = key_target(semantics, context, 0).and_then(|target| target.member(key))
    else {
        return false;
    };
    semantics.surface_type_relation(
        source_module,
        source,
        &target.module,
        &target.ty,
        target.optional,
    ) == Some(Verdict::NotAssignable)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum SurfaceKeyFit {
    Accounts,
    RejectsMissing,
    RejectsKey,
    RejectsValue,
    /// The context accepts keys it never declares (an empty structural type,
    /// `Object`, or an index signature), so it cannot name this key.
    OpenShape,
    /// Every key is declared, but a value cannot be typed yet (`range: []`).
    UnknownValue,
    /// The context itself is incomplete, so absence of the key proves nothing.
    UnknownShape,
}

fn surface_key_fit(
    semantics: &Semantics<'_, '_>,
    context: &SurfaceContext,
    source_module: &Arc<LoadedModule>,
    members: &[SourceObjectMember],
    depth: usize,
) -> SurfaceKeyFit {
    if depth >= GROUP_DEPTH {
        return SurfaceKeyFit::UnknownShape;
    }
    match &context.ty {
        SurfaceType::Name { .. } | SurfaceType::Object(_) | SurfaceType::Intersection(_) => {
            let Some(target) = key_target(semantics, context, depth) else {
                return SurfaceKeyFit::UnknownShape;
            };
            target.fit(semantics, source_module, members)
        }
        SurfaceType::Union(elements) => {
            let fits = elements
                .iter()
                .map(|element| {
                    surface_key_fit(
                        semantics,
                        &SurfaceContext {
                            module: context.module.clone(),
                            ty: element.clone(),
                        },
                        source_module,
                        members,
                        depth + 1,
                    )
                })
                .collect::<Vec<_>>();
            if fits.contains(&SurfaceKeyFit::OpenShape) {
                SurfaceKeyFit::OpenShape
            } else if fits.contains(&SurfaceKeyFit::UnknownShape) {
                SurfaceKeyFit::UnknownShape
            } else if fits.contains(&SurfaceKeyFit::Accounts) {
                SurfaceKeyFit::Accounts
            } else if fits.contains(&SurfaceKeyFit::UnknownValue) {
                SurfaceKeyFit::UnknownValue
            } else if fits.iter().all(|fit| {
                matches!(
                    fit,
                    SurfaceKeyFit::RejectsMissing
                        | SurfaceKeyFit::RejectsKey
                        | SurfaceKeyFit::RejectsValue
                )
            }) {
                if fits.iter().all(|fit| *fit == SurfaceKeyFit::RejectsValue) {
                    SurfaceKeyFit::RejectsValue
                } else {
                    SurfaceKeyFit::RejectsKey
                }
            } else {
                SurfaceKeyFit::UnknownShape
            }
        }
        _ => SurfaceKeyFit::UnknownShape,
    }
}

#[derive(Clone)]
struct KeyTargetMember {
    name: String,
    ty: SurfaceType,
    optional: bool,
    module: Arc<LoadedModule>,
}

struct KeyTarget {
    members: Vec<KeyTargetMember>,
    allows_unlisted_keys: bool,
    has_index_signature: bool,
    complete: bool,
}

impl KeyTarget {
    fn member(&self, name: &str) -> Option<KeyTargetMember> {
        self.members
            .iter()
            .find(|member| member.name == name)
            .cloned()
    }

    fn fit(
        &self,
        semantics: &Semantics<'_, '_>,
        source_module: &Arc<LoadedModule>,
        source: &[SourceObjectMember],
    ) -> SurfaceKeyFit {
        if self.allows_unlisted_keys || self.has_index_signature {
            // The literal is accepted without the key being declared; another
            // overload's key proof cannot borrow this shape's openness.
            return SurfaceKeyFit::OpenShape;
        }
        if self.members.iter().any(|target| {
            !target.optional && !source.iter().any(|member| member.name == target.name)
        }) {
            return SurfaceKeyFit::RejectsMissing;
        }
        let mut saw_unknown = false;
        for source_member in source {
            let targets = self
                .members
                .iter()
                .filter(|target| target.name == source_member.name)
                .collect::<Vec<_>>();
            if targets.is_empty() {
                if self.complete && !self.members.is_empty() {
                    return SurfaceKeyFit::RejectsKey;
                }
                return SurfaceKeyFit::UnknownShape;
            }
            if !source_member.checked {
                continue;
            }
            let Some(source_ty) = &source_member.ty else {
                saw_unknown = true;
                continue;
            };
            for target in targets {
                let Some(verdict) = semantics.surface_type_relation(
                    source_module,
                    source_ty,
                    &target.module,
                    &target.ty,
                    target.optional,
                ) else {
                    saw_unknown = true;
                    continue;
                };
                match verdict {
                    Verdict::Assignable => {}
                    Verdict::NotAssignable => return SurfaceKeyFit::RejectsValue,
                    Verdict::Unknown => saw_unknown = true,
                }
            }
        }
        if saw_unknown {
            SurfaceKeyFit::UnknownValue
        } else {
            SurfaceKeyFit::Accounts
        }
    }
}

fn key_target(
    semantics: &Semantics<'_, '_>,
    context: &SurfaceContext,
    depth: usize,
) -> Option<KeyTarget> {
    if depth >= GROUP_DEPTH {
        return None;
    }
    match &context.ty {
        SurfaceType::Name { .. } => {
            let surface = semantics
                .surface()
                .members_of_surface_type(&context.module, &context.ty)?;
            Some(KeyTarget {
                members: surface
                    .members
                    .iter()
                    .map(|member| KeyTargetMember {
                        name: member.name.clone(),
                        ty: member.ty.clone(),
                        optional: member.optional || surface.allows_unlisted_keys,
                        module: member.declaration.module.clone(),
                    })
                    .collect(),
                allows_unlisted_keys: surface.allows_unlisted_keys,
                has_index_signature: surface.has_index_signature,
                complete: surface.complete,
            })
        }
        SurfaceType::Object(members) => Some(KeyTarget {
            members: members
                .iter()
                .map(|member| KeyTargetMember {
                    name: member.name.clone(),
                    ty: member.ty.clone(),
                    optional: member.optional,
                    module: context.module.clone(),
                })
                .collect(),
            allows_unlisted_keys: false,
            has_index_signature: false,
            complete: true,
        }),
        SurfaceType::Intersection(elements) => {
            let mut target = KeyTarget {
                members: Vec::new(),
                allows_unlisted_keys: false,
                has_index_signature: false,
                complete: true,
            };
            for element in elements {
                let folded = key_target(
                    semantics,
                    &SurfaceContext {
                        module: context.module.clone(),
                        ty: element.clone(),
                    },
                    depth + 1,
                )?;
                target.members.extend(folded.members);
                target.allows_unlisted_keys |= folded.allows_unlisted_keys;
                target.has_index_signature |= folded.has_index_signature;
                target.complete &= folded.complete;
            }
            Some(target)
        }
        _ => None,
    }
}
