//! Automatic-import quickfix (`textDocument/codeAction`) over the shared import
//! catalog and edit planner (gap plan task N6-b; design §15 M3).
//!
//! Standard LSP 3.17 only: the capability declares `quickfix`, the request is
//! answered with literal [`lsp_types::CodeAction`]s carrying a plain
//! `WorkspaceEdit`, and nothing is deferred to `codeAction/resolve` (no
//! `data`, no command, no `aceProject/*` method or DevEco-private field).
//!
//! The import action targets an identifier under the caret that the
//! binder does not resolve in the caret's scope, and that the import catalog
//! publishes from some module the caret file can import from, becomes
//! `import { name } from '<specifier>'` (or `import name from '<specifier>'`
//! for a `default` export, and a merge into an existing clause when the module
//! is already imported).
//!
//! # One candidate set and one planner with completion
//!
//! The candidates come from [`crate::analysis::imports`] — the same
//! [`ImportCatalog`] the completion request reads — and the edit text comes
//! from [`crate::analysis::imports::import_edit`], the same planner an accepted
//! auto-import completion runs. A quickfix and a completion for one name
//! therefore spell the same specifier and insert byte-identical text; they
//! differ only in that a completion replaces the identifier and a quickfix
//! leaves it alone.
//!
//! Honest scope, by construction:
//!
//! * **No guessing.** One action per verified candidate, in rank order; there
//!   is no "best" pick and `isPreferred` is set only when a single candidate
//!   exists.
//! * **No unverifiable edit.** A specifier is computed from the caret file to
//!   the candidate module (the public SDK/package specifier for an entry, a
//!   relative path otherwise) and is only offered when the *same* resolver the
//!   rest of the server uses resolves it back to that target.
//! * **No duplicates.** The name must be unbound, and the planner refuses an
//!   edit whose exported name is already pulled from that specifier.
//! * **Explicit completeness.** A catalog coverage gap does not suppress the
//!   verified actions that exist, but the answer is never presented as "there
//!   is nothing to import" when the candidate set was not fully observed: the
//!   gaps are carried in the action titles' ordering only in the sense that no
//!   action is invented from them, and [`ImportEditResult`] plus the catalog's
//!   ledger are what a test or a trace reads.
//!
//! Precision limits: the caret must sit on a plain identifier use. Comments,
//! strings, template text, keywords, reserved private names, member positions
//! (`x.name`), object-literal keys and type-member names answer with the empty
//! array. Whether a diagnostic covers the caret is not consulted (the pipeline
//! emits no unresolved-name diagnostic), so the action is available from the
//! binder state alone.
//!
//! # SDK exception quickfix
//!
//! The same request answers the SDK-exception warnings
//! (`DiagnosticCode::SdkExceptionUnhandled`, published as code `addTryCatch`):
//! the enclosing call statement is wrapped in a versioned try/catch that
//! rethrows the original error, and a statement already carrying an edit is
//! not offered twice. Only a statement directly under a block or the source
//! file is wrapped — an initializer, `return` or `switch` clause carries the
//! warning without this action.
//!
//! For TS 6133 on a write-only private member, the request also answers the
//! reference removal: the declaration and each complete write statement for
//! the member's shared symbol identity are deleted. A write whose membership is
//! unresolved, belongs to another receiver or side, or is embedded in a wider
//! expression refuses the action instead of widening the edit to unrelated
//! syntax.

use std::collections::HashSet;

use super::caret;
use super::completion::{candidate_visibility, parsed_items, span_contains};
use super::lsp_projection::{to_lsp_position, to_lsp_range};
use super::request::RequestContext;
use super::resolver::visible_symbols;
use crate::analysis::imports::context::ImportNameContext;
use crate::analysis::imports::{
    CandidateQuery, FormFilter, ImportCandidate, ImportEditResult, ImportRequest, import_edit,
    select_candidates,
};
use crate::analysis::module_graph::LoadedModule;
use crate::analysis::snapshot::AnalysisSnapshot;
use crate::analysis::syntax_role::is_write_only_target;
use crate::features::navigation::OccurrenceScope;
use crate::syntax::ast::{Item, ItemKind};
use crate::syntax::{Token, TokenKind};
use crate::text::{Document, TextRange};

