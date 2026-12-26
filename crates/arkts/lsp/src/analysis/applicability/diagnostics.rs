//! Use-site API-applicability diagnostics.
//!
//! One walker produces the report for the **shared** check pipeline
//! ([`crate::analysis::check::diagnostics`]), which both the LSP adapter and
//! `hapx check` consume, so there is no LSP-only rule. It reports at real use
//! positions:
//!
//! * a member access on an SDK-typed receiver (`hilog.info`, `Text('x').id`);
//! * an identifier that resolves to an SDK declaration (an ambient name or an
//!   import binding), including a call callee;
//! * the imported binding of an import declaration;
//! * the published name of a re-export.
//!
//! The anchor is the identifier the developer must change (the member name,
//! the imported alias, the export token), never the whole statement. A verdict
//! that needs protection facts reads them from the real use position through
//! [`super::protection_facts_at`].
//!
//! # Rule and severity policy
//!
//! | code | rule | severity |
//! | --- | --- | --- |
//! | 8001 | compile boundary excluded | error |
//! | 8002 | since above `compatibleSdkVersion` | the project's `apiCompatibilityCheck` (`warn` → warning, `error` → error) |
//! | 8003 | no selected device supports it / only some do | error when none, warning when partial |
//! | 8004 | atomic service outside its API set / runtime start above compatible | error when unusable, warning when a runtime risk |
//!
//! A declaration whose own facts are **unknown** produces no diagnostic: the
//! rule never turns a missing annotation into a definite error. A conditional
//! answer whose only reason is a target behaviour baseline
//! ([`crate::analysis::sdk_surface::TargetBehavior::Before`]) is not a
//! diagnostic either — `targetSdkVersion` is not an availability gate.
//!
//! # Duplicate requests
//!
//! The walker is pure over the snapshot and `finalize` deduplicates and sorts
//! the pipeline's output; two requests over one snapshot answer the same list.
//! The LSP result id moves with the project configuration and SDK identity, so
//! a product/device/SDK switch withdraws the previous report instead of
//! re-serving it.

use hapx_project::config::SelectionRequest;
use std::collections::{BTreeSet, HashMap, HashSet};
use std::sync::Arc;

use crate::analysis::applicability::{ApplicabilitySession, CandidateVerdict, protection_facts_at};
use crate::analysis::body::{BodyMap, DefWithBody, Expr, ExprId, Pat, TypeRef, child_exprs};
use crate::analysis::deprecation;
use crate::analysis::diagnostics::{Diagnostic, DiagnosticCode, Severity};
use crate::analysis::item_tree::ExportSource;
use crate::analysis::module_graph::LoadedModule;
use crate::analysis::namespace::NamespaceIndex;
use crate::analysis::permissions;
use crate::analysis::scope::{Scope, lookup_symbol};
use crate::analysis::sdk_surface::{
    ApiVersion, ApplicabilityVerdict, AtomicServiceEligibility, CompatibilityRisk, CompileBoundary,
    DeclAnnotations, DeclarationApplicability, DeviceAggregate, DeviceSupport, MemberSurface,
    ProtectionFacts, SurfaceDecl, SurfaceMember, SurfaceType, Unsupported,
};
use crate::analysis::semantics::Semantics;
use crate::analysis::snapshot::AnalysisSnapshot;
use crate::analysis::symbol::{Namespace, SymbolKind};
use crate::analysis::syntax_role::{SyntaxRole, role_at};
use crate::base_db::FileId;
use crate::syntax::ParseOutput;
use crate::syntax::lexer::{Token, TokenKind};
use crate::text::TextRange;

pub(crate) struct SharedFacts<'a, 't> {
    pub semantics: Semantics<'a, 'a>,
    pub tokens: &'t [Token],
    pub namespaces: &'t NamespaceIndex,
}

/// Every applicability diagnostic for `file_id`.
pub fn diagnostics(
    snapshot: &AnalysisSnapshot,
    file_id: FileId,
    parsed: &ParseOutput,
    text: &str,
    body_map: &BodyMap,
) -> Vec<Diagnostic> {
    diagnostics_with_selection(
        snapshot,
        file_id,
        parsed,
        text,
        body_map,
        &crate::analysis::scope::bind_parsed(parsed),
        &SelectionRequest::default(),
    )
}

/// [`diagnostics`] under an explicit engineering selection.
pub fn diagnostics_with_selection(
    snapshot: &AnalysisSnapshot,
    file_id: FileId,
    parsed: &ParseOutput,
    text: &str,
    body_map: &BodyMap,
    scope: &Scope,
    selection: &SelectionRequest,
) -> Vec<Diagnostic> {
    diagnostics_with_selection_and_struct_bodies(
        snapshot,
        file_id,
        parsed,
        (body_map, None),
        scope,
        selection,
        SharedFacts {
            semantics: Semantics::new(snapshot),
            tokens: &crate::syntax::lexer::lex(text).tokens,
            namespaces: &NamespaceIndex::build(&parsed.green),
        },
    )
}

/// [`diagnostics_with_selection`] with the scoped body map that owns struct
/// member bodies.
///
/// The shared type-stage map deliberately has no component-member bodies, but
/// SDK use-site rules must see them. The full check pipeline already lowers
/// that map for the checker and passes the same value here rather than paying
/// for a second lowering.
pub(crate) fn diagnostics_with_selection_and_struct_bodies<'a>(
    snapshot: &'a AnalysisSnapshot,
    file_id: FileId,
    parsed: &ParseOutput,
    bodies: (&BodyMap, Option<&BodyMap>),
    scope: &Scope,
    selection: &SelectionRequest,
    facts: SharedFacts<'a, '_>,
) -> Vec<Diagnostic> {
    let text = parsed.green.text();
    let text = text.as_str();
    let SharedFacts {
        semantics,
        tokens,
        namespaces,
    } = facts;
    let (body_map, struct_bodies) = bodies;
    let Some(path) = snapshot.path(file_id) else {
        return Vec::new();
    };
    if snapshot.sdk.owns_declaration_file(&path) {
        return Vec::new();
    }
    let Some(session) = ApplicabilitySession::new(snapshot, semantics, &path, selection) else {
        // Detached file, no product facts, or a context that cannot decide:
        // silence, never a definite error from missing facts.
        return Vec::new();
    };
    let Some(module) = session.semantics().graph().load(&path) else {
        return Vec::new();
    };
    let import_names = module
        .tree
        .imports
        .iter()
        .map(|binding| binding.binding.as_str())
        .collect::<BTreeSet<_>>();
    let delimiters = delimiter_pairs(tokens);
    let parameter_types = annotated_parameter_types(tokens, text);
    let mut diagnostics: Vec<Diagnostic> = Vec::new();
    let mut budget = 0usize;
    // The package grant set is immutable for this project generation. Read it
    // once per file request instead of rebuilding and cloning it at every SDK
    // call encountered by the walker.
    let granted_permissions = session.context().product.as_deref().and_then(|product| {
        session
            .snapshot()
            .project
            .entry_request_permissions_for_product(product)
    });
    let inputs = WalkInputs {
        session: &session,
        module: &module,
        text,
        tokens,
        parsed,
        body_map,
        scope,
        namespaces,
        import_names: &import_names,
        delimiters: &delimiters,
        parameter_types: &parameter_types,
        granted_permissions: granted_permissions.as_ref(),
        compile: session.context().compile,
    };
    let mut sdk_checks = SdkCallChecks::default();
    for (index, def) in body_map.defs().iter().enumerate() {
        walk_body(
            inputs,
            def,
            body_map,
            index,
            &mut diagnostics,
            &mut budget,
            &mut sdk_checks,
        );
    }
    if let Some(module_body) = body_map.module_def() {
        walk_body(
            inputs,
            module_body,
            body_map,
            body_map.def_count() - 1,
            &mut diagnostics,
            &mut budget,
            &mut sdk_checks,
        );
    }
    for (index, def) in struct_bodies
        .into_iter()
        .flat_map(BodyMap::defs)
        .enumerate()
    {
        walk_body(
            inputs,
            def,
            body_map,
            index,
            &mut diagnostics,
            &mut budget,
            &mut sdk_checks,
        );
    }
    diagnostics.extend(sdk_call_chain_diagnostics(
        &session,
        &inputs,
        &sdk_checks.permission_ranges,
        &sdk_checks.deprecated_ranges,
    ));
    diagnostics.extend(namespace_chain_diagnostics(&session, &inputs));
    diagnostics.extend(promise_callback_diagnostics(&session, &inputs));
    diagnostics.extend(typed_callback_diagnostics(&session, &inputs));
    import_bindings(&session, &module, text, &mut diagnostics);
    re_exports(&session, &module, text, &mut diagnostics);
    diagnostics.sort_by(|left, right| {
        left.range
            .start()
            .cmp(&right.range.start())
            .then_with(|| left.range.end().cmp(&right.range.end()))
            .then_with(|| left.code.number().cmp(&right.code.number()))
            .then_with(|| left.message.cmp(&right.message))
    });
    diagnostics.dedup_by(|left, right| {
        left.range == right.range && left.code == right.code && left.message == right.message
    });
    diagnostics
}

