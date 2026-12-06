//! Selection ranges and linked editing ranges (`textDocument/selectionRange`,
//! `textDocument/linkedEditingRange`, LSP 3.17).
//!
//! Both queries are caret-local and pure over the open buffer's frozen inputs.
//! Selection expansion is the CST answer of [`crate::syntax::selection`],
//! projected through the document's UTF-16 line index. Linked editing is the
//! label pairing of [`crate::analysis::labels::LabelIndex`] — the **same**
//! resolver `references` and `documentHighlight` consume, reached through the
//! semantic facade — projected the same way. Nothing here resolves a type, reads
//! a file or holds protocol state, so a repeated request over one revision
//! answers the same ranges and an edited buffer answers from its new parse.
//!
//! # Document kinds
//!
//! Both capabilities are source-language capabilities (see [`super::routing`]):
//! an ETS/TS/JS buffer — and an open unclaimed extension, which the host
//! declares ArkTS on open — answers, while a `.json`/`.json5` configuration
//! document and a closed buffer answer `None`. The selection model and the label
//! index are the ArkTS CST's, and the configuration pipeline has no selection
//! expansion of its own, so claiming one there would be an invented answer.
//!
//! # Linked editing
//!
//! Only a pairing the label index proves is answered: a labelled statement's
//! label and the `break`/`continue` labels that resolve to it. The ArkUI DSL has
//! no closing tags, so there is no tag-name pairing to answer, and a same-named
//! identifier elsewhere is never linked — the ranges come from the index's
//! resolved identity, never from a text search. Because the resolver is the
//! shared one, linked editing agrees with `references`/`documentHighlight` even
//! where the jump sits inside a nested function: the index pairs it, so this
//! feature links it too.
//!
//! The advertised `wordPattern` is the identifier shape the ranges spell. A
//! client that receives a pattern only links ranges whose text matches it
//! whole, so the pattern is advertised **only when every range matches it**; a
//! Unicode label answers its pair without a pattern, which the protocol defines
//! as "the client's own word pattern is used" — the honest answer for a name
//! this server does not constrain to ASCII.

use super::caret::offset;
use super::lsp_projection::to_lsp_range;
use super::request::RequestContext;
use crate::analysis::labels::{Label, LabelIndex};
use crate::analysis::snapshot::AnalysisSnapshot;
use crate::syntax::selection;
use crate::text::document::Document;
use crate::text::{TextPosition, uri_to_path};
use lsp_types::{LinkedEditingRanges, Position, SelectionRange};

/// The word pattern a label pair advertises when its ranges spell an ASCII
/// identifier.
///
/// One constant, shared by every answer, because the protocol's `wordPattern`
/// describes what the client may type into the linked ranges, not what is there
/// now.
const LINKED_WORD_PATTERN: &str = "[A-Za-z_$][A-Za-z0-9_$]*";

/// The selection chains for `positions`, in the request's own order.
///
/// `None` when the document is not open or its frozen parse is unavailable (a
/// cancelled or refused request): the protocol answer is `null`, exactly as for
/// a document the capability does not own. An empty request answers an empty
/// list, and every position in it is answered independently — one caret cannot
/// influence another.
pub fn selection_ranges(
    snapshot: &AnalysisSnapshot,
    uri: &str,
    positions: &[Position],
) -> Option<Vec<SelectionRange>> {
    let doc = snapshot.document(uri)?;
    let parsed = snapshot.parse_uri(uri)?;
    let root = &parsed.output.green;
    // All or nothing: a position this parse cannot answer would else drop out
    // of the list and shift every later answer onto the wrong caret.
    let chains: Option<Vec<SelectionRange>> = positions
        .iter()
        .map(|position| chain_from(doc, root, *position))
        .collect();
    chains
}

/// One position's chain as the protocol's nested `SelectionRange`.
///
/// The chain is innermost first, so it is built outermost first and the
/// parent links follow the chain's own order; a chain is never empty (it ends at
/// the document), so every position answers a range.
fn chain_from(
    doc: &Document,
    root: &crate::syntax::GreenNode,
    position: Position,
) -> Option<SelectionRange> {
    let chain = selection::selection_chain(root, offset(doc, position));
    let mut parent: Option<Box<SelectionRange>> = None;
    for range in chain.iter().rev() {
        parent = Some(Box::new(SelectionRange {
            range: to_lsp_range(doc, *range),
            parent,
        }));
    }
    parent.map(|range| *range)
}