/// Which reference quickfix a diagnostic belongs to: the synchronous throw
/// wraps a statement in `try`/`catch`, the asynchronous rejection continues the
/// call with `.catch(…)`.
#[derive(Clone, Copy, PartialEq, Eq)]
enum ExceptionKind {
    Sync,
    Async,
}

fn exception_kind(diagnostic: &lsp_types::Diagnostic) -> Option<ExceptionKind> {
    match &diagnostic.code {
        Some(lsp_types::NumberOrString::String(code)) if code == "addTryCatch" => {
            Some(ExceptionKind::Sync)
        }
        Some(lsp_types::NumberOrString::String(code)) if code == "addAsyncCatch" => {
            Some(ExceptionKind::Async)
        }
        _ => None,
    }
}

pub(crate) fn exception_code_actions(
    snapshot: &AnalysisSnapshot,
    params: &lsp_types::CodeActionParams,
) -> Vec<lsp_types::CodeAction> {
    let is_exception = |diagnostic: &lsp_types::Diagnostic| {
        exception_kind(diagnostic).is_some()
            && diagnostic.range.start <= params.range.end
            && params.range.start <= diagnostic.range.end
    };
    if !requests_quickfix(params.context.only.as_deref())
        || !params.context.diagnostics.iter().any(is_exception)
    {
        return Vec::new();
    }
    let uri = params.text_document.uri.as_str();
    let (Some(doc), Some(parsed)) = (snapshot.document(uri), snapshot.parse_uri(uri)) else {
        return Vec::new();
    };
    let (_, current) = super::diagnostics::document_diagnostics(snapshot, uri, None);
    let text = doc.text();
    let eol = if text.contains("\r\n") { "\r\n" } else { "\n" };
    let versioned = |edit: lsp_types::TextEdit| lsp_types::WorkspaceEdit {
        document_changes: Some(lsp_types::DocumentChanges::Edits(vec![
            lsp_types::TextDocumentEdit {
                text_document: lsp_types::OptionalVersionedTextDocumentIdentifier {
                    uri: params.text_document.uri.clone(),
                    version: Some(doc.version()),
                },
                edits: vec![lsp_types::OneOf::Left(edit)],
            },
        ])),
        ..lsp_types::WorkspaceEdit::default()
    };
    let mut offered = HashSet::new();
    current
        .into_iter()
        .filter(is_exception)
        .filter(|diagnostic| {
            params.context.diagnostics.iter().any(|requested| {
                requested.code == diagnostic.code && requested.range == diagnostic.range
            })
        })
        .filter_map(|diagnostic| {
            let kind = exception_kind(&diagnostic)?;
            let start = caret::offset(doc, diagnostic.range.start);
            let (title, edit) = match kind {
                ExceptionKind::Sync => {
                    let statement = enclosing_expression_statement(&parsed.output.green, start)?;
                    if !offered.insert(statement) {
                        return None;
                    }
                    let start = usize::from(statement.start());
                    let end = usize::from(statement.end());
                    let raw = text.get(start..end)?;
                    let content = raw.trim_end();
                    let line_start = text[..start].rfind('\n').map_or(0, |line| line + 1);
                    let indent = &text[line_start..start];
                    let indent = if indent.chars().all(|ch| matches!(ch, ' ' | '\t')) {
                        indent
                    } else {
                        ""
                    };
                    // ArkTS's `arkts-limited-throw` rejects a bare `throw
                    // error`: a catch clause's parameter is not statically an
                    // `Error`, so the continuation the language accepts is
                    // `throw error as Error` (verified against a real
                    // `assembleApp` compile).
                    let replacement = format!(
                        "try {{{eol}{indent}  {content}{eol}{indent}}} catch (error) {{{eol}{indent}  throw error as Error;{eol}{indent}}}"
                    );
                    (
                        "Wrap with try/catch",
                        lsp_types::TextEdit {
                            range: to_lsp_range(
                                doc,
                                TextRange::new(
                                    statement.start(),
                                    (start + content.len()).try_into().ok()?,
                                ),
                            ),
                            new_text: replacement,
                        },
                    )
                }
                ExceptionKind::Async => {
                    let call_end = enclosing_call_end(&parsed.output.green, start)?;
                    if !offered.insert(TextRange::new(call_end, call_end)) {
                        return None;
                    }
                    let end = usize::from(call_end);
                    let line_start = text[..end].rfind('\n').map_or(0, |line| line + 1);
                    let indent = &text[line_start..end];
                    let indent = if indent.chars().all(|ch| matches!(ch, ' ' | '\t')) {
                        indent
                    } else {
                        ""
                    };
                    let replacement = format!(
                        ".catch(() => {{{eol}{indent}  // TODO: Implement error handling.{eol}{indent}}})"
                    );
                    (
                        "Add catch Block",
                        lsp_types::TextEdit {
                            range: to_lsp_range(doc, TextRange::new(call_end, call_end)),
                            new_text: replacement,
                        },
                    )
                }
            };
            Some(lsp_types::CodeAction {
                title: title.to_owned(),
                kind: Some(lsp_types::CodeActionKind::QUICKFIX),
                diagnostics: Some(vec![diagnostic]),
                edit: Some(versioned(edit)),
                ..lsp_types::CodeAction::default()
            })
        })
        .collect()
}