/// Permission and deprecation calls in recovered nested callbacks and
/// call-return chains.
///
/// The expression HIR omits some ArkUI trailing builder bodies, and a callback
/// can contain `pv.getFactory().getData(…)`. The token walk resolves the final
/// member through the same shared expression projection as the normal walk, so
/// these recovered shapes still answer from the SDK declaration instead of a
/// name heuristic.
fn sdk_call_chain_diagnostics(
    session: &ApplicabilitySession<'_, '_>,
    inputs: &WalkInputs<'_, '_, '_>,
    permission_checked_ranges: &HashSet<TextRange>,
    deprecated_checked_ranges: &HashSet<TextRange>,
) -> Vec<Diagnostic> {
    if inputs.granted_permissions.is_none() && inputs.compile.is_none() {
        return Vec::new();
    }
    let mut diagnostics: Vec<Diagnostic> = Vec::new();
    for (use_index, token) in inputs.tokens.iter().enumerate() {
        if token.kind != TokenKind::Ident {
            continue;
        }
        if permission_checked_ranges.contains(&token.range)
            && deprecated_checked_ranges.contains(&token.range)
        {
            continue;
        }
        let is_member = use_index >= 2
            && matches!(
                inputs.tokens[use_index - 1].kind,
                TokenKind::Dot | TokenKind::QuestionDot
            );
        if !is_member {
            if let Some(compile) = inputs.compile
                && !deprecated_checked_ranges.contains(&token.range)
                && !next_token(inputs.tokens, use_index + 1)
                    .is_some_and(|index| inputs.tokens[index].kind == TokenKind::LParen)
                && !is_import_export_clause_at(inputs, token.range.start())
                && inputs.namespaces.namespace_at(token.range.start()) == Namespace::Value
                && role_at(&inputs.parsed.green, inputs.namespaces, token.range)
                    == SyntaxRole::Reference
                && is_import_binding_at(inputs, use_index)
                && let Some(name) = inputs.text.get(range_usize(token.range))
            {
                let declarations = session.declarations_for_name(inputs.module, name);
                if !declarations.is_empty()
                    && declarations
                        .iter()
                        .all(|declaration| session.is_sdk_declaration(declaration))
                    && let Some(diagnostic) = deprecation::diagnostic_for_read(
                        &session.semantics().surface(),
                        &declarations,
                        compile,
                        token.range,
                        name,
                    )
                {
                    push_unique(&mut diagnostics, diagnostic);
                }
            }
            continue;
        }
        let receiver_end = use_index - 2;
        let Some(root) = expression_root(inputs.tokens, inputs.delimiters, receiver_end) else {
            continue;
        };
        let Some(root_name) = inputs.text.get(range_usize(inputs.tokens[root].range)) else {
            continue;
        };
        let likely_sdk_value = crate::analysis::arkui::is_this_receiver(root_name)
            || is_import_binding_at(inputs, root)
            || lookup_symbol(
                inputs.scope,
                inputs.tokens[root].range.start(),
                root_name,
                Namespace::Value,
            )
            .is_some_and(|symbol| {
                !matches!(
                    symbol.kind,
                    SymbolKind::Class
                        | SymbolKind::Struct
                        | SymbolKind::Interface
                        | SymbolKind::Annotation
                        | SymbolKind::TypeAlias
                        | SymbolKind::TypeParameter
                )
            });
        if !likely_sdk_value {
            continue;
        }
        let Some(member_name) = inputs.text.get(range_usize(token.range)) else {
            continue;
        };
        let member = crate::analysis::arkui::is_this_receiver(root_name)
            .then(|| this_field_member(session, inputs, root, receiver_end, member_name))
            .flatten()
            .or_else(|| local_declared_member(session, inputs, root, member_name))
            .or_else(|| {
                session.member_of_expression(
                    inputs.module,
                    inputs.text,
                    inputs.tokens,
                    receiver_end,
                    member_name,
                )
            });
        let Some(member) = member else {
            continue;
        };
        let declarations = session.overload_group(&member.declaration);
        let member_is_value_use = inputs.namespaces.namespace_at(token.range.start())
            == Namespace::Value
            && role_at(&inputs.parsed.green, inputs.namespaces, token.range) == SyntaxRole::Member;
        let qualified_name = inputs
            .text
            .get(
                usize::from(inputs.tokens[root].range.start())
                    ..usize::from(inputs.tokens[use_index].range.end()),
            )
            .unwrap_or(member_name);
        let call = next_token(inputs.tokens, use_index + 1)
            .filter(|&index| inputs.tokens[index].kind == TokenKind::LParen)
            .and_then(|open| {
                inputs
                    .delimiters
                    .get(&open)
                    .copied()
                    .map(|close| (open, close))
            });
        if let Some((open, close)) = call {
            let arguments = argument_count(inputs.tokens, inputs.delimiters, open, close);
            if let (Some(granted), Some(compile)) = (inputs.granted_permissions, inputs.compile)
                && !permission_checked_ranges.contains(&token.range)
                && let Some(diagnostic) = permissions::diagnostic_for_arity(
                    &session.semantics().surface(),
                    &declarations,
                    granted,
                    token.range,
                    compile,
                    arguments,
                )
            {
                push_unique(&mut diagnostics, diagnostic);
            }
            if let Some(compile) = inputs.compile
                && !deprecated_checked_ranges.contains(&token.range)
                && member_is_value_use
                && declarations
                    .iter()
                    .all(|declaration| session.is_sdk_declaration(declaration))
                && let Some(diagnostic) = deprecation::diagnostic_for_arity(
                    &session.semantics().surface(),
                    &declarations,
                    compile,
                    token.range,
                    qualified_name,
                    arguments,
                )
            {
                push_unique(&mut diagnostics, diagnostic);
            }
        } else if let Some(compile) = inputs.compile
            && !deprecated_checked_ranges.contains(&token.range)
            && member_is_value_use
            && declarations
                .iter()
                .all(|declaration| session.is_sdk_declaration(declaration))
            && let Some(diagnostic) = deprecation::diagnostic_for_read(
                &session.semantics().surface(),
                &declarations,
                compile,
                token.range,
                qualified_name,
            )
        {
            push_unique(&mut diagnostics, diagnostic);
        }
    }
    diagnostics
}

fn push_unique(diagnostics: &mut Vec<Diagnostic>, diagnostic: Diagnostic) {
    if !diagnostics.iter().any(|found| {
        found.code == diagnostic.code
            && found.range == diagnostic.range
            && found.message == diagnostic.message
    }) {
        diagnostics.push(diagnostic);
    }
}

fn is_import_export_clause_at(
    inputs: &WalkInputs<'_, '_, '_>,
    position: crate::text::TextPosition,
) -> bool {
    inputs.parsed.module.items.iter().any(|item| {
        matches!(
            item.kind,
            crate::syntax::ItemKind::Import | crate::syntax::ItemKind::Export
        ) && item.range.contains(position)
    })
}

fn local_declared_member(
    session: &ApplicabilitySession<'_, '_>,
    inputs: &WalkInputs<'_, '_, '_>,
    use_index: usize,
    member_name: &str,
) -> Option<SurfaceMember> {
    let use_token = inputs.tokens.get(use_index)?;
    let binding = inputs.text.get(range_usize(use_token.range))?;
    let symbol = lookup_symbol(
        inputs.scope,
        use_token.range.start(),
        binding,
        Namespace::Value,
    )?;
    if !matches!(
        symbol.kind,
        SymbolKind::Const | SymbolKind::Let | SymbolKind::Var
    ) {
        return None;
    }
    let declaration = inputs.tokens.iter().position(|token| {
        token.kind == TokenKind::Ident && token.range.start() == symbol.name_range.start()
    })?;
    let mut cursor = declaration + 1;
    let mut type_start = None;
    let mut equals = None;
    while cursor < use_index {
        match inputs.tokens[cursor].kind {
            TokenKind::Colon => {
                type_start = next_token(inputs.tokens, cursor + 1)
                    .filter(|&index| inputs.tokens[index].kind == TokenKind::Ident);
                cursor += 1;
            }
            TokenKind::Eq => {
                equals = Some(cursor);
                break;
            }
            TokenKind::Semi | TokenKind::LBrace | TokenKind::RBrace => return None,
            _ => cursor += 1,
        }
    }
    let mut first = type_start;
    if first.is_none() {
        let equals = equals?;
        let new_index = next_token(inputs.tokens, equals + 1).filter(|&index| {
            inputs.text.get(range_usize(inputs.tokens[index].range)) == Some("new")
        })?;
        first = next_token(inputs.tokens, new_index + 1)
            .filter(|&index| inputs.tokens[index].kind == TokenKind::Ident);
    }
    let first = first?;
    let mut end = first;
    while let (Some(dot), Some(part)) = (
        next_token(inputs.tokens, end + 1),
        next_token(inputs.tokens, end + 2),
    ) {
        if inputs.tokens[dot].kind != TokenKind::Dot || inputs.tokens[part].kind != TokenKind::Ident
        {
            break;
        }
        end = part;
    }
    let type_range = TextRange::new(
        inputs.tokens[first].range.start(),
        inputs.tokens[end].range.end(),
    );
    let type_name = inputs.text.get(range_usize(type_range))?;
    let declaration = session
        .declarations_for_name(inputs.module, type_name)
        .into_iter()
        .find(|declaration| session.is_sdk_declaration(declaration))?;
    let surface = session.semantics().surface();
    let members = surface.members_of(&declaration);
    members.member(member_name).cloned()
}

fn this_field_member(
    session: &ApplicabilitySession<'_, '_>,
    inputs: &WalkInputs<'_, '_, '_>,
    this_index: usize,
    receiver_end: usize,
    member_name: &str,
) -> Option<SurfaceMember> {
    let field_index = this_index.checked_add(2)?;
    if field_index > receiver_end
        || !matches!(
            inputs.tokens[this_index + 1].kind,
            TokenKind::Dot | TokenKind::QuestionDot
        )
    {
        return None;
    }
    let field_name = inputs
        .text
        .get(range_usize(inputs.tokens[field_index].range))?;
    let offset = inputs.tokens[this_index].range.start();
    let item = inputs
        .module
        .tree
        .items
        .iter()
        .filter(|item| {
            matches!(
                item.kind,
                crate::syntax::ast::ItemKind::Class
                    | crate::syntax::ast::ItemKind::Struct
                    | crate::syntax::ast::ItemKind::Interface
            ) && item.range.contains(offset)
        })
        .min_by_key(|item| item.range.len())?;
    let surface = session.semantics().surface();
    let declaration = surface.declaration_at(inputs.module, item.name_range)?;
    let members = surface.members_of(&declaration);
    let field = members.member(field_name)?;
    session.member_of_surface_type(&field.declaration.module, &field.ty, member_name)
}

