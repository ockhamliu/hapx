//! Turning LSP answers into comparable, order-stable values.
//!
//! Protocol answers are deliberately unordered (`WorkspaceEdit.changes` is a
//! map, `References` order is unspecified, diagnostics arrive in whatever
//! order the stages finished). A test that asserts a list must decide the
//! order explicitly; the helpers here always sort by document position or by
//! URI, so an assertion compares content and not incidental iteration order.
//!
//! Every extractor panics with the uri it was looking for when the answer does
//! not have the shape the test asked for: a wrong shape is a broken test, not
//! a value to branch on.

use arkts_lsp::analysis::Diagnostic;
use arkts_lsp::features;

use crate::coords::{offset_of, position_at, range_of};

/// Diagnostic codes of `diagnostics`, in the order the diagnostics arrived.
pub fn codes(diagnostics: &[Diagnostic]) -> Vec<u32> {
    diagnostics
        .iter()
        .map(|diagnostic| diagnostic.code.number())
        .collect()
}

/// `"<code> <start>..<end> <message>"` for every diagnostic, in arrival order.
pub fn described(diagnostics: &[Diagnostic]) -> Vec<String> {
    diagnostics
        .iter()
        .map(|diagnostic| {
            format!(
                "{} {}..{} {}",
                diagnostic.code.number(),
                u32::from(diagnostic.range.start()),
                u32::from(diagnostic.range.end()),
                diagnostic.message
            )
        })
        .collect()
}

/// The presented signature headers of a signature-help answer, in presented
/// order (the order the feature answered with, which is the declaration order
/// the overload group preserves).
pub fn signature_labels(help: &lsp_types::SignatureHelp) -> Vec<String> {
    help.signatures
        .iter()
        .map(|signature| signature.label.clone())
        .collect()
}

/// One presented signature's parameter labels, in order. The feature always
/// produces the simple-label form, so anything else is a broken test rather
/// than a value to branch on.
pub fn parameter_labels(signature: &lsp_types::SignatureInformation) -> Vec<String> {
    signature
        .parameters
        .as_ref()
        .expect("the feature always presents the parameter list")
        .iter()
        .map(|parameter| match &parameter.label {
            lsp_types::ParameterLabel::Simple(label) => label.clone(),
            other => panic!("expected a simple parameter label, got {other:?}"),
        })
        .collect()
}

/// Sorted list of the URIs a workspace edit touches.
pub fn touched_uris(edit: &lsp_types::WorkspaceEdit) -> Vec<String> {
    let mut uris: Vec<String> = edit
        .changes
        .as_ref()
        .map(|changes| changes.keys().map(|uri| uri.as_str().to_string()).collect())
        .unwrap_or_default();
    uris.sort();
    uris
}

/// The text edits `edit` carries for `uri`, sorted by document position.
pub fn edits_for(edit: &lsp_types::WorkspaceEdit, uri: &str) -> Vec<lsp_types::TextEdit> {
    let mut edits = edit
        .changes
        .as_ref()
        .and_then(|changes| {
            changes
                .iter()
                .find(|(key, _)| key.as_str() == uri)
                .map(|(_, edits)| edits.clone())
        })
        .unwrap_or_default();
    edits.sort_by_key(|edit| (edit.range.start.line, edit.range.start.character));
    edits
}

/// The `(range, new_text)` pairs `edit` carries for `uri`, sorted by position.
pub fn rename_edits(edit: &lsp_types::WorkspaceEdit, uri: &str) -> Vec<(lsp_types::Range, String)> {
    let mut edits: Vec<(lsp_types::Range, String)> = edits_for(edit, uri)
        .into_iter()
        .map(|edit| (edit.range, edit.new_text))
        .collect();
    edits.sort_by_key(|(range, _)| (range.start.line, range.start.character));
    edits
}

/// Apply `edits` to `source` and return the result.
///
/// Ranges are resolved with [`crate::coords::offset_at`] and applied from the
/// end backwards, so an earlier edit never shifts a later one. Overlapping
/// ranges are not supported; `lsp_types` ranges must already be disjoint for
/// the result to mean anything.
pub fn apply_edits(source: &str, edits: &[(lsp_types::Range, String)]) -> String {
    let mut sorted = edits.to_vec();
    sorted.sort_by_key(|(range, _)| (range.start.line, range.start.character));
    let mut applied = source.to_string();
    for (range, new_text) in sorted.iter().rev() {
        let start = crate::coords::offset_at(source, range.start);
        let end = crate::coords::offset_at(source, range.end);
        applied.replace_range(start..end, new_text);
    }
    applied
}

/// Ranges of every `occurrence` of `needle` in `source`.
pub fn ranges_of(source: &str, needle: &str, occurrences: &[usize]) -> Vec<lsp_types::Range> {
    occurrences
        .iter()
        .map(|occurrence| range_of(source, needle, *occurrence))
        .collect()
}