/// The reference 6133 quickfix for an unused private member.
///
/// The diagnostic proves that every proven member occurrence in its declaring
/// class or struct is a write. The action removes the declaration and an
/// assignment statement only when the occurrence is that statement's sole
/// assignment target. A reference in a broader expression or a declaration
/// which shares a line with other syntax refuses the action because deleting
/// whole lines would then change unrelated code.
pub(crate) fn unused_member_code_actions(
    snapshot: &AnalysisSnapshot,
    params: &lsp_types::CodeActionParams,
) -> Vec<lsp_types::CodeAction> {
    let is_unused_member = |diagnostic: &lsp_types::Diagnostic| {
        matches!(
            diagnostic.code,
            Some(lsp_types::NumberOrString::Number(6133))
        ) && diagnostic
            .message
            .contains("is declared but its value is never read")
            && diagnostic.range.start <= params.range.end
            && params.range.start <= diagnostic.range.end
    };
    if !requests_quickfix(params.context.only.as_deref())
        || !params.context.diagnostics.iter().any(is_unused_member)
    {
        return Vec::new();
    }
    let uri = params.text_document.uri.as_str();
    let (Some(doc), Some(parsed)) = (snapshot.document(uri), snapshot.parse_uri(uri)) else {
        return Vec::new();
    };
    let text = doc.text();
    let (_, current) = super::diagnostics::document_diagnostics(snapshot, uri, None);
    current
        .into_iter()
        .filter(is_unused_member)
        .filter(|diagnostic| {
            params.context.diagnostics.iter().any(|requested| {
                requested.code == diagnostic.code && requested.range == diagnostic.range
            })
        })
        .filter_map(|diagnostic| {
            let offset = caret::offset(doc, diagnostic.range.start);
            let (declaration, _) = find_private_member(&parsed.output.module.items, offset, text)?;
            let declaration_position = to_lsp_position(doc, declaration.name_range?.start());
            let context = RequestContext::new(snapshot);
            let navigation = context.navigation();
            let anchor = navigation.anchor(uri, declaration_position)?;
            let (declaration_path, declaration_identity) =
                navigation.anchor_declaration_identity(&anchor)?;
            if declaration_path != anchor.file.path
                || declaration_identity != declaration.name_range?
                || navigation.first_unprovable_member_use(&anchor).is_some()
            {
                return None;
            }
            let mut edits = vec![whole_line_edit(doc, text, declaration.range)?];
            let mut covered = HashSet::new();
            let mut unmodeled = false;
            let occurrences = navigation.occurrences_in(
                &anchor,
                false,
                OccurrenceScope::Document(&anchor.file.path),
            );
            for occurrence in occurrences {
                if !is_write_only_target(&parsed.output.green, occurrence.range) {
                    unmodeled = true;
                    break;
                }
                let Some(statement) =
                    enclosing_assignment_statement(&parsed.output.green, occurrence.range)
                else {
                    unmodeled = true;
                    break;
                };
                if !covered.insert(statement) {
                    continue;
                }
                match whole_line_edit(doc, text, statement) {
                    Some(edit) => edits.push(edit),
                    None => {
                        unmodeled = true;
                        break;
                    }
                }
            }
            if unmodeled {
                return None;
            }
            edits.sort_by(|left, right| {
                left.range
                    .start
                    .line
                    .cmp(&right.range.start.line)
                    .then_with(|| left.range.start.character.cmp(&right.range.start.character))
            });
            edits.dedup_by(|left, right| {
                left.range == right.range && left.new_text == right.new_text
            });
            let name = declaration.name.as_deref().unwrap_or_default();
            let changed = vec![(params.text_document.uri.clone(), edits)];
            Some(lsp_types::CodeAction {
                title: format!("Remove unused declaration for: '{name}'"),
                kind: Some(lsp_types::CodeActionKind::QUICKFIX),
                diagnostics: Some(vec![diagnostic]),
                edit: Some(lsp_types::WorkspaceEdit {
                    changes: Some(changed.into_iter().collect()),
                    ..lsp_types::WorkspaceEdit::default()
                }),
                ..lsp_types::CodeAction::default()
            })
        })
        .collect()
}