fn expression_root(
    tokens: &[Token],
    delimiters: &HashMap<usize, usize>,
    mut index: usize,
) -> Option<usize> {
    loop {
        match tokens.get(index)?.kind {
            TokenKind::RParen | TokenKind::RBracket | TokenKind::RBrace => {
                index = delimiters
                    .iter()
                    .find_map(|(&open, &close)| (close == index).then_some(open))?;
                index = index.checked_sub(1)?;
                continue;
            }
            _ => {}
        }
        if index >= 2
            && matches!(
                tokens[index - 1].kind,
                TokenKind::Dot | TokenKind::QuestionDot
            )
        {
            index -= 2;
            continue;
        }
        return Some(index);
    }
}

fn argument_count(
    tokens: &[Token],
    delimiters: &HashMap<usize, usize>,
    open: usize,
    close: usize,
) -> usize {
    if close == open + 1 {
        return 0;
    }
    let mut count = 1usize;
    let mut index = open + 1;
    while index < close {
        if matches!(
            tokens[index].kind,
            TokenKind::LParen | TokenKind::LBracket | TokenKind::LBrace
        ) && let Some(nested_close) = delimiters.get(&index)
        {
            index = *nested_close + 1;
            continue;
        }
        if tokens[index].kind == TokenKind::Comma {
            count += 1;
        }
        index += 1;
    }
    count
}

/// Report SDK namespace chains that the expression lowering does not expose as
/// ordinary member expressions (object-literal property values and recovered
/// nested callbacks). The chain walker still resolves each written segment
/// through the same declaration surface and syscap facts as `Walk::report`.
fn namespace_chain_diagnostics(
    session: &ApplicabilitySession<'_, '_>,
    inputs: &WalkInputs<'_, '_, '_>,
) -> Vec<Diagnostic> {
    let mut diagnostics = Vec::new();
    let mut chain_facts: HashMap<String, Option<ChainFacts>> = HashMap::new();
    let mut index = 0usize;
    while index < inputs.tokens.len() {
        let token = &inputs.tokens[index];
        if token.kind != TokenKind::Ident || !is_import_binding_at(inputs, index) {
            index += 1;
            continue;
        }
        let mut chain = inputs
            .text
            .get(range_usize(token.range))
            .unwrap_or_default()
            .to_owned();
        let mut cursor = index;
        while inputs.tokens.get(cursor + 2).is_some()
            && matches!(
                inputs.tokens[cursor + 1].kind,
                TokenKind::Dot | TokenKind::QuestionDot
            )
            && inputs.tokens[cursor + 2].kind == TokenKind::Ident
        {
            let member = &inputs.tokens[cursor + 2];
            let Some(name) = inputs.text.get(range_usize(member.range)) else {
                break;
            };
            if !chain.is_empty() {
                chain.push('.');
            }
            chain.push_str(name);
            let member_namespace = inputs.namespaces.namespace_at(member.range.start());
            let continued_chain = next_token(inputs.tokens, cursor + 3).is_some_and(|next| {
                matches!(
                    inputs.tokens[next].kind,
                    TokenKind::Dot | TokenKind::QuestionDot
                )
            });
            let chain_fact = chain_facts.entry(chain.clone()).or_insert_with(|| {
                let declarations = session.declarations_for_name(inputs.module, &chain);
                (declarations
                    .iter()
                    .all(|declaration| session.is_sdk_declaration(declaration))
                    && !declarations.is_empty())
                .then(|| {
                    let annotations = declarations
                        .iter()
                        .filter_map(|declaration| {
                            session.semantics().surface().decl_annotations(declaration)
                        })
                        .collect();
                    ChainFacts {
                        declarations,
                        annotations,
                    }
                })
            });
            if let Some(ChainFacts {
                declarations,
                annotations,
            }) = chain_fact
            {
                let reportable = member_namespace != Namespace::Type
                    && is_syscap_leaf(declarations, name, continued_chain);
                if !reportable {
                    cursor += 2;
                    continue;
                }
                let protection = protection_facts_at(
                    inputs.parsed,
                    inputs.body_map,
                    inputs.text,
                    u32::from(member.range.start()),
                );
                let candidates = session.evaluate_group(declarations, &protection);
                push_applicability_report(
                    session,
                    declarations,
                    annotations.iter().cloned(),
                    &protection,
                    member.range,
                    &candidates,
                    &mut diagnostics,
                );
            }
            cursor += 2;
        }
        index = cursor + 1;
    }
    diagnostics
}

struct ChainFacts {
    declarations: Vec<SurfaceDecl>,
    annotations: Vec<Arc<crate::analysis::sdk_surface::DeclAnnotations>>,
}

/// Promise callbacks whose bodies the expression lowering does not own. The
/// callback receives the awaited type of the immediately preceding SDK call;
/// recover that contextual parameter type from the SDK signature and inspect
/// only the callback's own braced body.
fn promise_callback_diagnostics(
    session: &ApplicabilitySession<'_, '_>,
    inputs: &WalkInputs<'_, '_, '_>,
) -> Vec<Diagnostic> {
    let mut diagnostics = Vec::new();
    for (start, token) in inputs.tokens.iter().enumerate() {
        if token.kind != TokenKind::Ident || !is_import_binding_at(inputs, start) {
            continue;
        }
        let Some(binding) = inputs.text.get(range_usize(token.range)) else {
            continue;
        };
        let Some(dot) = next_token(inputs.tokens, start + 1) else {
            continue;
        };
        let Some(method_index) = next_token(inputs.tokens, dot + 1) else {
            continue;
        };
        if !matches!(
            inputs.tokens[dot].kind,
            TokenKind::Dot | TokenKind::QuestionDot
        ) || inputs.tokens[method_index].kind != TokenKind::Ident
        {
            continue;
        }
        let Some(method) = inputs
            .text
            .get(range_usize(inputs.tokens[method_index].range))
        else {
            continue;
        };
        let Some(open_args) = next_token(inputs.tokens, method_index + 1)
            .filter(|&index| inputs.tokens[index].kind == TokenKind::LParen)
        else {
            continue;
        };
        let Some(close_args) = inputs.delimiters.get(&open_args).copied() else {
            continue;
        };
        let Some(dot) = next_token(inputs.tokens, close_args + 1) else {
            continue;
        };
        let Some(then) = next_token(inputs.tokens, dot + 1) else {
            continue;
        };
        let Some(open_then) = next_token(inputs.tokens, then + 1) else {
            continue;
        };
        if inputs.tokens[dot].kind != TokenKind::Dot
            || inputs.text.get(range_usize(inputs.tokens[then].range)) != Some("then")
            || inputs.tokens[open_then].kind != TokenKind::LParen
        {
            continue;
        }
        let Some(close_then) = inputs.delimiters.get(&open_then).copied() else {
            continue;
        };
        let Some(callback_open) = next_token(inputs.tokens, open_then + 1) else {
            continue;
        };
        let parameter = if inputs.tokens[callback_open].kind == TokenKind::LParen {
            next_token(inputs.tokens, callback_open + 1)
        } else {
            Some(callback_open)
        };
        let Some(parameter) =
            parameter.filter(|&index| inputs.tokens[index].kind == TokenKind::Ident)
        else {
            continue;
        };
        let Some(parameter_name) = inputs.text.get(range_usize(inputs.tokens[parameter].range))
        else {
            continue;
        };
        let parameter_binding = lookup_symbol(
            inputs.scope,
            inputs.tokens[parameter].range.start(),
            parameter_name,
            Namespace::Value,
        )
        .filter(|symbol| {
            symbol.kind == SymbolKind::Parameter
                && symbol.name_range == inputs.tokens[parameter].range
        });
        let Some(parameter_binding) = parameter_binding else {
            continue;
        };
        let chain = format!("{binding}.{method}");
        let callback_value = session
            .member_of_expression(inputs.module, inputs.text, inputs.tokens, start, method)
            .and_then(|member| {
                member
                    .signatures
                    .iter()
                    .find_map(|signature| promise_value_type(&signature.ret))
                    .map(|ty| (member.declaration.module, ty))
            })
            .or_else(|| {
                session
                    .semantics()
                    .surface()
                    .call_signatures(inputs.module, &chain)
                    .and_then(|signatures| {
                        signatures
                            .signatures
                            .iter()
                            .find_map(|signature| promise_value_type(&signature.ret))
                            .map(|ty| (inputs.module.clone(), ty))
                    })
            });
        let Some((value_scope, value_ty)) = callback_value else {
            continue;
        };
        let value_ty = &value_ty;
        let Some(body_open) =
            (open_then..close_then).find(|&index| inputs.tokens[index].kind == TokenKind::LBrace)
        else {
            continue;
        };
        let Some(body_close) = inputs.delimiters.get(&body_open).copied() else {
            continue;
        };
        let mut index = body_open + 1;
        while index < body_close {
            if inputs.tokens[index].kind != TokenKind::Ident
                || inputs.text.get(range_usize(inputs.tokens[index].range)) != Some(parameter_name)
                || lookup_symbol(
                    inputs.scope,
                    inputs.tokens[index].range.start(),
                    parameter_name,
                    Namespace::Value,
                )
                .is_none_or(|symbol| symbol.name_range != parameter_binding.name_range)
            {
                index += 1;
                continue;
            }
            let mut member_index = None;
            let mut member_type = value_ty;
            if let Some(dot) = next_token(inputs.tokens, index + 1)
                && matches!(
                    inputs.tokens[dot].kind,
                    TokenKind::Dot | TokenKind::QuestionDot
                )
            {
                member_index = next_token(inputs.tokens, dot + 1);
            } else if let Some(bracket) = next_token(inputs.tokens, index + 1)
                && inputs.tokens[bracket].kind == TokenKind::LBracket
                && let Some(close) = inputs.delimiters.get(&bracket).copied()
                && let Some(dot) = next_token(inputs.tokens, close + 1)
                && inputs.tokens[dot].kind == TokenKind::Dot
            {
                member_index = next_token(inputs.tokens, dot + 1);
                if let Some(element) = array_element(value_ty) {
                    member_type = element;
                }
            }
            let Some(member_index) = member_index.filter(|&member| {
                member < body_close && inputs.tokens[member].kind == TokenKind::Ident
            }) else {
                index += 1;
                continue;
            };
            let Some(member_name) = inputs
                .text
                .get(range_usize(inputs.tokens[member_index].range))
            else {
                index += 1;
                continue;
            };
            if let Some(member) =
                session.member_of_surface_type(&value_scope, member_type, member_name)
            {
                let range = inputs.tokens[member_index].range;
                let protection = protection_facts_at(
                    inputs.parsed,
                    inputs.body_map,
                    inputs.text,
                    u32::from(range.start()),
                );
                let annotation = session
                    .semantics()
                    .surface()
                    .decl_annotations(&member.declaration);
                let declarations = std::slice::from_ref(&member.declaration);
                let facts = session.evaluate_group(declarations, &protection);
                push_applicability_report(
                    session,
                    declarations,
                    annotation,
                    &protection,
                    range,
                    &facts,
                    &mut diagnostics,
                );
            }
            index += 1;
        }
    }
    diagnostics
}

