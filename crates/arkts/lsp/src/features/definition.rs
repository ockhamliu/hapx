//! Go-to-definition (`textDocument/definition`) over the module graph
//! (design §10.1, gap plan task N1).
//!
//! The identifier at the requested position resolves through the shared
//! navigation core ([`super::navigation`]): same-file declarations resolve
//! in-file (a local declaration shadows an import binding of the same
//! name), and an import binding resolves across files to the exported
//! declaration's location — relative specifiers, `oh_modules` package
//! names, and re-export chains included. Both tokens of an aliased binding
//! (`import { a as b }`) navigate to the same remote declaration: the alias
//! token and the imported-name token alike. An import whose module or export
//! name does not resolve falls back to the binding token in the import
//! statement (the pre-N1 behavior); unresolved positions answer an empty
//! list and the server responds `null`, never an error.
//!
//! A name declared more than once in one scope is *one* symbol
//! ([`crate::analysis::symbol::Symbol::identity`]), and this feature answers
//! one location per declaration of the group: a same-scope `function`
//! overload group reports every signature and the implementation.
//!
//! That cardinality is **our deliberate superset, unverified against the LSP
//! reference**: the installed DevEco 26.0.0.461 ships no `standardIndex.js`, so
//! the r578 server's `textDocument/definition` cannot be observed. What the
//! shipped checker's `getDefinitionAtPosition` answers (probed r551) is *one*
//! location for the plain overload case — from an overload signature the
//! implementation, from a call the first signature — and the whole declaration
//! set only at export specifiers, type, and member anchors. [`definitions`] is
//! therefore the answer the server sends, and [`definition`] keeps the
//! single-location form for in-process callers (the earliest declaration).
//!
//! Ranges use the same UTF-16 convention as the other features: byte
//! ranges converted per file through that file's line index.
//!
//! A caret inside the **module specifier** of an `import`/`export … from`
//! clause (`import { X } from './EventHub'`, `import './side'`,
//! `export { X } from './x'`) names the module, not a symbol, and is answered
//! before the symbol anchor. Hover shares the module target reader, while
//! string-key navigation retains its independent meaning. The definition
//! location is the selected module's complete top-level source span, starting
//! at its first non-comment item. A namespace import and a named re-export of a
//! whole module use the same module-target answer.
//!
//! A caret inside a **JSDoc inline link** (`{@link ./@ohos.uri:uri}`) is the
//! same kind of question in different syntax: [`doc_link_definition`] reads the
//! shared inline-link model, asks
//! which **part** of the tag the caret is in ([`DocLinkIndex::part_at`]) and
//! answers from that part's resolution alone.
//!
//! # Why the reading order decides nothing
//!
//! The model is asked **after** the symbol anchor and before the empty answer,
//! and that ordering changes no answer either reader gives: the anchor is a
//! token reader, while an inline-link tag lives in a `/** … */` comment — trivia
//! no token reader reaches. Asking in that order also keeps the link model's
//! index build off the code path, so ordinary definition requests and the
//! module-load budgets `tests/features/navigation_scan_scope.rs` pins are
//! untouched.
//!
//! That disjointness is **no-fallback rule made structural**: an
//! unresolved, ambiguous or refused target answers the empty list — never a
//! same-named declaration of the commenting file — because nothing here reads a
//! *name* out of the comment text. The feature layer projects the shared
//! model's verdict; it decides none of its own.
//!
//! The part rules, from the model's own spans:
//!
//! * the **symbol part** (and the whole target of a bare `{@link name}`) jumps
//!   to the resolved declaration's name token; a dotted member spelling
//!   (`{@link mod:Ns.member}`) is one symbol part and jumps to the member;
//! * the **module part** of a `module:symbol` target jumps to the **file that
//!   carries the resolved declaration**, using the complete module-target span
//!   a module-name caret already uses. Both parts of one resolved link share
//!   one file, including a barrel whose symbol is a re-export;
//! * the **display label** of `{@link target|label}` navigates to the target's
//!   declaration — it is that link's text;
//! * the tag's own syntax (braces, `@`, the tag name, the `:`/`|` separators),
//!   a URL, a refused scheme and every unresolved or ambiguous symbol answer
//!   the empty list; a malformed tag is absent from the model altogether.
//!
//! [`DocLinkIndex::part_at`]: crate::analysis::doc_links::DocLinkIndex::part_at