/// Find the private declaration whose name token contains `offset`, together
/// with its declaring class or struct.
fn find_private_member<'a>(
    items: &'a [Item],
    offset: crate::text::TextPosition,
    text: &str,
) -> Option<(&'a Item, &'a Item)> {
    for owner in items
        .iter()
        .filter(|item| matches!(item.kind, ItemKind::Class | ItemKind::Struct))
    {
        for member in &owner.members {
            if member
                .name_range
                .is_some_and(|range| range.contains(offset))
                && member
                    .name_range
                    .is_some_and(|name_range| private_modifier(owner, member, name_range, text))
            {
                return Some((member, owner));
            }
        }
        if let Some(found) = find_private_member(&owner.members, offset, text) {
            return Some(found);
        }
    }
    None
}

/// Decorated members are owned by their framework read semantics, so they are
/// not eligible even when their ordinary occurrences look write-only.
fn private_modifier(owner: &Item, member: &Item, name_range: TextRange, text: &str) -> bool {
    let prefix = text
        .get(usize::from(member.range.start())..usize::from(name_range.start()))
        .unwrap_or_default();
    member.range.start() >= owner.range.start()
        && member.range.end() <= owner.range.end()
        && member.decorators.is_empty()
        && prefix.split_whitespace().any(|word| word == "private")
}

/// Delete one token range only when it occupies complete source lines.
fn whole_line_edit(doc: &Document, text: &str, range: TextRange) -> Option<lsp_types::TextEdit> {
    let start = usize::from(range.start());
    let end = usize::from(range.end());
    let line_start = text.get(..start)?.rfind('\n').map_or(0, |line| line + 1);
    if !text
        .get(line_start..start)?
        .chars()
        .all(char::is_whitespace)
    {
        return None;
    }
    let line_end = text
        .get(end..)?
        .find('\n')
        .map_or(text.len(), |line| end + line + 1);
    let content_end = line_end
        .checked_sub(usize::from(
            text.as_bytes().get(line_end - 1) == Some(&b'\n'),
        ))
        .unwrap_or(end);
    if !text.get(end..content_end)?.chars().all(char::is_whitespace) {
        return None;
    }
    Some(lsp_types::TextEdit {
        range: to_lsp_range(
            doc,
            TextRange::new(line_start.try_into().ok()?, line_end.try_into().ok()?),
        ),
        new_text: String::new(),
    })
}

/// The end of the innermost call expression containing `at`.
///
/// The anchored diagnostic sits on the callee name token, so the innermost
/// enclosing `CallExpression` is the call whose result the `.catch(…)`
/// continuation belongs to. `None` when the token is not inside a call.
pub(crate) fn enclosing_call_end(
    root: &crate::syntax::GreenNode,
    at: crate::text::TextPosition,
) -> Option<crate::text::TextPosition> {
    use crate::syntax::SyntaxKind;
    use crate::syntax::tree::{child_nodes, children_with_ranges};

    let mut node = root.clone();
    let mut offset = crate::text::TextPosition::default();
    let mut found = None;
    loop {
        let Some((child, start, range)) = child_nodes(&children_with_ranges(&node, offset))
            .into_iter()
            .find(|(_, _, range)| range.contains(at))
        else {
            return found;
        };
        if child.kind() == SyntaxKind::CallExpression {
            found = Some(range.end());
        }
        node = child;
        offset = start;
    }
}