/// Typed callback parameters whose bodies are not part of the shared body map
/// (component methods and recovered nested arrows). Resolve the written SDK
/// type, then inspect that callback's own braced body.
fn typed_callback_diagnostics(
    session: &ApplicabilitySession<'_, '_>,
    inputs: &WalkInputs<'_, '_, '_>,
) -> Vec<Diagnostic> {
    let mut diagnostics = Vec::new();
    for (open, token) in inputs.tokens.iter().enumerate() {
        if token.kind != TokenKind::LParen {
            continue;
        }
        let Some(close) = inputs.delimiters.get(&open).copied() else {
            continue;
        };
        let Some(arrow) = next_token(inputs.tokens, close + 1) else {
            continue;
        };
        let Some(body_open) = next_token(inputs.tokens, arrow + 1) else {
            continue;
        };
        if inputs.tokens[arrow].kind != TokenKind::Arrow
            || inputs.tokens[body_open].kind != TokenKind::LBrace
        {
            continue;
        }
        let Some(body_close) = inputs.delimiters.get(&body_open).copied() else {
            continue;
        };
        let mut parameters: HashMap<u32, (&str, MemberSurface)> = HashMap::new();
        let mut cursor = open + 1;
        while cursor < close {
            if inputs.tokens[cursor].kind != TokenKind::Ident
                || next_token(inputs.tokens, cursor + 1)
                    .is_none_or(|colon| inputs.tokens[colon].kind != TokenKind::Colon)
            {
                cursor += 1;
                continue;
            }
            let Some(first_type) = next_token(inputs.tokens, cursor + 2)
                .filter(|&index| inputs.tokens[index].kind == TokenKind::Ident)
            else {
                cursor += 1;
                continue;
            };
            let mut type_end = first_type;
            while let (Some(dot), Some(part)) = (
                next_token(inputs.tokens, type_end + 1),
                next_token(inputs.tokens, type_end + 2),
            ) {
                if !matches!(
                    inputs.tokens[dot].kind,
                    TokenKind::Dot | TokenKind::QuestionDot
                ) || inputs.tokens[part].kind != TokenKind::Ident
                    || part >= close
                {
                    break;
                }
                type_end = part;
            }
            let type_range = TextRange::new(
                inputs.tokens[first_type].range.start(),
                inputs.tokens[type_end].range.end(),
            );
            if let (Some(binding), Some(type_text)) = (
                inputs.text.get(range_usize(inputs.tokens[cursor].range)),
                inputs.text.get(range_usize(type_range)),
            ) && lookup_symbol(
                inputs.scope,
                inputs.tokens[cursor].range.start(),
                binding,
                Namespace::Value,
            )
            .is_some_and(|symbol| {
                symbol.kind == SymbolKind::Parameter
                    && symbol.name_range == inputs.tokens[cursor].range
            }) {
                let declarations = session.declarations_for_name(inputs.module, type_text);
                if !declarations.is_empty() {
                    parameters.insert(
                        u32::from(inputs.tokens[cursor].range.start()),
                        (
                            binding,
                            session
                                .semantics()
                                .surface()
                                .members_of_group(&declarations),
                        ),
                    );
                }
            }
            cursor = type_end + 1;
        }
        if parameters.is_empty() {
            continue;
        }
        let mut index = body_open + 1;
        while index < body_close {
            if inputs.tokens[index].kind != TokenKind::Ident
                || index.checked_sub(1).is_some_and(|previous| {
                    matches!(
                        inputs.tokens[previous].kind,
                        TokenKind::Dot | TokenKind::QuestionDot
                    )
                })
            {
                index += 1;
                continue;
            }
            let Some(binding) = inputs.text.get(range_usize(inputs.tokens[index].range)) else {
                index += 1;
                continue;
            };
            let Some((_binding, members)) = lookup_symbol(
                inputs.scope,
                inputs.tokens[index].range.start(),
                binding,
                Namespace::Value,
            )
            .and_then(|symbol| parameters.get(&u32::from(symbol.name_range.start()))) else {
                index += 1;
                continue;
            };
            let Some(dot) = next_token(inputs.tokens, index + 1) else {
                index += 1;
                continue;
            };
            let Some(member_index) = next_token(inputs.tokens, dot + 1) else {
                index += 1;
                continue;
            };
            if !matches!(
                inputs.tokens[dot].kind,
                TokenKind::Dot | TokenKind::QuestionDot
            ) || inputs.tokens[member_index].kind != TokenKind::Ident
            {
                index += 1;
                continue;
            }
            let Some(member_name) = inputs
                .text
                .get(range_usize(inputs.tokens[member_index].range))
            else {
                index += 1;
                continue;
            };
            if let Some(member) = members.member(member_name) {
                let protection = protection_facts_at(
                    inputs.parsed,
                    inputs.body_map,
                    inputs.text,
                    u32::from(inputs.tokens[member_index].range.start()),
                );
                let annotation = session
                    .semantics()
                    .surface()
                    .decl_annotations(&member.declaration);
                let declarations = std::slice::from_ref(&member.declaration);
                let facts = session.evaluate_group(declarations, &protection);
                push_applicability_report(
                    session,
                    declarations,
                    annotation,
                    &protection,
                    inputs.tokens[member_index].range,
                    &facts,
                    &mut diagnostics,
                );
            }
            index += 1;
        }
    }
    diagnostics
}

fn next_token(tokens: &[Token], index: usize) -> Option<usize> {
    (index < tokens.len()).then_some(index)
}

fn delimiter_pairs(tokens: &[Token]) -> HashMap<usize, usize> {
    let mut pairs = HashMap::new();
    let mut stack = Vec::new();
    for (index, token) in tokens.iter().enumerate() {
        match token.kind {
            TokenKind::LParen | TokenKind::LBracket | TokenKind::LBrace => {
                stack.push((token.kind, index));
            }
            TokenKind::RParen | TokenKind::RBracket | TokenKind::RBrace => {
                let Some((open_kind, open)) = stack.last().copied() else {
                    continue;
                };
                if matching_close(open_kind) == Some(token.kind) {
                    stack.pop();
                    pairs.insert(open, index);
                }
            }
            _ => {}
        }
    }
    pairs
}

fn matching_close(open: TokenKind) -> Option<TokenKind> {
    match open {
        TokenKind::LParen => Some(TokenKind::RParen),
        TokenKind::LBracket => Some(TokenKind::RBracket),
        TokenKind::LBrace => Some(TokenKind::RBrace),
        _ => None,
    }
}

fn annotated_parameter_types(tokens: &[Token], text: &str) -> HashMap<u32, String> {
    let mut types = HashMap::new();
    for (index, token) in tokens.iter().enumerate() {
        if token.kind != TokenKind::Ident
            || index
                .checked_sub(1)
                .and_then(|previous| tokens.get(previous))
                .is_none_or(|previous| {
                    !matches!(previous.kind, TokenKind::LParen | TokenKind::Comma)
                })
        {
            continue;
        }
        let colon = if tokens
            .get(index + 1)
            .is_some_and(|next| next.kind == TokenKind::Colon)
        {
            index + 1
        } else if tokens
            .get(index + 1)
            .is_some_and(|next| next.kind == TokenKind::Question)
            && tokens
                .get(index + 2)
                .is_some_and(|next| next.kind == TokenKind::Colon)
        {
            index + 2
        } else {
            continue;
        };
        let Some(first_type) =
            next_token(tokens, colon + 1).filter(|&part| tokens[part].kind == TokenKind::Ident)
        else {
            continue;
        };
        let mut end = first_type;
        while let (Some(dot), Some(part)) =
            (next_token(tokens, end + 1), next_token(tokens, end + 2))
        {
            if tokens[dot].kind != TokenKind::Dot || tokens[part].kind != TokenKind::Ident {
                break;
            }
            end = part;
        }
        let range = TextRange::new(tokens[first_type].range.start(), tokens[end].range.end());
        if let Some(type_name) = text.get(range_usize(range)) {
            types.insert(u32::from(token.range.start()), type_name.to_owned());
        }
    }
    types
}

fn is_import_binding_at(inputs: &WalkInputs<'_, '_, '_>, index: usize) -> bool {
    let Some(token) = inputs.tokens.get(index) else {
        return false;
    };
    let Some(name) = inputs.text.get(range_usize(token.range)) else {
        return false;
    };
    inputs.import_names.contains(name)
        && lookup_symbol(inputs.scope, token.range.start(), name, Namespace::Value)
            .is_some_and(|symbol| symbol.kind == SymbolKind::Import)
}

