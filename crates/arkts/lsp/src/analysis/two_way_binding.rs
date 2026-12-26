//! The two-way-binding **member check** for `$$this.field`.
//!
//! The ArkUI `$$` operator spells its receiver as one identifier token,
//! `$$this`. It names the enclosing component instance — the same receiver
//! `this` names — so the member it reads is the one the shared component
//! member model (the declaration-driven surface behind completion, hover and
//! navigation) already answers. This module adds the one *diagnostic* that
//! model can make from the same facts:
//!
//! ```text
//! Toggle({ isOn: $$this.missing })
//!                       ^^^^^^^  TS 2339: Property 'missing' does not exist on type 'Index'.
//! ```
//!
//! The report reuses TS 2339 ([`DiagnosticCode::TypePropertyDoesNotExist`]) and
//! its anchor: the member's own name token. The message names the enclosing
//! component struct, the type shown for `this` in a struct instance.
//!
//! # Why this rule is confined to `$$this`
//!
//! The general member-existence rule
//! ([`crate::analysis::ty::diagnostics::members`]) is deliberately
//! fail-closed for **named** receivers: a class/interface/struct member set is
//! not a closed literal shape, so `this.missing` stays silent there. This
//! module does not widen that rule. It only asks the question for the
//! two-way-binding receiver, whose member surface is the *component instance*
//! surface the model builds from the enclosing struct and the SDK component
//! base — a declared set that is complete for the members it models (the
//! implicit `Object` prototype is not part of that declared set).
//!
//! Every gate fails closed, so an incomplete or syntactic-recovery file never
//! receives a diagnostic the model cannot prove:
//!
//! * the file must have parsed without syntax errors, because a recovered
//!   member access is no proof of intent;
//! * only an unambiguous `$$this . member` read is considered — the token
//!   must not itself be a member name (`a.$$this.x`), and an optional access
//!   (`$$this?.x`) is not a two-way binding;
//! * the receiver must project through the component member model
//!   ([`crate::analysis::sdk_surface::SdkSurface::project_expression`]),
//!   which is gated on an enclosing `@Component`-family struct and on a
//!   resolved SDK component base; without that the rule is silent;
//! * the member surface must be **complete**, must not have an index
//!   signature, and must not allow unlisted keys (`Object`'s partial
//!   prototype surface). Any degradation, bound or unresolved base is
//!   silence, never a guessed absence. Names supplied by the implicit
//!   `Object` prototype are never proved absent either: the surface lists
//!   declared members only, so `$$this.toString` and friends are silence.
//!
//! # What this rule does not check
//!
//! A member that exists but is a method, or is not a state variable the
//! `$$` operator may bind, is a different `$$`-specific constraint the target
//! compiler enforces and this model does not yet read. The implicit `Object`
//! prototype members are not part of the declared component surface, so they
//! are not checked in either direction. Type-assignability of the bound member
//! to the receiving parameter is the type stage's question; this rule does not
//! invent a second relation for it.
//!
//! Depends on: [`crate::syntax`], [`crate::analysis::semantics`] and the
//! declaration-driven SDK surface. No provider IO, no private cache, and the
//! rule reaches no new files — the surface only reads the module the check
//! pipeline already loaded.

use crate::analysis::diagnostics::{Diagnostic, DiagnosticCode, Severity};
use crate::analysis::sdk_surface::ExpressionType;
use crate::analysis::semantics::Semantics;
use crate::analysis::snapshot::AnalysisSnapshot;
use crate::base_db::FileId;
use crate::syntax::ast::{Item, ItemKind};
use crate::syntax::{ParseOutput, Token, TokenKind};
use crate::text::TextPosition;

/// The member name token a `$$this . member` read spells at `index`, when the
/// tokens at `index` are exactly that read's receiver.
///
/// The caller has already checked `tokens[index]` is the `$$this` identifier.
/// `None` for a token that is itself another expression's member name, for a
/// spelling without the direct `.member` access, and for a recovered stream
/// with no identifier after the dot.
fn member_after(tokens: &[Token], index: usize) -> Option<usize> {
    if index.checked_sub(1).is_some_and(|before| {
        matches!(tokens[before].kind, TokenKind::Dot | TokenKind::QuestionDot)
    }) {
        return None;
    }
    let dot = tokens.get(index + 1)?;
    if dot.kind != TokenKind::Dot {
        return None;
    }
    let member = tokens.get(index + 2)?;
    (member.kind == TokenKind::Ident).then_some(index + 2)
}