fn enclosing_expression_statement(
    root: &crate::syntax::GreenNode,
    at: crate::text::TextPosition,
) -> Option<TextRange> {
    use crate::syntax::SyntaxKind;
    use crate::syntax::tree::{child_nodes, children_with_ranges, first_significant_token};

    let mut node = root.clone();
    let mut offset = crate::text::TextPosition::default();
    let mut found = None;
    loop {
        let Some((child, start, range)) = child_nodes(&children_with_ranges(&node, offset))
            .into_iter()
            .find(|(_, _, range)| range.contains(at))
        else {
            return found;
        };
        // A statement is wrappable when its enclosing node is a braced body.
        // Function/method bodies carry their statements directly (the CST has
        // no BlockStatement node there), so `FunctionDeclaration` is a body
        // container exactly like `BlockStatement`; without it the quickfix
        // never applied to a call written in a function or component method,
        // which is where real ArkTS code puts its statements.
        if child.kind() == SyntaxKind::ExpressionStatement
            && matches!(
                node.kind(),
                SyntaxKind::BlockStatement
                    | SyntaxKind::SourceFile
                    | SyntaxKind::FunctionDeclaration
            )
        {
            let (_, first) = first_significant_token(&child, start)?;
            found = Some(TextRange::new(first.start(), range.end()));
        }
        node = child;
        offset = start;
    }
}

fn enclosing_assignment_statement(
    root: &crate::syntax::GreenNode,
    occurrence: TextRange,
) -> Option<TextRange> {
    use crate::syntax::SyntaxKind;
    use crate::syntax::tree::{child_nodes, children_with_ranges, first_significant_token};

    let mut node = root.clone();
    let mut offset = crate::text::TextPosition::default();
    let mut found = None;
    loop {
        let Some((child, start, range)) = child_nodes(&children_with_ranges(&node, offset))
            .into_iter()
            .find(|(_, _, range)| range.contains(occurrence.start()))
        else {
            return found;
        };
        if child.kind() == SyntaxKind::ExpressionStatement
            && matches!(
                node.kind(),
                SyntaxKind::BlockStatement
                    | SyntaxKind::SourceFile
                    | SyntaxKind::FunctionDeclaration
            )
            && child_nodes(&children_with_ranges(&child, start))
                .into_iter()
                .next()
                .is_some_and(|(expression, expression_start, _)| {
                    expression.kind() == SyntaxKind::AssignmentExpression
                        && assignment_target_contains(&expression, expression_start, occurrence)
                        && assignment_expression_count(&expression) == 1
                })
        {
            let (_, first) = first_significant_token(&child, start)?;
            found = Some(TextRange::new(first.start(), range.end()));
        }
        node = child;
        offset = start;
    }
}

fn assignment_target_contains(
    assignment: &crate::syntax::GreenNode,
    start: crate::text::TextPosition,
    occurrence: TextRange,
) -> bool {
    use crate::syntax::GreenElement;
    use crate::syntax::tree::children_with_ranges;

    let Some(operator) = children_with_ranges(assignment, start)
        .into_iter()
        .find_map(|(child, range)| match child {
            GreenElement::Token(token) if token.text() == "=" => Some(range.start()),
            _ => None,
        })
    else {
        return false;
    };
    start <= occurrence.start() && occurrence.end() <= operator
}

fn assignment_expression_count(root: &crate::syntax::GreenNode) -> usize {
    use crate::syntax::{GreenElement, SyntaxKind};

    let mut count = 0;
    let mut stack = vec![root.clone()];
    while let Some(node) = stack.pop() {
        if node.kind() == SyntaxKind::AssignmentExpression {
            count += 1;
        }
        stack.extend(node.children().into_iter().filter_map(|child| match child {
            GreenElement::Node(node) => Some(node),
            GreenElement::Token(_) => None,
        }));
    }
    count
}

/// The largest number of quickfixes one request returns. A cap that drops a
/// candidate is not hidden: the action list is a menu, not a completeness
/// claim, and the catalog's own ledger carries the gap.
pub const MAX_IMPORT_ACTIONS: usize = 64;