fn binding_has_visible_shadow(
    scope: &Scope,
    position: crate::text::TextPosition,
    name: &str,
) -> bool {
    fn collect(
        scope: &Scope,
        position: crate::text::TextPosition,
        name: &str,
        identities: &mut HashSet<u32>,
    ) {
        identities.extend(
            scope
                .symbols_at(position)
                .filter(|symbol| symbol.name == name)
                .map(|symbol| u32::from(symbol.identity.start())),
        );
        for child in &scope.child_scopes {
            if child.range.contains(position) {
                collect(child, position, name, identities);
            }
        }
    }

    let mut identities = HashSet::new();
    collect(scope, position, name, &mut identities);
    identities.len() > 1
}

fn is_syscap_leaf(declarations: &[SurfaceDecl], use_name: &str, continued_chain: bool) -> bool {
    let leaf = declarations.iter().any(|declaration| {
        declaration.name.as_deref() == Some(use_name) && !declaration.module_surface
    });
    let namespace_qualifier = continued_chain
        && declarations
            .iter()
            .any(|declaration| declaration.kind == crate::syntax::ast::ItemKind::Namespace);
    leaf && !namespace_qualifier
}

/// A hard bound on the whole file's walk. A pathological AST cannot make the
/// shared check pipeline spend unbounded time here; hitting it only means the
/// report is shorter, and every report this rule produces is additive to the
/// other stages.
const MAX_WALK_NODES: usize = 200_000;

/// A depth bound for the recursive walk. The lowering budget bounds the source
/// nesting the parser accepts, but a synthetic over-deep HIR must not overflow
/// the checker's thread stack; stopping early only shortens the additive
/// report.
const MAX_WALK_DEPTH: usize = 512;

/// Everything one file's walk reads, bundled once so the recursive walker keeps
/// a small argument list and cannot take two different requests' inputs.
#[derive(Clone, Copy)]
struct WalkInputs<'s, 'a, 'g> {
    session: &'s ApplicabilitySession<'a, 'g>,
    module: &'s std::sync::Arc<LoadedModule>,
    text: &'s str,
    tokens: &'s [Token],
    parsed: &'s ParseOutput,
    body_map: &'s BodyMap,
    scope: &'s Scope,
    namespaces: &'s NamespaceIndex,
    import_names: &'s BTreeSet<&'s str>,
    delimiters: &'s HashMap<usize, usize>,
    parameter_types: &'s HashMap<u32, String>,
    granted_permissions: Option<&'s BTreeSet<String>>,
    compile: Option<ApiVersion>,
}

#[derive(Default)]
struct SdkCallChecks {
    permission_ranges: HashSet<TextRange>,
    deprecated_ranges: HashSet<TextRange>,
}

struct Walk<'s, 'a, 'g> {
    inputs: WalkInputs<'s, 'a, 'g>,
    diagnostics: &'s mut Vec<Diagnostic>,
    budget: usize,
    sdk_checks: &'s mut SdkCallChecks,
    local_types: HashMap<u32, (Arc<LoadedModule>, SurfaceType)>,
}