use super::caret::offset;
use super::lsp_projection::to_lsp_location;
use super::navigation::{ModuleSpecifierTarget, module_specifier, module_target_range};
use super::request::RequestContext;
use crate::analysis::doc_links::DocLinkPart;
use crate::analysis::module_graph::LoadedModule;
use crate::analysis::snapshot::AnalysisSnapshot;
use crate::text::TextRange;

/// `textDocument/definition` for `uri`: every declaration location of the
/// identifier at `position`, in declaration order — one per declaration of a
/// merged declaration group, exactly one for an independent symbol. Empty when
/// the position is not on a navigable identifier or the name has no declaration
/// (the server then answers `null`).
///
/// A position inside an import/export **module specifier** answers the target
/// module's complete top-level span; a specifier the resolver does not select
/// answers the empty list, never a symbol of the importing file. A
/// position inside a JSDoc **inline-link tag** — which the token anchor never
/// answers, being comment trivia — answers from the shared doc-link model alone
/// (see [`doc_link_definition`]).
pub fn definitions(
    snapshot: &AnalysisSnapshot,
    uri: &str,
    position: lsp_types::Position,
) -> Vec<lsp_types::Location> {
    // One request context: the anchor and the locations it answers come from
    // the same navigation core, whose module graph this request owns.
    let context = RequestContext::new(snapshot);
    let navigation = context.navigation();
    match navigation.module_specifier_target(uri, position) {
        ModuleSpecifierTarget::Resolved { module, range } => {
            return vec![to_lsp_location(&module.document, &module.uri, range)];
        }
        ModuleSpecifierTarget::Unresolved => return Vec::new(),
        ModuleSpecifierTarget::NotASpecifier => {}
    }
    if let Some(module) = navigation.re_export_module_target_at(uri, position) {
        return vec![to_lsp_location(
            &module.document,
            &module.uri,
            module_target_range(&module),
        )];
    }
    if let Some(locations) = local_export_alias_definition(&context, uri, position) {
        return locations;
    }
    let contextual_key = navigation.contextual_object_key_definition(uri, position);
    if !contextual_key.is_empty() {
        return contextual_key
            .iter()
            .map(|occurrence| navigation.occurrence_location(occurrence))
            .collect();
    }
    let keyword_offset = snapshot
        .document(uri)
        .map(|document| context.caret(document, position).offset())
        .or_else(|| {
            snapshot
                .input_document(uri)
                .map(|document| context.caret(&document, position).offset())
        });
    if let Some(occurrences) =
        keyword_offset.and_then(|offset| navigation.keyword_definition_occurrences(uri, offset))
    {
        return navigation.occurrence_locations(&occurrences);
    }
    let Some(anchor) = navigation.anchor(uri, position) else {
        if navigation.package_header_at(uri, position) {
            return Vec::new();
        }
        if let Some(file) = context.graph().load_uri(uri)
            && let Some((path, range)) =
                navigation.watcher_method_target(&file, offset(&file.document, position))
            && let Some(module) = context.graph().load(&path)
        {
            return vec![to_lsp_location(&module.document, &module.uri, range)];
        }
        if let Some(occurrence) = keyword_offset
            .and_then(|offset| navigation.definition_expression_member_occurrence(uri, offset))
        {
            return vec![navigation.occurrence_location(&occurrence)];
        }
        // The token anchor answered nothing. A caret inside a JSDoc inline-link
        // tag is precisely such a position, so the shared model is asked here
        // and is the only reader.
        return match doc_link_definition(&context, uri, position) {
            DocLinkDefinition::Target(locations) => locations,
            DocLinkDefinition::Refused | DocLinkDefinition::NotADocLink => Vec::new(),
        };
    };
    let locations = navigation.definition_locations(&anchor);
    if !locations.is_empty() {
        return locations;
    }
    if let Some(occurrence) = keyword_offset
        .and_then(|offset| navigation.definition_expression_member_occurrence(uri, offset))
    {
        return vec![navigation.occurrence_location(&occurrence)];
    }
    locations
}

/// A local export alias is a Definition-only spelling of its source
/// declaration. References and rename retain their established export-clause
/// identity.
fn local_export_alias_definition(
    context: &RequestContext<'_>,
    uri: &str,
    position: lsp_types::Position,
) -> Option<Vec<lsp_types::Location>> {
    let file = context.graph().load_uri(uri)?;
    let offset = offset(&file.document, position);
    let entry = file.tree.exports.iter().find(|entry| {
        entry.exported_range.contains(offset)
            || entry
                .local_name_range
                .is_some_and(|range| range.contains(offset))
    })?;
    let crate::analysis::item_tree::ExportSource::Local(id) = entry.source else {
        return None;
    };
    let item = file.tree.items.get(id.index())?;
    Some(vec![to_lsp_location(
        &file.document,
        &file.uri,
        item.name_range,
    )])
}