/// `textDocument/codeAction` for `uri`: the automatic-import quickfixes for
/// the identifier at `range.start` (the code action request carries a
/// selection, and the caret — the selection's start — is the position every
/// editor means), ordered by module specifier. Empty when nothing applies;
/// never an error.
pub fn code_actions(
    snapshot: &AnalysisSnapshot,
    uri: &str,
    range: lsp_types::Range,
    only: Option<&[lsp_types::CodeActionKind]>,
) -> Vec<lsp_types::CodeAction> {
    if !requests_quickfix(only) {
        return Vec::new();
    }
    let Some(doc) = snapshot.document(uri) else {
        return Vec::new();
    };
    let text = doc.text();
    // One request context: the caret and the member check share one lex of this
    // document, and the catalog below shares the navigation core's single
    // module graph.
    let context = RequestContext::new(snapshot);
    let caret = context.caret(doc, range.start);
    let Some(identifier) = caret.identifier() else {
        return Vec::new();
    };
    if !ImportNameContext::at(caret.tokens(), identifier.range).allows(
        snapshot.sdk.ambient_index(),
        context.graph(),
        &identifier.text,
    ) {
        return Vec::new();
    }
    let position = caret.offset();
    let items = parsed_items(snapshot, uri, text);
    let offset = u32::from(position) as usize;
    // Inside an import/export clause the identifier is a clause name, not a
    // use: an import must never be inserted for it.
    if items.iter().any(|item| {
        matches!(item.kind, ItemKind::Import | ItemKind::Export)
            && span_contains(item.range, offset)
    }) {
        return Vec::new();
    }
    if member_position(caret.tokens(), identifier.range) {
        return Vec::new();
    }
    let graph = context.graph();
    let Some(main) = graph.load_uri(uri) else {
        return Vec::new();
    };
    // A bound name has nothing to import: the caret's scope already resolves
    // it (declarations, parameters, and import bindings alike).
    if visible_symbols(&main.scope, position)
        .iter()
        .any(|symbol| symbol.name == identifier.text)
    {
        return Vec::new();
    }
    let catalog = snapshot.import_catalog();
    let taken = file_bound_names(&main);
    // No name is excluded here: the scope check above already refused every
    // name the caret's scope binds, and the identifier under the caret is
    // precisely the one that is *not* bound (that is what makes it a
    // candidate). The local-name collision the planner guards against is a
    // different question, and `taken` is what answers it.
    let exclude: HashSet<String> = HashSet::new();
    let plan = snapshot.dependency_plan();
    let visibility = candidate_visibility(plan, &snapshot.project, &main.path);
    let query = CandidateQuery {
        prefix: &identifier.text,
        // The caret's own symbol space comes from the CST the same way
        // completion reads it: a type annotation position cannot take a value
        // declaration, and vice versa.
        namespace: Some(main.namespaces.namespace_at(position)),
        exclude: &exclude,
        targets: None,
        forms: FormFilter::Any,
        cap: MAX_IMPORT_ACTIONS,
        visibility,
    };
    let outcome = select_candidates(&catalog, graph, &main, &query);
    let mut planned: Vec<PlannedAction> = Vec::new();
    for candidate in outcome.items {
        if candidate.local_name != identifier.text {
            // A candidate whose local name differs only because an alias was
            // necessary is not what the caret spells; the exact-name candidates
            // are the ones this quickfix can safely offer.
            continue;
        }
        let request = ImportRequest {
            specifier: candidate.specifier.clone(),
            exported_name: candidate.exported_name.clone(),
            local_name: candidate.local_name.clone(),
            form: candidate.form,
        };
        let plan = import_edit(text, &items, &main.tree, &request, &taken);
        match plan.result {
            ImportEditResult::Added | ImportEditResult::Merged => {}
            ImportEditResult::AlreadyImported { .. } | ImportEditResult::LocalConflict { .. } => {
                continue;
            }
        }
        if plan.aliased || plan.local_name != identifier.text {
            continue;
        }
        let Some(edit) = plan.edits.first().cloned() else {
            continue;
        };
        // The action must not edit the identifier it was requested on: an edit
        // that overlaps the caret's own token is not this feature's to make.
        if ranges_intersect(edit.range, identifier.range) {
            continue;
        }
        planned.push(PlannedAction {
            specifier: candidate.specifier.clone(),
            merged: plan.result == ImportEditResult::Merged,
            candidate,
            edit,
        });
    }
    planned.sort_by(|left, right| {
        left.specifier.cmp(&right.specifier).then_with(|| {
            left.candidate
                .exported_name
                .cmp(&right.candidate.exported_name)
        })
    });
    planned.dedup_by(|left, right| {
        left.specifier == right.specifier
            && left.candidate.exported_name == right.candidate.exported_name
    });
    let preferred = planned.len() == 1;
    planned
        .iter()
        .filter_map(|planned| action(uri, doc, planned, preferred))
        .collect()
}