impl<'a, 'g> Walk<'_, 'a, 'g> {
    fn body(&mut self, def: &DefWithBody) {
        let Some(root) = def.body.root_expr else {
            return;
        };
        self.expr(def, root, 0);
    }

    fn expr(&mut self, def: &DefWithBody, id: ExprId, depth: usize) {
        if self.budget >= MAX_WALK_NODES || depth > MAX_WALK_DEPTH {
            return;
        }
        self.budget += 1;
        let body = &def.body;
        let expr = &body.exprs[id.index()];
        let mut restore_hints = Vec::new();
        match expr {
            Expr::Member {
                object,
                name: Some(name),
                ..
            } => {
                let declarations = self.member_declarations(def, *object, name, id);
                if let Some(declarations) = declarations
                    && let Some(range) = self.member_name_range(def, *object, name, id)
                {
                    if self.inputs.granted_permissions.is_some()
                        && self.inputs.compile.is_some()
                        && self.sdk_checks.permission_ranges.insert(range)
                    {
                        self.report_permission_read(&declarations, range);
                    }
                    if let Some(compile) = self.inputs.compile
                        && self.sdk_checks.deprecated_ranges.insert(range)
                    {
                        self.report_deprecated_read(def, id, &declarations, range, compile);
                    }
                    self.report(&declarations, range, def, id);
                }
            }
            Expr::Name(name) => {
                let range = def.source_map.expr_range(id);
                let visible =
                    range.is_some_and(|range| self.sdk_name_is_visible(name, range.start()));
                if !visible {
                    // A local/global identifier that is neither an import
                    // binding nor a published ambient name cannot resolve to an
                    // SDK declaration; resolving it through the surface for
                    // every identifier would dominate the check.
                    for child in child_exprs(expr) {
                        self.expr(def, child, depth + 1);
                    }
                    return;
                }
                let declarations = self
                    .inputs
                    .session
                    .declarations_for_name(self.inputs.module, name);
                let sdk_only = !declarations.is_empty()
                    && declarations
                        .iter()
                        .all(|declaration| self.inputs.session.is_sdk_declaration(declaration));
                if sdk_only && let Some(range) = range {
                    if let Some(compile) = self.inputs.compile
                        && self.sdk_checks.deprecated_ranges.insert(range)
                    {
                        self.report_deprecated_read(def, id, &declarations, range, compile);
                    }
                    self.report(&expand(self.inputs.session, declarations), range, def, id);
                }
            }
            Expr::Call { callee, args, .. } => {
                self.report_deprecated_call(def, *callee, args);
                self.report_permissions(def, *callee, args);
                if let Expr::Member {
                    object,
                    name: Some(name),
                    ..
                } = &body.exprs[callee.index()]
                    && name.as_ref() == "then"
                    && let Some((scope, ty)) = self
                        .call_return_type(def, *object)
                        .or_else(|| self.projected_value_type(def, *object))
                    && let Some(ty) = promise_value_type(&ty)
                    && let Some(Expr::Arrow(callable)) =
                        args.first().map(|arg| &body.exprs[arg.index()])
                    && let Some(param) = callable.params.first()
                    && let Pat::Bind {
                        name: Some(_),
                        ty: None,
                        ..
                    } = &body.patterns[param.pat.index()]
                    && let Some(binding_range) = def.source_map.pat_range(param.pat)
                {
                    let binding = u32::from(binding_range.start());
                    let previous = self.local_types.insert(binding, (scope, ty));
                    restore_hints.push((binding, previous));
                }
            }
            Expr::Decl { declarators, .. } => {
                for declarator in declarators {
                    let Pat::Bind {
                        name: Some(_),
                        ty: None,
                        ..
                    } = &body.patterns[declarator.pattern.index()]
                    else {
                        continue;
                    };
                    let Some(binding_range) = def.source_map.pat_range(declarator.pattern) else {
                        continue;
                    };
                    let inferred = declarator.initializer.and_then(|initializer| {
                        if matches!(body.exprs[initializer.index()], Expr::Call { .. }) {
                            self.call_return_type(def, initializer)
                        } else {
                            self.projected_value_type(def, initializer)
                        }
                    });
                    if let Some(inferred) = inferred {
                        self.local_types
                            .insert(u32::from(binding_range.start()), inferred);
                    }
                }
            }
            _ => {}
        }
        for child in child_exprs(expr) {
            self.expr(def, child, depth + 1);
        }
        for (name, previous) in restore_hints.into_iter().rev() {
            if let Some(previous) = previous {
                self.local_types.insert(name, previous);
            } else {
                self.local_types.remove(&name);
            }
        }
    }

    fn member_declarations(
        &self,
        def: &DefWithBody,
        object: ExprId,
        name: &str,
        _member: ExprId,
    ) -> Option<Vec<SurfaceDecl>> {
        if let Expr::Name(head) = &def.body.exprs[object.index()] {
            let chain = format!("{head}.{name}");
            let head_position = def.source_map.expr_range(object)?.start();
            if self.is_import_binding_at(head, head_position) {
                let declarations = self
                    .inputs
                    .session
                    .declarations_for_name(self.inputs.module, &chain);
                if !declarations.is_empty() {
                    return Some(expand(self.inputs.session, declarations));
                }
            }
        }
        let member = self.member_of_expression(def, object, name)?;
        let overloads = self
            .inputs
            .session
            .overload_declarations(&member.declaration);
        Some(if overloads.is_empty() {
            vec![member.declaration]
        } else {
            overloads
        })
    }

    fn report_permissions(&mut self, def: &DefWithBody, callee: ExprId, args: &[ExprId]) {
        let (Some(granted), Some(compile)) = (self.inputs.granted_permissions, self.inputs.compile)
        else {
            return;
        };
        let (declarations, range) = match &def.body.exprs[callee.index()] {
            Expr::Member {
                object,
                name: Some(name),
                ..
            } => {
                let Some(declarations) = self.member_declarations(def, *object, name, callee)
                else {
                    return;
                };
                let Some(range) = self.member_name_range(def, *object, name, callee) else {
                    return;
                };
                (declarations, range)
            }
            Expr::Name(name) => {
                let Some(range) = def.source_map.expr_range(callee) else {
                    return;
                };
                if !self.sdk_name_is_visible(name, range.start()) {
                    return;
                }
                let declarations = self
                    .inputs
                    .session
                    .declarations_for_name(self.inputs.module, name);
                if declarations.is_empty() {
                    return;
                }
                (declarations, range)
            }
            _ => return,
        };
        // The expression HIR covered this call with typed arguments. The token
        // recovery scan must not resolve and evaluate the same call again, even
        // when this more precise pass finds no diagnostic.
        self.sdk_checks.permission_ranges.insert(range);
        if let Some(diagnostic) = permissions::diagnostic_for(
            &self.inputs.session.semantics().surface(),
            &declarations,
            granted,
            range,
            compile,
            &def.body,
            args,
        ) {
            self.diagnostics.push(diagnostic);
        }
    }

    fn report_permission_read(&mut self, declarations: &[SurfaceDecl], range: TextRange) {
        let (Some(granted), Some(compile)) = (self.inputs.granted_permissions, self.inputs.compile)
        else {
            return;
        };
        if let Some(diagnostic) = permissions::diagnostic_for_read(
            &self.inputs.session.semantics().surface(),
            declarations,
            granted,
            range,
            compile,
        ) {
            self.diagnostics.push(diagnostic);
        }
    }

    fn report_deprecated_call(&mut self, def: &DefWithBody, callee: ExprId, args: &[ExprId]) {
        let Some(compile) = self.inputs.compile else {
            return;
        };
        let (declarations, range) = match &def.body.exprs[callee.index()] {
            Expr::Member {
                object,
                name: Some(name),
                ..
            } => {
                let Some(declarations) = self.member_declarations(def, *object, name, callee)
                else {
                    return;
                };
                let Some(range) = self.member_name_range(def, *object, name, callee) else {
                    return;
                };
                (declarations, range)
            }
            Expr::Name(name) => {
                let Some(range) = def.source_map.expr_range(callee) else {
                    return;
                };
                if !self.sdk_name_is_visible(name, range.start()) {
                    return;
                }
                let declarations = self
                    .inputs
                    .session
                    .declarations_for_name(self.inputs.module, name);
                if declarations.is_empty() {
                    return;
                }
                (declarations, range)
            }
            _ => return,
        };
        if !declarations
            .iter()
            .all(|declaration| self.inputs.session.is_sdk_declaration(declaration))
        {
            return;
        }
        self.sdk_checks.deprecated_ranges.insert(range);
        let qualified_name = self
            .inputs
            .text
            .get(
                def.source_map
                    .expr_range(callee)
                    .map_or(range_usize(range), range_usize),
            )
            .unwrap_or_default();
        if let Some(diagnostic) = deprecation::diagnostic_for_call(
            &self.inputs.session.semantics().surface(),
            &declarations,
            compile,
            range,
            qualified_name,
            &def.body,
            args,
        ) {
            self.diagnostics.push(diagnostic);
        }
    }

    fn report_deprecated_read(
        &mut self,
        def: &DefWithBody,
        id: ExprId,
        declarations: &[SurfaceDecl],
        range: TextRange,
        compile: ApiVersion,
    ) {
        if !declarations
            .iter()
            .all(|declaration| self.inputs.session.is_sdk_declaration(declaration))
        {
            return;
        }
        let qualified_name = def
            .source_map
            .expr_range(id)
            .and_then(|expr| self.inputs.text.get(range_usize(expr)))
            .unwrap_or_default();
        if let Some(diagnostic) = deprecation::diagnostic_for_read(
            &self.inputs.session.semantics().surface(),
            declarations,
            compile,
            range,
            qualified_name,
        ) {
            self.diagnostics.push(diagnostic);
        }
    }

    fn member_of_expression(
        &self,
        def: &DefWithBody,
        object: ExprId,
        name: &str,
    ) -> Option<SurfaceMember> {
        if let Some(member) = self.declared_member(def, object, name) {
            return Some(member);
        }
        if let Some(member) = self.locally_typed_member(def, object, name) {
            return Some(member);
        }
        if !self.receiver_may_project(def, object) {
            return None;
        }
        // A nested HIR member has a declaration-proven receiver type. Prefer
        // that path over name-keyed expression projection: an unqualified type
        // such as camera.Size must resolve in its declaring SDK module, not in
        // the requesting file's ambient scope where an unrelated Size exists.
        if let Expr::Member {
            object: inner,
            name: Some(parent_name),
            ..
        } = &def.body.exprs[object.index()]
        {
            let parent = if matches!(def.body.exprs[inner.index()], Expr::This) {
                self.enclosing_this_member(def, parent_name)
            } else {
                self.member_of_expression(def, *inner, parent_name)
            };
            if let Some(parent) = parent
                && let Some(member) = self.inputs.session.member_of_surface_type(
                    &parent.declaration.module,
                    &parent.ty,
                    name,
                )
            {
                return Some(member);
            }
        }
        let receiver_range = def.source_map.expr_range(object)?;
        let receiver_end = token_index_at_end(self.inputs.tokens, receiver_range)?;
        self.inputs.session.member_of_expression(
            self.inputs.module,
            self.inputs.text,
            self.inputs.tokens,
            receiver_end,
            name,
        )
    }

    fn enclosing_this_member(&self, def: &DefWithBody, name: &str) -> Option<SurfaceMember> {
        let class = def.enclosing_class()?;
        let item = self.inputs.module.tree.get(class)?;
        let surface = self.inputs.session.semantics().surface();
        let declaration = surface.declaration_at(self.inputs.module, item.name_range)?;
        surface.members_of(&declaration).member(name).cloned()
    }

    /// Resolve through a local/parameter's written annotation. Inference keeps
    /// the resolved nominal shape but may lose the import namespace in names
    /// such as `geoLocationManager.Location`; the source annotation retains it.
    fn declared_member(
        &self,
        def: &DefWithBody,
        object: ExprId,
        name: &str,
    ) -> Option<SurfaceMember> {
        let Expr::Name(binding) = &def.body.exprs[object.index()] else {
            return None;
        };
        let use_position = def.source_map.expr_range(object)?.start();
        if let Some(type_name) = self.annotated_parameter_type(binding, use_position)
            && let Some(member) = self.member_of_type_name(type_name, name)
        {
            return Some(member);
        }
        let binding_identity =
            lookup_symbol(self.inputs.scope, use_position, binding, Namespace::Value)?
                .name_range
                .start();
        let ty = def
            .body
            .patterns
            .iter()
            .enumerate()
            .filter_map(|pattern| match pattern {
                (
                    index,
                    Pat::Bind {
                        name: Some(declared),
                        ty: Some(ty),
                        ..
                    },
                ) if declared.as_ref() == binding.as_ref()
                    && def
                        .source_map
                        .pat_range(crate::analysis::body::PatId::from_index(index))
                        .is_some_and(|range| range.start() == binding_identity) =>
                {
                    Some(*ty)
                }
                _ => None,
            })
            .next()?;
        let type_name = match &def.body.type_refs[ty.index()] {
            TypeRef::Name(name) => name.as_ref(),
            TypeRef::Generic { base, .. } => base.as_ref(),
            _ => return None,
        };
        self.member_of_type_name(type_name, name)
    }

    fn member_of_type_name(&self, type_name: &str, name: &str) -> Option<SurfaceMember> {
        let declarations = self
            .inputs
            .session
            .declarations_for_name(self.inputs.module, type_name);
        self.inputs
            .session
            .semantics()
            .surface()
            .members_of_group(&declarations)
            .member(name)
            .cloned()
    }

    /// A projection is keyed by written name. Once the binder proves that a
    /// name denotes a local value, only the scope-aware annotation/assignment
    /// paths above may answer it; falling back to the name-keyed surface would
    /// let an outer or ambient SDK-typed binding leak through a local shadow.
    fn receiver_may_project(&self, def: &DefWithBody, object: ExprId) -> bool {
        let Expr::Name(binding) = &def.body.exprs[object.index()] else {
            return true;
        };
        let Some(position) = def.source_map.expr_range(object).map(|range| range.start()) else {
            return false;
        };
        let ambient_collision = self
            .inputs
            .session
            .snapshot()
            .sdk
            .ambient_index()
            .get(binding)
            .is_some();
        lookup_symbol(self.inputs.scope, position, binding, Namespace::Value).is_none_or(|symbol| {
            symbol.kind == SymbolKind::Import
                || !ambient_collision
                    && !binding_has_visible_shadow(self.inputs.scope, position, binding)
        })
    }

    fn annotated_parameter_type(
        &self,
        binding: &str,
        at: crate::text::TextPosition,
    ) -> Option<&str> {
        let symbol = lookup_symbol(self.inputs.scope, at, binding, Namespace::Value)?;
        (symbol.kind == SymbolKind::Parameter)
            .then(|| {
                self.inputs
                    .parameter_types
                    .get(&u32::from(symbol.name_range.start()))
            })
            .flatten()
            .map(String::as_str)
    }

    fn projected_value_type(
        &self,
        def: &DefWithBody,
        object: ExprId,
    ) -> Option<(Arc<LoadedModule>, SurfaceType)> {
        let range = def.source_map.expr_range(object)?;
        let end = token_index_at_end(self.inputs.tokens, range)?;
        let projected = self.inputs.session.project_expression(
            self.inputs.module,
            self.inputs.text,
            self.inputs.tokens,
            end,
        )?;
        let scope = projected
            .declaration
            .as_ref()
            .map(|decl| Arc::clone(&decl.module))
            .or_else(|| self.construction_scope(def, object))
            .unwrap_or_else(|| Arc::clone(self.inputs.module));
        Some((scope, projected.ty))
    }

    fn construction_scope(
        &self,
        def: &DefWithBody,
        expression: ExprId,
    ) -> Option<Arc<LoadedModule>> {
        let Expr::New { callee, .. } = &def.body.exprs[expression.index()] else {
            return None;
        };
        let name = match &def.body.exprs[callee.index()] {
            Expr::Name(name) => name.to_string(),
            Expr::Member {
                object,
                name: Some(name),
                ..
            } => {
                let Expr::Name(head) = &def.body.exprs[object.index()] else {
                    return None;
                };
                format!("{head}.{name}")
            }
            _ => return None,
        };
        self.inputs
            .session
            .declarations_for_name(self.inputs.module, &name)
            .into_iter()
            .next()
            .map(|declaration| declaration.module)
    }

    fn call_return_type(
        &self,
        def: &DefWithBody,
        call: ExprId,
    ) -> Option<(Arc<LoadedModule>, SurfaceType)> {
        let Expr::Call { callee, .. } = &def.body.exprs[call.index()] else {
            return None;
        };
        let Expr::Member {
            object,
            name: Some(name),
            ..
        } = &def.body.exprs[callee.index()]
        else {
            return None;
        };
        let member = self.member_of_expression(def, *object, name);
        if let Some(member) = member {
            if let Some(signature) = member.signatures.first() {
                return Some((
                    Arc::clone(&member.declaration.module),
                    signature.ret.clone(),
                ));
            }
            if let SurfaceType::Function { ret, .. } = &member.ty {
                return Some((Arc::clone(&member.declaration.module), (**ret).clone()));
            }
        }
        if !self.receiver_may_project(def, *object) {
            return None;
        }
        let Expr::Name(receiver) = &def.body.exprs[object.index()] else {
            return None;
        };
        let chain = format!("{receiver}.{name}");
        let signatures = self
            .inputs
            .session
            .semantics()
            .surface()
            .call_signatures(self.inputs.module, &chain);
        let signatures = signatures?;
        signatures
            .signatures
            .iter()
            .find(|signature| {
                matches!(
                    &signature.ret,
                    SurfaceType::Name { path, .. }
                        if path.last().is_some_and(|name| name == "Promise")
                )
            })
            .or_else(|| signatures.signatures.first())
            .map(|signature| (Arc::clone(self.inputs.module), signature.ret.clone()))
    }

    fn locally_typed_member(
        &self,
        def: &DefWithBody,
        object: ExprId,
        name: &str,
    ) -> Option<SurfaceMember> {
        let (scope, ty) = match &def.body.exprs[object.index()] {
            Expr::Name(binding) => {
                let position = def.source_map.expr_range(object)?.start();
                let symbol = lookup_symbol(self.inputs.scope, position, binding, Namespace::Value)?;
                let (scope, ty) = self
                    .local_types
                    .get(&u32::from(symbol.name_range.start()))?;
                (Arc::clone(scope), ty.clone())
            }
            Expr::Element {
                object: indexed, ..
            } => {
                let Expr::Name(binding) = &def.body.exprs[indexed.index()] else {
                    return None;
                };
                let position = def.source_map.expr_range(*indexed)?.start();
                let symbol = lookup_symbol(self.inputs.scope, position, binding, Namespace::Value)?;
                let (scope, ty) = self
                    .local_types
                    .get(&u32::from(symbol.name_range.start()))?;
                (Arc::clone(scope), array_element(ty)?.clone())
            }
            _ => return None,
        };
        self.inputs
            .session
            .member_of_surface_type(&scope, &ty, name)
    }

    /// The member name token: the last identifier spelling `name` after the
    /// receiver. This is the identifier a developer renames, and it is stable
    /// across whitespace and line breaks.
    fn member_name_range(
        &self,
        def: &DefWithBody,
        object: ExprId,
        name: &str,
        member: ExprId,
    ) -> Option<TextRange> {
        let object_end = def.source_map.expr_range(object)?.end();
        def.source_map.expr_range(member)?;
        self.inputs
            .tokens
            .iter()
            .find(|token| {
                token.kind == TokenKind::Ident
                    && token.range.start() >= object_end
                    && self.inputs.text.get(range_usize(token.range)) == Some(name)
            })
            .map(|token| token.range)
    }

    /// Whether `name` resolves to the SDK at this occurrence. A local binder
    /// shadows both an import spelling and an ambient declaration of the same
    /// name, so a textual match is only a prefilter.
    fn sdk_name_is_visible(&self, name: &str, position: crate::text::TextPosition) -> bool {
        match lookup_symbol(self.inputs.scope, position, name, Namespace::Value) {
            Some(symbol) => symbol.kind == SymbolKind::Import,
            None => self
                .inputs
                .session
                .snapshot()
                .sdk
                .ambient_index()
                .get(name)
                .is_some(),
        }
    }

    fn is_import_binding_at(&self, name: &str, position: crate::text::TextPosition) -> bool {
        self.inputs.import_names.contains(name)
            && lookup_symbol(self.inputs.scope, position, name, Namespace::Value)
                .is_some_and(|symbol| symbol.kind == SymbolKind::Import)
    }

    fn report(
        &mut self,
        declarations: &[SurfaceDecl],
        range: TextRange,
        def: &DefWithBody,
        id: ExprId,
    ) {
        if !declarations
            .iter()
            .any(|declaration| self.inputs.session.is_sdk_declaration(declaration))
        {
            return;
        }
        let offset = def
            .source_map
            .expr_range(id)
            .map_or_else(|| u32::from(range.start()), |r| u32::from(r.start()));
        let protection = protection_facts_at(
            self.inputs.parsed,
            self.inputs.body_map,
            self.inputs.text,
            offset,
        );
        let facts = self
            .inputs
            .session
            .evaluate_group(declarations, &protection);
        // TS 28057 belongs to the leaf SDK symbol, not to a qualifier on the
        // same chain (`SceneMode.NORMAL_PHOTO` warns at `NORMAL_PHOTO`). The
        // dependency walk visits the receiver as its own expression, so check
        // the declaration spelling before applying the syscap identity.
        let use_name = self.inputs.text.get(range_usize(range)).unwrap_or_default();
        let continued_chain = self
            .inputs
            .text
            .get(usize::from(range.end())..)
            .is_some_and(|suffix| suffix.starts_with('.') || suffix.starts_with("?."));
        let leaf = is_syscap_leaf(declarations, use_name, continued_chain);
        let annotations = declarations.iter().filter_map(|declaration| {
            leaf.then(|| {
                self.inputs
                    .session
                    .semantics()
                    .surface()
                    .decl_annotations(declaration)
            })
            .flatten()
        });
        push_applicability_report(
            self.inputs.session,
            declarations,
            annotations,
            &protection,
            range,
            &facts,
            self.diagnostics,
        );
    }
}

