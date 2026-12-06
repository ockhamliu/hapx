//! `textDocument/documentLink` for ArkTS source documents.
//!
//! The links this module publishes are the ones the snapshot already proved:
//! the static `import` and `export … from` module specifiers the shared
//! resolver selected (`ModuleGraph::resolve_specifier`) and the
//! `$r`/`$rawfile`/`sys.*` references the resource queries resolved. It
//! performs no text scan and no file access of its own: the clause spans and
//! specifier text are the document's own parse (the loaded module's item tree),
//! the target is the graph's answer, and every range is projected through the
//! loaded document's line index by
//! [`to_document_links`](crate::features::lsp_projection::to_document_links).
//!
//! A specifier the resolver refuses contributes no link, never a guessed file:
//! the fail-closed rule `definition` keeps for an unresolved import is the rule
//! here too, and a target the resolver did not select is simply not linked.
//! Expression-position `import('…')` is a different capability's answer
//! not a clause this reader links.

use crate::analysis::module_graph::{LoadedModule, ModuleGraph};
use crate::analysis::snapshot::AnalysisSnapshot;
use crate::features::lsp_projection::{LinkTarget, to_document_links};
use crate::features::request::RequestContext;
use crate::features::resource;
use crate::text::TextRange;

/// The protocol answer for a source document: the static import/export
/// specifiers plus every resolved resource reference, projected.
///
/// Empty when the snapshot holds no loaded module for `uri` (an unpublished
/// file or a partial input), the same fail-closed answer the module graph gives
/// a caret query; it is never a fabricated link.
pub(crate) fn source_links(snapshot: &AnalysisSnapshot, uri: &str) -> Vec<lsp_types::DocumentLink> {
    // One request context: the specifier resolution and the resource query read
    // the same generation.
    let context = RequestContext::new(snapshot);
    let Some(module) = context.graph().load_uri(uri) else {
        return Vec::new();
    };
    let mut targets = specifier_links(context.graph(), &module);
    targets.extend(
        resource::resource_link_targets(snapshot, uri)
            .into_iter()
            .map(|(range, target)| LinkTarget { range, target }),
    );
    to_document_links(&module.document, targets)
}

/// Every selected `import`/`export … from` specifier in `module`, with the
/// clause's value span and the resolver's target file.
fn specifier_links(graph: &ModuleGraph<'_>, module: &LoadedModule) -> Vec<LinkTarget> {
    let imports = module.tree.import_clauses.iter().filter_map(|clause| {
        clause
            .specifier_range
            .map(|range| (range, clause.specifier.as_str()))
    });
    let exports = module.tree.export_clauses.iter().filter_map(|clause| {
        clause
            .specifier_range
            .map(|range| (range, clause.specifier.as_str()))
    });
    imports
        .chain(exports)
        .filter(|(_, specifier)| !specifier.is_empty())
        .filter_map(|(literal, specifier)| {
            let target = graph.resolve_specifier(module, specifier, literal)?;
            Some(LinkTarget {
                range: specifier_content(literal, specifier)?,
                target,
            })
        })
        .collect()
}

/// The value between a specifier literal's quotes.
///
/// `literal` is the clause's string-token span (quotes included) and
/// `specifier` is the same text with its quotes stripped, so the content is the
/// one span between them — no second read of the document text, and no guess
/// when the two disagree.
fn specifier_content(literal: TextRange, specifier: &str) -> Option<TextRange> {
    let length = u32::try_from(specifier.len()).ok()?;
    if u32::from(literal.len()) != length.checked_add(2)? {
        return None;
    }
    Some(TextRange::new(
        literal.start() + text_size::TextSize::from(1),
        literal.end() - text_size::TextSize::from(1),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn specifier_content_is_the_text_between_the_quotes() {
        let literal = TextRange::new(3u32.into(), 11u32.into());
        assert_eq!(
            specifier_content(literal, "./util"),
            Some(TextRange::new(4u32.into(), 10u32.into()))
        );
    }

    #[test]
    fn a_specifier_that_does_not_match_its_literal_has_no_content_span() {
        let literal = TextRange::new(0u32.into(), 5u32.into());
        assert_eq!(specifier_content(literal, "./util"), None);
        assert_eq!(specifier_content(literal, ""), None);
    }
}