/// Text edits that rewrite every `occurrence` of `needle` to `new_name`.
pub fn text_edits(
    source: &str,
    needle: &str,
    occurrences: &[usize],
    new_name: &str,
) -> Vec<lsp_types::TextEdit> {
    let mut edits: Vec<lsp_types::TextEdit> = occurrences
        .iter()
        .map(|occurrence| {
            let start = offset_of(source, needle, *occurrence);
            lsp_types::TextEdit {
                range: lsp_types::Range {
                    start: position_at(source, start),
                    end: position_at(source, start + needle.len()),
                },
                new_text: new_name.to_string(),
            }
        })
        .collect();
    edits.sort_by_key(|edit| (edit.range.start.line, edit.range.start.character));
    edits
}

/// Ranges the reference query answers for the caret at the `occurrence`-th
/// whole-word `needle`, sorted by document position.
pub fn reference_ranges_at(
    snapshot: &arkts_lsp::analysis::AnalysisSnapshot,
    uri: &str,
    source: &str,
    needle: &str,
    occurrence: usize,
    include_declaration: bool,
) -> Vec<lsp_types::Range> {
    let mut ranges: Vec<lsp_types::Range> = features::references::references(
        snapshot,
        uri,
        crate::coords::position_of(source, needle, occurrence),
        include_declaration,
    )
    .into_iter()
    .map(|found| found.range)
    .collect();
    ranges.sort_by_key(|range| (range.start.line, range.start.character));
    ranges
}

/// Ranges the rename query rewrites for the caret at the `occurrence`-th
/// whole-word `needle`, sorted by document position.
pub fn rename_ranges_at(
    snapshot: &arkts_lsp::analysis::AnalysisSnapshot,
    uri: &str,
    source: &str,
    needle: &str,
    occurrence: usize,
    new_name: &str,
) -> Vec<lsp_types::Range> {
    let edit = rename_edit(snapshot, uri, source, needle, occurrence, new_name);
    let mut ranges: Vec<lsp_types::Range> = edit
        .changes
        .expect("changes are keyed per document")
        .into_values()
        .flat_map(|edits| edits.into_iter().map(|edit| edit.range))
        .collect();
    ranges.sort_by_key(|range| (range.start.line, range.start.character));
    ranges
}

/// The workspace edit a rename produces, panicking when it is refused or the
/// new name is invalid.
pub fn rename_edit(
    snapshot: &arkts_lsp::analysis::AnalysisSnapshot,
    uri: &str,
    source: &str,
    needle: &str,
    occurrence: usize,
    new_name: &str,
) -> lsp_types::WorkspaceEdit {
    features::rename::rename(
        snapshot,
        uri,
        crate::coords::position_of(source, needle, occurrence),
        new_name,
    )
    .expect("valid new name")
    .expect("renamable symbol")
}

/// Whether `value` carries a `changes`/`documentChanges` payload anywhere.
pub fn contains_edit_payload(value: &serde_json::Value) -> bool {
    match value {
        serde_json::Value::Object(map) => {
            map.contains_key("changes")
                || map.contains_key("documentChanges")
                || map.values().any(contains_edit_payload)
        }
        serde_json::Value::Array(items) => items.iter().any(contains_edit_payload),
        _ => false,
    }
}

/// Look up a named fixture file's text.
pub fn file_text<'a>(files: &[(&'a str, &'a str)], name: &str) -> &'a str {
    files
        .iter()
        .find(|(candidate, _)| *candidate == name)
        .unwrap_or_else(|| panic!("{name} is a fixture file"))
        .1
}

/// `(file name, occurrence index)` for every edit in `edit`, sorted.
///
/// The occurrence index is the ordinal of `needle` in that file that starts at
/// the edit's start offset; an edit that does not land on a `needle` is a bug
/// in the rename under test, so it panics.
pub fn edit_pairs(
    edit: &lsp_types::WorkspaceEdit,
    files: &[(&str, &str)],
    needle: &str,
) -> Vec<(String, usize)> {
    let mut pairs = Vec::new();
    for (uri, edits) in edit
        .changes
        .clone()
        .expect("changes are keyed per document")
    {
        let name = uri
            .as_str()
            .rsplit('/')
            .next()
            .expect("a file name")
            .to_string();
        let text = file_text(files, &name);
        for edit in edits {
            let offset = crate::coords::offset_at(text, edit.range.start);
            let occurrence = (0..text.matches(needle).count())
                .find(|index| crate::coords::offset_of_any(text, needle, *index) == offset)
                .unwrap_or_else(|| {
                    panic!("the edit at {offset} of {name} is no {needle} occurrence")
                });
            pairs.push((name.clone(), occurrence));
        }
    }
    pairs.sort();
    pairs
}

/// Sort a `(name, occurrence)` list the way [`edit_pairs`] sorts its answer.
pub fn sorted_pairs(entries: &[(&str, usize)]) -> Vec<(String, usize)> {
    let mut pairs: Vec<(String, usize)> = entries
        .iter()
        .map(|(name, occurrence)| ((*name).to_string(), *occurrence))
        .collect();
    pairs.sort();
    pairs
}