/// The static specifier target hover needs for its module headline.
pub(super) fn static_specifier_target(
    context: &RequestContext<'_>,
    uri: &str,
    position: lsp_types::Position,
) -> Option<(TextRange, Option<std::sync::Arc<LoadedModule>>)> {
    let graph = context.graph();
    let file = graph.load_uri(uri)?;
    let (specifier, range) = module_specifier(&file, offset(&file.document, position))?;
    let target = graph
        .static_package_folder(&file, specifier)
        .and_then(|children| children.first().cloned())
        .or_else(|| graph.resolve_specifier(&file, specifier, range))
        .and_then(|path| graph.load(&path));
    Some((range, target))
}

/// What the doc-link reader found. The three answers are as deliberately apart
/// as [`ModuleSpecifierTarget`]'s: the fallback the issue forbids is a
/// *fall-through*, so a caret the model owns must never reach the symbol anchor.
enum DocLinkDefinition {
    /// The position is not inside a well-formed inline-link tag of this file:
    /// the symbol anchor decides. A tag beyond the model's per-file cap is in
    /// this case too — the model never saw it.
    NotADocLink,
    /// The position is inside a tag whose part resolved: the symbol part (or
    /// label) of a declaration target, or the module part of one — both answer
    /// through the resolved declaration's own module.
    Target(Vec<lsp_types::Location>),
    /// The position is inside a tag the model owns but that carries no target
    /// for this part: tag syntax, a URL, a refused scheme, or an unresolved or
    /// ambiguous symbol. The answer is the empty list and the anchor is **not**
    /// asked.
    Refused,
}

/// The **definition-only** inline-link reader: what the caret's position inside
/// one file's `{@link …}` tag navigates to.
///
/// The reader decides nothing the shared model did not already say: spans, part
/// classification and resolution all come from
/// [`AnalysisSnapshot::doc_links_of`], the one parse and resolution
/// the file's semantic tokens read too, and this module reads no comment text of
/// its own. The query performs no provider IO.
///
/// The projection is [`to_lsp_location`], run through the **resolved
/// declaration's own module document** — the document whose line index its byte
/// ranges were measured in, which is what makes the jump land on the right
/// UTF-16 column in a CRLF or CJK file.
///
/// [`AnalysisSnapshot::doc_links_of`]: crate::analysis::snapshot::AnalysisSnapshot::doc_links_of
fn doc_link_definition(
    context: &RequestContext<'_>,
    uri: &str,
    position: lsp_types::Position,
) -> DocLinkDefinition {
    let graph = context.graph();
    let Some(file) = graph.load_uri(uri) else {
        return DocLinkDefinition::NotADocLink;
    };
    let offset = offset(&file.document, position);
    let Some(index) = context.snapshot().doc_links_of(&file.path) else {
        return DocLinkDefinition::NotADocLink;
    };
    let Some((entry, part)) = index.part_at(offset) else {
        return DocLinkDefinition::NotADocLink;
    };
    // From here the caret is inside a tag the model owns: every answer comes
    // from this entry, and the symbol anchor is never reached.
    let Some(declaration) = entry.outcome.declaration() else {
        return DocLinkDefinition::Refused;
    };
    // The module part names the module the pair resolved in.
    let range = match part {
        DocLinkPart::Symbol | DocLinkPart::Label => declaration.name_range,
        DocLinkPart::Module => module_target_range(&declaration.module),
        DocLinkPart::Tag => return DocLinkDefinition::Refused,
    };
    DocLinkDefinition::Target(vec![to_lsp_location(
        &declaration.module.document,
        &declaration.module.uri,
        range,
    )])
}

/// The first location [`definitions`] answers: the earliest declaration of the
/// resolved symbol's group, or `None` when the position does not resolve. The
/// in-process single-target API; the server answers the full list.
pub fn definition(
    snapshot: &AnalysisSnapshot,
    uri: &str,
    position: lsp_types::Position,
) -> Option<lsp_types::Location> {
    definitions(snapshot, uri, position).into_iter().next()
}