fn walk_body<'s, 'a, 'g>(
    inputs: WalkInputs<'s, 'a, 'g>,
    def: &DefWithBody,
    _body_map: &BodyMap,
    _index: usize,
    diagnostics: &mut Vec<Diagnostic>,
    budget: &mut usize,
    sdk_checks: &mut SdkCallChecks,
) {
    let mut walk = Walk {
        inputs,
        diagnostics,
        budget: *budget,
        sdk_checks,
        local_types: HashMap::new(),
    };
    walk.body(def);
    *budget = walk.budget;
}

fn expand(
    session: &ApplicabilitySession<'_, '_>,
    declarations: Vec<SurfaceDecl>,
) -> Vec<SurfaceDecl> {
    let mut expanded = Vec::new();
    for declaration in declarations {
        let overloads = session.overload_declarations(&declaration);
        if overloads.len() > 1 {
            expanded.extend(overloads);
        } else {
            expanded.push(declaration);
        }
    }
    expanded
}

fn token_index_at_end(tokens: &[Token], range: TextRange) -> Option<usize> {
    let end = range.end();
    tokens
        .partition_point(|token| token.range.start() < end)
        .checked_sub(1)
}

fn range_usize(range: TextRange) -> std::ops::Range<usize> {
    (u32::from(range.start()) as usize)..(u32::from(range.end()) as usize)
}

fn promise_value_type(ty: &SurfaceType) -> Option<SurfaceType> {
    let SurfaceType::Name { path, args } = ty else {
        return None;
    };
    (path.last().is_some_and(|name| name == "Promise"))
        .then(|| args.first().cloned())
        .flatten()
}

fn array_element(ty: &SurfaceType) -> Option<&SurfaceType> {
    match ty {
        SurfaceType::Array(element) => Some(element),
        SurfaceType::Name { path, args } if path.last().is_some_and(|name| name == "Array") => {
            args.first()
        }
        _ => None,
    }
}

fn slice(text: &str, range: TextRange) -> &str {
    text.get(range_usize(range)).unwrap_or_default()
}

fn import_bindings(
    session: &ApplicabilitySession<'_, '_>,
    module: &std::sync::Arc<LoadedModule>,
    _text: &str,
    out: &mut Vec<Diagnostic>,
) {
    for binding in &module.tree.imports {
        let declarations = session.declarations_for_name(module, &binding.binding);
        if declarations.is_empty() {
            continue;
        }
        let declarations = expand(session, declarations);
        if !declarations
            .iter()
            .any(|declaration| session.is_sdk_declaration(declaration))
        {
            // A user-library or third-party declaration is not an SDK API:
            // applicability never judges it, exactly like the use-site walk.
            continue;
        }
        let facts = session.evaluate_group(&declarations, &ProtectionFacts::default());
        if let Some(diagnostic) = diagnostic_for(&facts, &declarations, binding.binding_range) {
            out.push(diagnostic);
        }
    }
}

fn re_exports(
    session: &ApplicabilitySession<'_, '_>,
    module: &std::sync::Arc<LoadedModule>,
    text: &str,
    out: &mut Vec<Diagnostic>,
) {
    for entry in &module.tree.exports {
        let (declarations, range) = match &entry.source {
            ExportSource::Local(_) | ExportSource::Import(_) => {
                let Some(local) = entry.local_name_range else {
                    continue;
                };
                let name = slice(text, local);
                let declarations = session.declarations_for_name(module, name);
                if declarations.is_empty() {
                    continue;
                }
                (declarations, entry.exported_range)
            }
            ExportSource::ReExport {
                specifier,
                imported,
                ..
            } => {
                let Some(target) = session.semantics().graph().resolve_specifier(
                    module,
                    specifier,
                    TextRange::empty(0u32.into()),
                ) else {
                    continue;
                };
                let Some(resolved) = session.semantics().resolve_export(&target, imported) else {
                    continue;
                };
                let Some(declaration) = session.semantics().surface().declaration_of(&resolved)
                else {
                    continue;
                };
                (vec![declaration], entry.exported_range)
            }
            ExportSource::DefaultReference(_) | ExportSource::Star { .. } => continue,
        };
        if range.is_empty() {
            continue;
        }
        // `resolve_export`/a local binding publishes one site, but that site is
        // one overload of a function group. The group is the unit the policy
        // judges: a since-9 sibling must keep a since-11 re-export available,
        // exactly like the import binding and the call site.
        let group = session.overload_groups(&declarations);
        if !group
            .iter()
            .any(|declaration| session.is_sdk_declaration(declaration))
        {
            continue;
        }
        let facts = session.evaluate_group(&group, &ProtectionFacts::default());
        if let Some(diagnostic) = diagnostic_for(&facts, &group, range) {
            out.push(diagnostic);
        }
    }
}

