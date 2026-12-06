//! Folding ranges (design §15 M1) from brace groups (`module.folds`).
//!
//! The parser records every brace group (`{...}`) in source order; this
//! query keeps the ones spanning at least two lines, projects them through the
//! protocol edge ([`to_lsp_range`]), and sorts them. Multi-line import groups
//! are the parser's job to add to `folds`; the query itself is a pure
//! translation.

use super::lsp_projection::to_lsp_range;
use crate::analysis::snapshot::AnalysisSnapshot;

/// Folding ranges for `uri`: every brace group spanning at least two lines.
/// Deterministic source order. Empty when the document is not open or has no
/// foldable spans.
pub fn folding_ranges(snapshot: &AnalysisSnapshot, uri: &str) -> Vec<lsp_types::FoldingRange> {
    let Some(doc) = snapshot.document(uri) else {
        return Vec::new();
    };
    // The folds come from the snapshot's **query parse entry**, the cache
    // boundary: the first request parses and every later request
    // for the same document revision is a `Parse` hit. The open-buffer gate
    // above stays; `parse_uri` reads that same overlay.
    let parsed = snapshot.parse_uri(uri);
    let fallback;
    let module = match parsed.as_deref() {
        Some(parsed) => &parsed.output.module,
        // No source parse inputs (a JSON/JSON5 configuration document or an
        // unknown extension): the query parse cannot serve this buffer, so
        // keep the historical direct parse and its answer. That parse is
        // deliberately uncounted — the counter observes the cache boundary
        // (see `analysis::query`).
        None if !crate::features::config::document_kind(uri).is_source() => {
            fallback = crate::syntax::parse(doc.text());
            &fallback.module
        }
        // A source document the snapshot refuses (a cancelled request, for
        // example): no parse, so no folds.
        None => return Vec::new(),
    };
    let mut out = Vec::with_capacity(module.folds.len());
    for range in &module.folds {
        let span = to_lsp_range(doc, *range);
        if span.end.line <= span.start.line {
            // Spans fewer than two lines: nothing to fold.
            continue;
        }
        out.push(lsp_types::FoldingRange {
            start_line: span.start.line,
            start_character: Some(span.start.character),
            end_line: span.end.line,
            end_character: Some(span.end.character),
            kind: None,
            collapsed_text: None,
        });
    }
    out.sort_by(|a, b| {
        (a.start_line, a.start_character, a.end_line, a.end_character).cmp(&(
            b.start_line,
            b.start_character,
            b.end_line,
            b.end_character,
        ))
    });
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;
    use std::sync::Arc;

    use crate::analysis::host::AnalysisHost;
    use crate::project::SdkVersions;
    use crate::project::model::ProjectModel;
    use crate::resolution::sdk::SdkModel;

    fn project() -> Arc<ProjectModel> {
        Arc::new(ProjectModel {
            effective: Default::default(),
            root: PathBuf::from("/workspace/project"),
            workspace_uri: "file:///workspace/project".to_string(),
            modules: Vec::new(),
            products: Vec::new(),
            sdk: SdkVersions::default(),
            issues: Vec::new(),
            config_digest: "c".to_string(),
        })
    }

    #[test]
    fn missing_document_yields_no_folds() {
        let host = AnalysisHost::new(project(), Arc::new(SdkModel::empty()));
        let snapshot = host.snapshot();
        assert!(folding_ranges(&snapshot, "file:///workspace/project/nope.ets").is_empty());
    }
}