/// The linked-editing ranges for the label name at `position`.
///
/// `None` when the document is not open, its parse is unavailable, or the caret
/// is not on a label occurrence with at least one jump resolving to it. The
/// answer's ranges are the declaration and every resolved target, in source
/// order, and all spell the same name.
pub fn linked_editing_ranges(
    snapshot: &AnalysisSnapshot,
    uri: &str,
    position: Position,
) -> Option<LinkedEditingRanges> {
    let doc = snapshot.document(uri)?;
    let path = uri_to_path(uri)?;
    let file_id = snapshot.file_id_for_path(&path)?;
    let context = RequestContext::new(snapshot);
    let labels = context.semantics().labels_of(file_id)?;
    let label = label_at_caret(&labels, offset(doc, position))?;
    let mut spans = Vec::with_capacity(label.target_ranges.len() + 1);
    spans.push(label.name_range);
    spans.extend(label.target_ranges.iter().copied());
    // A label no jump names is not an editing pair.
    if spans.len() < 2 {
        return None;
    }
    spans.sort_by_key(|range| range.start());
    Some(LinkedEditingRanges {
        ranges: spans
            .into_iter()
            .map(|range| to_lsp_range(doc, range))
            .collect(),
        word_pattern: word_pattern_for(&label.name),
    })
}

/// The label occurrence at `offset`: the declaration or a resolving target.
///
/// A caret **directly after** the name still asks about that name — the shape an
/// editor reports at the end of `break outer|` — so a position at a range's end
/// falls back to the byte before it. The fallback only accepts a label whose own
/// range ends exactly at the caret, so whitespace after a name never links.
fn label_at_caret(labels: &LabelIndex, offset: TextPosition) -> Option<&Label> {
    if let Some(label) = labels.label_at(offset) {
        return Some(label);
    }
    if offset == TextPosition::new(0) {
        return None;
    }
    let label = labels.label_at(offset - TextPosition::new(1))?;
    let ends_here = std::iter::once(label.name_range)
        .chain(label.target_ranges.iter().copied())
        .any(|range| range.end() == offset);
    ends_here.then_some(label)
}

/// The `wordPattern` an answer advertises: the ASCII identifier pattern when it
/// describes `name`, otherwise no pattern.
///
/// A provided pattern is a contract on the returned ranges' contents: a client
/// that received an ASCII pattern observes that the mirrored ranges never match
/// it, so advertising it beside a Unicode label would be a promise this server
/// cannot keep. Omitting it makes the protocol's defined fallback — the client's
/// own word pattern — the answer, and a Unicode label keeps its pair.
fn word_pattern_for(name: &str) -> Option<String> {
    is_ascii_identifier(name).then(|| LINKED_WORD_PATTERN.to_string())
}