/// The property names the standard `Object` interface gives every apparent
/// object type.
///
/// The component-instance surface is built from **declared** members only, so
/// these implicit prototype members are not entries in it. Their absence is
/// therefore unmodelled rather than proved; keep this to the `Object` interface
/// instead of one hand-picked method.
const OBJECT_APPARENT_MEMBERS: &[&str] = &[
    "constructor",
    "hasOwnProperty",
    "isPrototypeOf",
    "propertyIsEnumerable",
    "toLocaleString",
    "toString",
    "valueOf",
];

/// Whether `member` is supplied by the implicit `Object` prototype rather than
/// by a declaration the component-instance surface models.
fn is_object_apparent_member(member: &str) -> bool {
    OBJECT_APPARENT_MEMBERS.contains(&member)
}

/// Whether `projection` is a **complete** component instance surface that does
/// not carry `member`, so the member's absence is proved rather than unknown.
///
/// This is the one predicate the TS 2339 report and hover's refusal share, so
/// a member hover cannot answer a same-named declaration for a read the check
/// proves absent. Every axis is fail-closed: an incomplete projection, an
/// incomplete member surface, an index signature or an open (`Object`-like)
/// surface all answer `false`; so does a name supplied by the implicit
/// `Object` prototype ([`is_object_apparent_member`]), which the declared
/// surface cannot list.
pub(crate) fn proves_member_absent(projection: &ExpressionType, member: &str) -> bool {
    !is_object_apparent_member(member)
        && projection.complete
        && projection.members.complete
        && !projection.members.has_index_signature
        && !projection.members.allows_unlisted_keys
        && projection.members.member(member).is_none()
}

/// The name token of the innermost component struct whose span contains `at`.
///
/// The walk descends into members so a component nested in another item still
/// counts, and the innermost match wins: that is the instance `$$this` names.
/// `None` when the offset lies outside every `@Component`-family struct or the
/// struct has no name.
fn enclosing_component_struct_name(items: &[Item], at: TextPosition) -> Option<&str> {
    let mut found = None;
    for item in items {
        if !item.range.contains(at) {
            continue;
        }
        if item.kind == ItemKind::Struct
            && item.decorators.iter().any(|decorator| {
                crate::analysis::arkui::COMPONENT_STRUCT_DECORATORS
                    .contains(&decorator.name.as_str())
            })
        {
            found = item.name.as_deref();
        }
        if let Some(inner) = enclosing_component_struct_name(&item.members, at) {
            found = Some(inner);
        }
    }
    found
}

/// Run the two-way-binding member check over one parsed ArkTS document.
///
/// `parsed`, `text` and `tokens` must come from one parse/lex of the file,
/// and `semantics` must be the request's one shared semantic session. The
/// answer is empty for a file that failed to parse.
pub fn diagnostics(
    snapshot: &AnalysisSnapshot,
    file_id: FileId,
    parsed: &ParseOutput,
    text: &str,
    semantics: &Semantics<'_, '_>,
    tokens: &[Token],
) -> Vec<Diagnostic> {
    if !parsed.errors.is_empty() {
        return Vec::new();
    }
    let Some(path) = snapshot.path(file_id) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for (index, token) in tokens.iter().enumerate() {
        if token.kind != TokenKind::Ident {
            continue;
        }
        let Some(receiver) =
            text.get(usize::from(token.range.start())..usize::from(token.range.end()))
        else {
            continue;
        };
        if !crate::analysis::arkui::is_two_way_this(receiver) {
            continue;
        }
        let Some(member_index) = member_after(tokens, index) else {
            continue;
        };
        // Only an actual `$$this` read pays for the module load and the
        // declaration-driven surface walk.
        let Some(module) = semantics.graph().load(&path) else {
            continue;
        };
        let member_token = &tokens[member_index];
        let Some(member) = text
            .get(usize::from(member_token.range.start())..usize::from(member_token.range.end()))
        else {
            continue;
        };
        let Some(projection) = semantics
            .surface()
            .project_expression(&module, text, tokens, index)
        else {
            continue;
        };
        if !proves_member_absent(&projection, member) {
            continue;
        }
        let Some(name) = enclosing_component_struct_name(
            &parsed.module.items,
            TextPosition::from(u32::from(token.range.start())),
        ) else {
            continue;
        };
        out.push(Diagnostic::new(
            DiagnosticCode::TypePropertyDoesNotExist,
            Severity::Error,
            member_token.range,
            format!("Property '{member}' does not exist on type '{name}'."),
        ));
    }
    out
}