/// Publish one group's highest-priority rule, or the 28057 fallback when no
/// 8xxx rule applies and an active SysCap is unsupported on only some devices.
fn push_applicability_report(
    session: &ApplicabilitySession<'_, '_>,
    declarations: &[SurfaceDecl],
    annotations: impl IntoIterator<Item = Arc<DeclAnnotations>>,
    protection: &ProtectionFacts,
    range: TextRange,
    facts: &crate::analysis::applicability::CandidateFacts,
    out: &mut Vec<Diagnostic>,
) {
    if let Some(diagnostic) = diagnostic_for(facts, declarations, range) {
        out.push(diagnostic);
        return;
    }
    if protection.suppressions.iter().any(|suppression| {
        suppression.kind == crate::analysis::sdk_surface::ProtectionKind::SysCapSuppression
            && suppression.reach == crate::analysis::sdk_surface::GuardReach::Guarded
            && session
                .context()
                .compile
                .is_some_and(|compile| compile >= suppression.available_since)
    }) {
        return;
    }
    if annotations.into_iter().any(|annotation| {
        crate::analysis::sdk_surface::partially_supported_syscap(
            session.snapshot().sdk.device_capabilities(),
            session.context(),
            &annotation,
            protection,
        )
        .is_some()
    }) {
        out.push(Diagnostic::new(
            DiagnosticCode::ApplicabilityCanIUse,
            Severity::Warning,
            range,
            "The API is not supported on all devices. Use the canIUse condition to determine whether the API is supported.",
        ));
    }
}

/// The one rule/severity selection for one use site.
fn diagnostic_for(
    facts: &crate::analysis::applicability::CandidateFacts,
    declarations: &[SurfaceDecl],
    range: TextRange,
) -> Option<Diagnostic> {
    let name = declarations
        .first()
        .and_then(|declaration| declaration.name.clone())
        .unwrap_or_else(|| "this API".to_owned());
    let mut selected: Option<(DiagnosticCode, Severity, String)> = None;
    for answer in &facts.answers {
        let Some((code, severity)) = rule_for(answer, facts.verdict) else {
            continue;
        };
        let replace = match &selected {
            None => true,
            Some((current, current_severity, _)) => {
                (*current_severity == Severity::Warning && severity == Severity::Error)
                    || code.number() < current.number()
            }
        };
        if replace {
            let detail = detail_for_rule(answer, code).unwrap_or_default();
            selected = Some((code, severity, detail));
        }
    }
    let (code, severity, detail) = selected?;
    let detail = if detail.is_empty() {
        facts.notes.join("; ")
    } else {
        detail
    };
    let verdict = if severity == Severity::Error {
        "is not available"
    } else {
        "is conditionally available"
    };
    Some(Diagnostic::new(
        code,
        severity,
        range,
        format!("`{name}` {verdict} in the current project: {detail}"),
    ))
}

/// Whether the device dimension is already covered by a recognised
/// suppression/probe.
///
/// `@SuppressWarnings("SYSCAP")` only suppresses a **SysCap** restriction; a
/// model/reservation/system-API restriction is a different dimension and keeps
/// reporting. A `canIUse` probe covers exactly the devices whose restriction is
/// the guarded SysCap (`DeviceSupport::Guarded`); an unguarded unsupported
/// device in the same set is still reported.
fn device_restriction_is_suppressed(answer: &DeclarationApplicability) -> bool {
    let outcomes = &answer.devices.outcomes;
    let syscap_only = outcomes.iter().all(|outcome| {
        matches!(
            &outcome.support,
            DeviceSupport::Available { .. }
                | DeviceSupport::Unavailable(Unsupported::SysCapMissing { .. })
                | DeviceSupport::Guarded(Unsupported::SysCapMissing { .. })
        )
    });
    if answer.protection.syscap_suppressed && syscap_only {
        return true;
    }
    let guarded_syscap = !answer.protection.capability_guarded.is_empty();
    guarded_syscap
        && outcomes.iter().all(|outcome| match &outcome.support {
            DeviceSupport::Available { .. } => true,
            DeviceSupport::Guarded(Unsupported::SysCapMissing { capability, .. }) => answer
                .protection
                .capability_guarded
                .contains(capability.as_str()),
            _ => false,
        })
}

fn rule_for(
    answer: &DeclarationApplicability,
    verdict: CandidateVerdict,
) -> Option<(DiagnosticCode, Severity)> {
    match verdict {
        CandidateVerdict::Excluded => match answer.verdict {
            ApplicabilityVerdict::NotAvailable | ApplicabilityVerdict::Conditional => {}
            _ => return None,
        },
        CandidateVerdict::Conditional => {
            if answer.verdict != ApplicabilityVerdict::Conditional {
                return None;
            }
        }
        _ => return None,
    }
    if matches!(answer.compile, CompileBoundary::Excluded { .. }) {
        return Some((
            DiagnosticCode::ApplicabilityCompileExcluded,
            Severity::Error,
        ));
    }
    match &answer.atomic_service.compile {
        AtomicServiceEligibility::NotSupported(_)
        | AtomicServiceEligibility::SupportedSince { .. } => {
            return Some((DiagnosticCode::ApplicabilityAtomicService, Severity::Error));
        }
        _ => {}
    }
    if !device_restriction_is_suppressed(answer) {
        match answer.devices.aggregate {
            DeviceAggregate::None => {
                return Some((DiagnosticCode::ApplicabilityDevice, Severity::Error));
            }
            DeviceAggregate::Partial => {
                return Some((DiagnosticCode::ApplicabilityDevice, Severity::Warning));
            }
            _ => {}
        }
    }
    match &answer.compatibility {
        // A recognised version guard or an in-scope `@SuppressWarnings`
        // suppresses the vendor's own compatibility report, so this layer does
        // not re-report what the pinned checker already accepted.
        CompatibilityRisk::Risk {
            severity,
            guarded,
            suppressed,
            ..
        } if *guarded || *suppressed => None,
        CompatibilityRisk::Risk { severity, .. } => {
            let severity = match severity {
                crate::analysis::sdk_surface::CompatibilitySeverity::Warning => Severity::Warning,
                crate::analysis::sdk_surface::CompatibilitySeverity::Error => Severity::Error,
            };
            Some((DiagnosticCode::ApplicabilityCompatibility, severity))
        }
        _ => {
            if matches!(
                answer.atomic_service.compatible,
                Some(
                    AtomicServiceEligibility::SupportedSince { .. }
                        | AtomicServiceEligibility::NotSupported(_)
                )
            ) {
                Some((
                    DiagnosticCode::ApplicabilityAtomicService,
                    Severity::Warning,
                ))
            } else {
                None
            }
        }
    }
}

/// The reasons belonging to the selected rule, so an 8001 message does not
/// carry the declaration's compatibility or device notes.
fn detail_for_rule(answer: &DeclarationApplicability, code: DiagnosticCode) -> Option<String> {
    use crate::analysis::sdk_surface::ApplicabilityReason;
    let wanted = |reason: &ApplicabilityReason| match code {
        DiagnosticCode::ApplicabilityCompileExcluded => matches!(
            reason,
            ApplicabilityReason::CompileExcluded { .. } | ApplicabilityReason::CompileUnknown(_)
        ),
        DiagnosticCode::ApplicabilityCompatibility => matches!(
            reason,
            ApplicabilityReason::CompatibilityRisk { .. }
                | ApplicabilityReason::CompatibilityUnknown(_)
        ),
        DiagnosticCode::ApplicabilityDevice => matches!(
            reason,
            ApplicabilityReason::DeviceUnsupported { .. }
                | ApplicabilityReason::DeviceUnknown { .. }
                | ApplicabilityReason::DeviceGuarded { .. }
                | ApplicabilityReason::NoSelectedDevices
        ),
        DiagnosticCode::ApplicabilityAtomicService => matches!(
            reason,
            ApplicabilityReason::AtomicServiceNotSupported(_)
                | ApplicabilityReason::AtomicServiceSupportedSince { .. }
                | ApplicabilityReason::AtomicServiceUnknown(_)
                | ApplicabilityReason::AtomicServiceRuntimeRisk { .. }
        ),
        _ => false,
    };
    let filtered: Vec<_> = answer
        .reasons
        .iter()
        .filter(|reason| wanted(reason))
        .cloned()
        .collect();
    if filtered.is_empty() {
        return None;
    }
    let projection = DeclarationApplicability {
        reasons: filtered,
        ..answer.clone()
    };
    let lines = crate::analysis::applicability::reason_lines(&projection);
    (!lines.is_empty()).then(|| lines.join("; "))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tokens(kinds: impl IntoIterator<Item = TokenKind>) -> Vec<Token> {
        kinds
            .into_iter()
            .enumerate()
            .map(|(index, kind)| Token {
                kind,
                range: TextRange::empty((index as u32).into()),
            })
            .collect()
    }

    #[test]
    fn delimiter_pairs_handles_mixed_and_deep_nesting_in_one_pass() {
        let mixed = tokens([
            TokenKind::LParen,
            TokenKind::LBracket,
            TokenKind::LBrace,
            TokenKind::RBrace,
            TokenKind::RBracket,
            TokenKind::RParen,
        ]);
        assert_eq!(
            delimiter_pairs(&mixed),
            HashMap::from([(0, 5), (1, 4), (2, 3)])
        );

        let depth = 4_096usize;
        let deep = tokens(
            (0..depth)
                .map(|_| TokenKind::LParen)
                .chain((0..depth).map(|_| TokenKind::RParen)),
        );
        let pairs = delimiter_pairs(&deep);
        assert_eq!(pairs.len(), depth);
        assert_eq!(pairs.get(&0), Some(&(depth * 2 - 1)));
        assert_eq!(pairs.get(&(depth - 1)), Some(&depth));
    }
}