/// One planned quickfix: the candidate, the specifier and the planner's own
/// edit (so the action's range is the plan's, never a re-derivation).
struct PlannedAction {
    specifier: String,
    candidate: ImportCandidate,
    edit: crate::analysis::imports::PlannedEdit,
    merged: bool,
}

/// Every name the file binds at module scope; the planner reads it to decide
/// whether the requested local name needs an alias.
fn file_bound_names(main: &LoadedModule) -> HashSet<String> {
    visible_symbols(&main.scope, crate::text::TextPosition::default())
        .iter()
        .map(|symbol| symbol.name.clone())
        .collect()
}

/// Whether two byte ranges intersect. An empty range intersects a span that
/// strictly contains it.
fn ranges_intersect(left: TextRange, right: TextRange) -> bool {
    let left_start = u32::from(left.start());
    let left_end = u32::from(left.end());
    let right_start = u32::from(right.start());
    let right_end = u32::from(right.end());
    if left_start == left_end {
        return right_start <= left_start && left_start < right_end;
    }
    if right_start == right_end {
        return left_start <= right_start && right_start < left_end;
    }
    left_start < right_end && right_start < left_end
}

/// Whether the request's `only` filter admits quickfix actions. LSP kinds are
/// hierarchical (a client filters out everything it did not ask for), so a
/// request for a kind that `quickfix` extends — the empty base kind, or
/// `quickfix` itself — admits this action, while an unrelated or narrower
/// kind does not. A missing or empty filter asks for everything.
fn requests_quickfix(only: Option<&[lsp_types::CodeActionKind]>) -> bool {
    match only {
        None | Some([]) => true,
        Some(kinds) => kinds.iter().any(|kind| {
            lsp_types::CodeActionKind::QUICKFIX
                .as_str()
                .starts_with(kind.as_str())
        }),
    }
}

/// Whether the identifier sits after a `.`/`?.`: a member name belongs to its
/// receiver, not to the module scope, so no import is offered there.
fn member_position(tokens: &[Token], range: TextRange) -> bool {
    let Some(index) = tokens.iter().position(|token| token.range == range) else {
        return false;
    };
    index > 0
        && matches!(
            tokens[index - 1].kind,
            TokenKind::Dot | TokenKind::QuestionDot
        )
}

/// The action title: what the quickfix will insert.
fn action_title(candidate: &ImportCandidate, specifier: &str, merged: bool) -> String {
    let verb = if merged { "Add" } else { "Import" };
    if candidate.form.is_default() {
        format!(
            "{verb} default export '{}' from '{specifier}'",
            candidate.local_name
        )
    } else {
        format!("{verb} '{}' from '{specifier}'", candidate.exported_name)
    }
}

/// One planned action as a literal code action: a plain `WorkspaceEdit` on the
/// caret document, no command, no `data` (nothing to resolve), and
/// `isPreferred` only for a unique candidate.
fn action(
    uri: &str,
    doc: &Document,
    planned: &PlannedAction,
    preferred: bool,
) -> Option<lsp_types::CodeAction> {
    let edit = lsp_types::TextEdit {
        range: to_lsp_range(doc, planned.edit.range),
        new_text: planned.edit.new_text.clone(),
    };
    // One edited document. `Uri` has interior mutability, so the map is built
    // by collection rather than by `insert` (the rename convention).
    let changed = vec![(uri.parse::<lsp_types::Uri>().ok()?, vec![edit])];
    Some(lsp_types::CodeAction {
        title: action_title(&planned.candidate, &planned.specifier, planned.merged),
        kind: Some(lsp_types::CodeActionKind::QUICKFIX),
        diagnostics: None,
        edit: Some(lsp_types::WorkspaceEdit {
            changes: Some(changed.into_iter().collect()),
            ..lsp_types::WorkspaceEdit::default()
        }),
        command: None,
        is_preferred: preferred.then_some(true),
        disabled: None,
        data: None,
    })
}