/// Whether `name` is spelled exactly as [`LINKED_WORD_PATTERN`] describes: a
/// non-empty ASCII identifier.
fn is_ascii_identifier(name: &str) -> bool {
    let mut bytes = name.bytes();
    match bytes.next() {
        Some(first) if first.is_ascii_alphabetic() || first == b'_' || first == b'$' => {}
        _ => return false,
    }
    bytes.all(|byte| byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'$')
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::analysis::host::AnalysisHost;
    use crate::analysis::labels::LABEL_CORPUS;
    use crate::project::SdkVersions;
    use crate::project::model::ProjectModel;
    use crate::resolution::sdk::SdkModel;
    use std::path::PathBuf;
    use std::sync::Arc;

    const CORPUS_URI: &str = "file:///workspace/project/entry/src/main/ets/page.ets";

    fn corpus_snapshot(source: &str) -> AnalysisSnapshot {
        let project = Arc::new(ProjectModel {
            effective: Default::default(),
            root: PathBuf::from("/workspace/project"),
            workspace_uri: "file:///workspace/project".to_string(),
            modules: Vec::new(),
            products: Vec::new(),
            sdk: SdkVersions::default(),
            issues: Vec::new(),
            config_digest: "selection-corpus".to_string(),
        });
        let mut host = AnalysisHost::new(project, Arc::new(SdkModel::empty()));
        host.open(Document::new(CORPUS_URI, 1, source));
        host.snapshot()
    }

    /// The label index's pair at `offset`, as protocol ranges: the declaration
    /// plus the targets, sorted, or `None` when there is no such pair.
    fn index_pair(
        index: &LabelIndex,
        doc: &Document,
        offset: usize,
    ) -> Option<Vec<lsp_types::Range>> {
        let label = index.label_at(TextPosition::new(u32::try_from(offset).ok()?))?;
        pair_ranges(label, doc)
    }

    /// The pair whose range ends exactly at `offset`: the right-boundary caret
    /// rule [`label_at_caret`] documents.
    fn index_pair_ending(
        index: &LabelIndex,
        doc: &Document,
        offset: usize,
    ) -> Option<Vec<lsp_types::Range>> {
        let previous = TextPosition::new(u32::try_from(offset.checked_sub(1)?).ok()?);
        let label = index.label_at(previous)?;
        let mut spans = vec![label.name_range];
        spans.extend(label.target_ranges.iter().copied());
        if spans.len() < 2
            || !spans
                .iter()
                .any(|range| range.end() == previous + TextPosition::new(1))
        {
            return None;
        }
        spans.sort_by_key(|range| range.start());
        Some(
            spans
                .iter()
                .map(|range| to_lsp_range(doc, *range))
                .collect(),
        )
    }

    /// A label's ranges as protocol ranges, sorted, or `None` when it has no
    /// jump (a label alone is not an editing pair).
    fn pair_ranges(label: &Label, doc: &Document) -> Option<Vec<lsp_types::Range>> {
        let mut spans = vec![label.name_range];
        spans.extend(label.target_ranges.iter().copied());
        if spans.len() < 2 {
            return None;
        }
        spans.sort_by_key(|range| range.start());
        Some(
            spans
                .iter()
                .map(|range| to_lsp_range(doc, *range))
                .collect(),
        )
    }

    /// The whole label corpus — the same inputs `analysis::labels` compares its
    /// two walks on — answers exactly the label index's pairs, at every
    /// character boundary and at the document's end.
    ///
    /// This is the differential check that linked editing did not grow a second
    /// resolver: the feature's answer *is* the shared index's, including a jump
    /// nested in a function (which that index pairs).
    #[test]
    fn the_shared_label_corpus_answers_the_indexs_own_pairs() {
        for source in LABEL_CORPUS {
            let snapshot = corpus_snapshot(source);
            let parsed = snapshot.parse_uri(CORPUS_URI).expect("the corpus parses");
            let index = LabelIndex::build(&parsed.output.green);
            let doc = snapshot
                .document(CORPUS_URI)
                .expect("the corpus document is open");
            let mut offsets: Vec<usize> = source.char_indices().map(|(offset, _)| offset).collect();
            offsets.push(source.len());
            for offset in offsets {
                let position = doc.line_index().position(
                    doc.text(),
                    TextPosition::new(u32::try_from(offset).expect("the corpus offset fits")),
                );
                let actual = linked_editing_ranges(&snapshot, CORPUS_URI, position)
                    .map(|answer| answer.ranges);
                let expected = index_pair(&index, doc, offset)
                    .or_else(|| index_pair_ending(&index, doc, offset));
                assert_eq!(
                    actual, expected,
                    "offset {offset} of {source:?} must answer the label index's pair"
                );
            }
        }
    }

    /// The advertised pattern is exactly the one the ranges spell: the ASCII
    /// identifier pattern for an ASCII label, no pattern for any other, so a
    /// client never receives a pattern its ranges fail to match.
    #[test]
    fn the_word_pattern_is_the_ascii_identifier_pattern_or_absent() {
        assert_eq!(
            word_pattern_for("outer").as_deref(),
            Some("[A-Za-z_$][A-Za-z0-9_$]*")
        );
        assert_eq!(
            word_pattern_for("$name_1"),
            Some("[A-Za-z_$][A-Za-z0-9_$]*".to_string())
        );
        assert_eq!(word_pattern_for("循环"), None);
        assert_eq!(word_pattern_for("café"), None);
        assert_eq!(word_pattern_for(""), None);
        assert_eq!(word_pattern_for("1st"), None);
    }
}
