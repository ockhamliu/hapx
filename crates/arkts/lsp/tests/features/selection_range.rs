//! `textDocument/selectionRange` and `textDocument/linkedEditingRange` over the
//! lossless CST.
//!
//! The two capabilities are caret-local queries: selection expansion climbs the
//! CST from the caret's unit to the document, and linked editing answers only a
//! pairing the tree proves. These tests drive the feature owners and the routing
//! policy directly over an [`AnalysisSnapshot`] (no protocol, no fixture on
//! disk), so the answers are exact UTF-16 ranges and the document-kind boundary
//! is the policy's.
//!
//! Coverage per the repository test contract: success (nested expression, type
//! and ArkUI component chains; a label pair from either end), boundary (trivia,
//! comments, a multi-byte/emoji literal, several positions in one request, the
//! document's first and last bytes, a malformed recovered tree), failure (a
//! non-paired same-named identifier, a closed buffer, a `.json5` document), and
//! cleanup (an edit replaces the old ranges instead of reusing them).

use std::path::PathBuf;
use std::sync::Arc;

use arkts_lsp::analysis::LabelIndex;
use arkts_lsp::analysis::host::AnalysisHost;
use arkts_lsp::features::routing;
use arkts_lsp::features::selection::{linked_editing_ranges, selection_ranges};
use arkts_lsp::project::SdkVersions;
use arkts_lsp::project::model::ProjectModel;
use arkts_lsp::resolution::sdk::SdkModel;
use arkts_lsp::text::{Document, TextPosition};
use arkts_lsp_test_support::coords::offset_at;
use arkts_lsp_test_support::coords::position_at;
use arkts_lsp_test_support::protocol::uri;
use arkts_lsp_test_support::snapshot::snapshot_for;
use lsp_types::{
    LinkedEditingRangeParams, Position, Range, SelectionRange, SelectionRangeParams,
    TextDocumentIdentifier, TextDocumentPositionParams,
};

const URI: &str = "file:///workspace/project/entry/src/main/ets/page.ets";
const JSON5_URI: &str = "file:///workspace/project/entry/src/main/ets/page.json5";

fn project() -> Arc<ProjectModel> {
    Arc::new(ProjectModel {
        effective: Default::default(),
        root: PathBuf::from("/workspace/project"),
        workspace_uri: "file:///workspace/project".to_string(),
        modules: Vec::new(),
        products: Vec::new(),
        sdk: SdkVersions::default(),
        issues: Vec::new(),
        config_digest: "selection-range".to_string(),
    })
}

fn selection_params(document_uri: &str, positions: Vec<Position>) -> SelectionRangeParams {
    SelectionRangeParams {
        text_document: TextDocumentIdentifier {
            uri: uri(document_uri),
        },
        positions,
        work_done_progress_params: Default::default(),
        partial_result_params: Default::default(),
    }
}

fn linked_params(document_uri: &str, position: Position) -> LinkedEditingRangeParams {
    LinkedEditingRangeParams {
        text_document_position_params: TextDocumentPositionParams {
            text_document: TextDocumentIdentifier {
                uri: uri(document_uri),
            },
            position,
        },
        work_done_progress_params: Default::default(),
    }
}

/// One `SelectionRange` chain, innermost first.
fn flatten(chain: &SelectionRange) -> Vec<Range> {
    let mut out = vec![chain.range];
    let mut parent = chain.parent.as_deref();
    while let Some(range) = parent {
        out.push(range.range);
        parent = range.parent.as_deref();
    }
    out
}

/// The source text each range of `chain` covers.
fn texts(source: &str, chain: &SelectionRange) -> Vec<String> {
    flatten(chain)
        .into_iter()
        .map(|range| {
            let start = offset_at(source, range.start);
            let end = offset_at(source, range.end);
            source[start..end].to_string()
        })
        .collect()
}

/// The document range: the whole text, in UTF-16 coordinates.
fn document_range(source: &str) -> Range {
    Range {
        start: Position {
            line: 0,
            character: 0,
        },
        end: position_at(source, source.len()),
    }
}

/// Every chain must end at the document and nest strictly, with no repeats.
fn assert_chain(source: &str, chain: &SelectionRange) {
    let ranges = flatten(chain);
    assert_eq!(
        ranges.last(),
        Some(&document_range(source)),
        "the outermost selection is the whole document"
    );
    for pair in ranges.windows(2) {
        let (child, parent) = (pair[0], pair[1]);
        assert!(
            (parent.start.line, parent.start.character)
                <= (child.start.line, child.start.character)
                && (child.end.line, child.end.character) <= (parent.end.line, parent.end.character),
            "child {child:?} must lie inside parent {parent:?}"
        );
        assert_ne!(child, parent, "no duplicate range in a chain");
    }
}

#[test]
fn a_source_buffer_answers_a_nested_chain_ending_at_the_document() {
    let source = "const total = alpha * beta;\n";
    let snapshot = snapshot_for(project(), URI, source);
    let cursor = position_at(source, source.find("beta").expect("beta"));
    let answer =
        routing::document_selection_ranges(&snapshot, &selection_params(URI, vec![cursor]))
            .expect("an open source buffer answers");
    assert_eq!(answer.len(), 1);
    assert_eq!(
        texts(source, &answer[0]),
        vec![
            "beta".to_string(),
            "alpha * beta".to_string(),
            "total = alpha * beta".to_string(),
            "const total = alpha * beta;".to_string(),
            source.to_string(),
        ],
        "token, expression, initializer, statement, document"
    );
    assert_chain(source, &answer[0]);
}

#[test]
fn a_type_position_and_an_arkui_component_answer_their_own_levels() {
    let source = "const names: Array<string> = [];\n";
    let snapshot = snapshot_for(project(), URI, source);
    let cursor = position_at(source, source.find("string").expect("string"));
    let answer = selection_ranges(&snapshot, URI, &[cursor]).expect("source parse");
    let levels = texts(source, &answer[0]);
    assert_eq!(levels[0], "string");
    assert!(
        levels.contains(&"Array<string>".to_string()),
        "the type reference is a level: {levels:?}"
    );

    let source = concat!(
        "struct Page {\n",
        "  build() {\n",
        "    Column({ space: 8 }) {\n",
        "      Text('hi')\n",
        "    }\n",
        "  }\n",
        "}\n",
    );
    let snapshot = snapshot_for(project(), URI, source);
    let cursor = position_at(source, source.find("space").expect("space"));
    let answer = selection_ranges(&snapshot, URI, &[cursor]).expect("source parse");
    let levels = texts(source, &answer[0]);
    assert_eq!(levels[0], "space");
    assert!(
        levels
            .iter()
            .any(|level| level.contains("Column({ space: 8 })")),
        "the component call is a level: {levels:?}"
    );
    assert_eq!(
        levels.last().map(String::as_str),
        Some(source),
        "the ArkUI page still climbs to the document"
    );
}

#[test]
fn several_positions_answer_independently_and_in_request_order() {
    let source = "const alpha = 1;\nconst beta = 2;\n";
    let snapshot = snapshot_for(project(), URI, source);
    let positions = vec![
        position_at(source, source.find("beta").expect("beta")),
        position_at(source, source.find("alpha").expect("alpha")),
    ];
    let answer = routing::document_selection_ranges(&snapshot, &selection_params(URI, positions))
        .expect("source parse");
    assert_eq!(answer.len(), 2, "one chain per requested position");
    assert_eq!(texts(source, &answer[0])[0], "beta");
    assert_eq!(
        texts(source, &answer[1])[0],
        "alpha",
        "the second chain is about its own caret, not the first's"
    );
    assert_ne!(answer[0].range, answer[1].range);
    for chain in &answer {
        assert_chain(source, chain);
    }
}

#[test]
fn trivia_and_comments_are_never_selection_units() {
    let source = "const a = 1;\n\nconst b = 2;\n";
    let snapshot = snapshot_for(project(), URI, source);
    // The blank line between the two statements is owned by the document.
    let blank = position_at(source, source.find("\n\n").expect("blank line") + 1);
    let answer = routing::document_selection_ranges(&snapshot, &selection_params(URI, vec![blank]))
        .expect("source parse");
    assert_eq!(
        texts(source, &answer[0]),
        vec![source.to_string()],
        "whitespace between items belongs to the document"
    );

    let source = "const a = 1; /* note */\nconst b = 2;\n";
    let snapshot = snapshot_for(project(), URI, source);
    let in_comment = position_at(source, source.find("note").expect("note"));
    let answer =
        routing::document_selection_ranges(&snapshot, &selection_params(URI, vec![in_comment]))
            .expect("source parse");
    let levels = texts(source, &answer[0]);
    assert_ne!(
        levels[0], "/* note */",
        "a comment is never selected: {levels:?}"
    );
    assert!(
        levels.iter().any(|level| level.contains("/* note */")),
        "its owning node is selected instead: {levels:?}"
    );
}

#[test]
fn a_literal_with_a_surrogate_pair_projects_utf16_columns() {
    let source = "const value = '😀';\nconst after = 1;\n";
    let snapshot = snapshot_for(project(), URI, source);
    // The caret just inside the closing quote: after the two UTF-16 units.
    let cursor = position_at(source, source.find("😀").expect("emoji") + "😀".len());
    let answer =
        routing::document_selection_ranges(&snapshot, &selection_params(URI, vec![cursor]))
            .expect("source parse");
    let first = answer[0].range;
    assert_eq!(
        first,
        Range {
            start: position_at(source, source.find('\'').expect("quote")),
            end: position_at(source, source.find('\'').expect("quote") + "'😀'".len()),
        },
        "the literal's range counts two UTF-16 units for the emoji"
    );
    assert_eq!(first.end.character - first.start.character, 4);
    assert_chain(source, &answer[0]);
}

#[test]
fn the_first_and_last_bytes_answer_chains() {
    let source = "const a = 1;\n";
    let snapshot = snapshot_for(project(), URI, source);
    let start = Position {
        line: 0,
        character: 0,
    };
    let end = position_at(source, source.len());
    let answer =
        routing::document_selection_ranges(&snapshot, &selection_params(URI, vec![start, end]))
            .expect("source parse");
    assert_eq!(texts(source, &answer[0])[0], "const");
    assert_eq!(
        texts(source, &answer[1])[0],
        ";",
        "the end of the document follows its last token"
    );
    assert_chain(source, &answer[0]);
    assert_chain(source, &answer[1]);

    // A position past the end is the same question as the end: the line index
    // clamps it, so the answer cannot panic or go out of the text.
    let past = Position {
        line: 99,
        character: 99,
    };
    let answer = routing::document_selection_ranges(&snapshot, &selection_params(URI, vec![past]))
        .expect("source parse");
    assert_eq!(texts(source, &answer[0])[0], ";");
}

#[test]
fn a_malformed_document_still_answers_a_nested_chain() {
    let source = "const broken = (1 + ;\nfunction after() {}\n";
    let snapshot = snapshot_for(project(), URI, source);
    let cursor = position_at(source, source.find('1').expect("1"));
    let answer =
        routing::document_selection_ranges(&snapshot, &selection_params(URI, vec![cursor]))
            .expect("a damaged source buffer still has a parse");
    let levels = texts(source, &answer[0]);
    assert_eq!(levels[0], "1");
    assert!(
        levels.iter().any(|level| level == "const broken = (1 + ;"),
        "the recovered declaration is a level: {levels:?}"
    );
    assert_chain(source, &answer[0]);
}

/// The label index's own answer at `offset`: the label name and its paired
/// byte ranges (declaration plus resolved targets), or `None` when no label
/// occurrence is there.
///
/// Linked editing must reproduce this exactly — the index is the resolver
/// `references` and `documentHighlight` consume, so a derived answer is the
/// differential check that the two cannot drift.
fn canonical_label(index: &LabelIndex, offset: usize) -> Option<(String, Vec<(usize, usize)>)> {
    let label = index.label_at(TextPosition::new(
        u32::try_from(offset).expect("the fixture offset fits"),
    ))?;
    let mut ranges: Vec<(usize, usize)> = std::iter::once(label.name_range)
        .chain(label.target_ranges.iter().copied())
        .map(|range| {
            (
                u32::from(range.start()) as usize,
                u32::from(range.end()) as usize,
            )
        })
        .collect();
    ranges.sort();
    Some((label.name.clone(), ranges))
}

fn linked_byte_ranges(
    source: &str,
    answer: &lsp_types::LinkedEditingRanges,
) -> Vec<(usize, usize)> {
    answer
        .ranges
        .iter()
        .map(|range| (offset_at(source, range.start), offset_at(source, range.end)))
        .collect()
}

#[test]
fn linked_editing_answers_are_the_label_indexs_pair() {
    // The first case is the review's probe: the closure-nested `break outer` is
    // paired by the shared resolver, so linked editing pairs it too — one
    // semantics for references, highlight and linked editing.
    let sources = [
        "outer: for (;;) { break outer; }\n",
        "outer: for (;;) { const run = () => { break outer; }; }\n",
        "outer: for (;;) { outer: for (;;) { break outer; } continue outer; }\n",
        "loop: for (;;) { if (x) continue loop; }\n",
        "idle: for (;;) { }\n",
        "循环: for (;;) { break 循环; }\n",
        "label: for (;;) { break label; }\nlet value = 1;\n",
    ];
    for source in sources {
        let snapshot = snapshot_for(project(), URI, source);
        let parsed = snapshot.parse_uri(URI).expect("the fixture parses");
        let index = LabelIndex::build(&parsed.output.green);
        let mut offsets: Vec<usize> = source.char_indices().map(|(offset, _)| offset).collect();
        offsets.push(source.len());
        for offset in offsets {
            let answer = routing::document_linked_editing_ranges(
                &snapshot,
                &linked_params(URI, position_at(source, offset)),
            );
            let actual = answer
                .as_ref()
                .map(|answer| linked_byte_ranges(source, answer));
            if let Some((_, expected)) = canonical_label(&index, offset) {
                if expected.len() < 2 {
                    // A label no jump names is an index entry but not an
                    // editing pair.
                    assert_eq!(
                        actual, None,
                        "offset {offset} of {source:?} is a label with no jump"
                    );
                    continue;
                }
                assert_eq!(
                    actual.as_deref(),
                    Some(expected.as_slice()),
                    "offset {offset} of {source:?} must be the index's own pair"
                );
            } else {
                // The documented right-boundary caret: a position directly
                // after a label name still asks about that name, so the answer
                // is the label whose range ends exactly here.
                let ending = offset
                    .checked_sub(1)
                    .and_then(|previous| canonical_label(&index, previous))
                    .filter(|(_, ranges)| {
                        ranges.len() > 1 && ranges.iter().any(|(_, end)| *end == offset)
                    });
                match ending {
                    Some((_, expected)) => assert_eq!(
                        actual.as_deref(),
                        Some(expected.as_slice()),
                        "offset {offset} of {source:?} follows a label name and answers it"
                    ),
                    None => assert_eq!(
                        actual, None,
                        "offset {offset} of {source:?} is not a label occurrence"
                    ),
                }
            }
        }
    }
}

#[test]
fn a_bom_and_crlf_document_keep_the_chain_and_the_utf16_projection() {
    let source = "\u{feff}const a = 1;\r\nconst b = 2;\r\n";
    let snapshot = snapshot_for(project(), URI, source);

    // A caret inside the second declaration climbs to the whole document, whose
    // range ends on the third line (two CRLF terminators) and whose columns count
    // the BOM as one UTF-16 unit.
    let caret = position_at(source, source.find('b').expect("b"));
    let chain = routing::document_selection_ranges(&snapshot, &selection_params(URI, vec![caret]))
        .expect("source parse");
    let levels = texts(source, &chain[0]);
    assert_eq!(levels[0], "b");
    assert_eq!(levels.last().map(String::as_str), Some(source));
    assert_chain(source, &chain[0]);
    assert_eq!(
        document_range(source).end,
        Position {
            line: 2,
            character: 0
        },
        "the document ends after the second CRLF, on its empty third line"
    );

    // The BOM is leading trivia: a caret on it is owned by a node, never
    // selected as a unit of its own.
    let on_bom = routing::document_selection_ranges(
        &snapshot,
        &selection_params(
            URI,
            vec![Position {
                line: 0,
                character: 0,
            }],
        ),
    )
    .expect("source parse");
    let levels = texts(source, &on_bom[0]);
    assert_ne!(levels[0], "\u{feff}", "trivia is never a selection unit");
    assert_eq!(levels.last().map(String::as_str), Some(source));

    // The end of the document follows its last significant token, past the
    // trailing CRLF.
    let end = position_at(source, source.len());
    let at_end = routing::document_selection_ranges(&snapshot, &selection_params(URI, vec![end]))
        .expect("source parse");
    assert_eq!(texts(source, &at_end[0])[0], ";");
    assert_chain(source, &at_end[0]);
}

#[test]
fn a_label_pair_answers_from_either_end_and_spells_the_exact_word_pattern() {
    let source = concat!(
        "outer: for (const item of items) {\n",
        "  if (item) break outer;\n",
        "  if (!item) continue outer;\n",
        "}\n",
        "const outerValue = 1;\n",
    );
    let snapshot = snapshot_for(project(), URI, source);
    let declaration = position_at(source, source.find("outer").expect("label"));
    let answer =
        routing::document_linked_editing_ranges(&snapshot, &linked_params(URI, declaration))
            .expect("the label pair");
    assert_eq!(answer.ranges.len(), 3, "the label and its two jumps");
    assert_eq!(
        answer.word_pattern.as_deref(),
        Some("[A-Za-z_$][A-Za-z0-9_$]*"),
        "an ASCII label advertises the exact ASCII identifier pattern"
    );
    for range in &answer.ranges {
        assert_eq!(
            offset_at(source, range.end) - offset_at(source, range.start),
            "outer".len(),
            "every linked range spells the same name"
        );
    }

    // The same answer from a jump: the two ends agree.
    let jump = position_at(
        source,
        source.find("break outer").expect("jump") + "break ".len(),
    );
    assert_eq!(
        routing::document_linked_editing_ranges(&snapshot, &linked_params(URI, jump)),
        Some(answer)
    );

    // A same-named *identifier* (not a label) is not linked to the pair.
    let lookalike = position_at(source, source.find("outerValue").expect("lookalike"));
    assert_eq!(
        routing::document_linked_editing_ranges(&snapshot, &linked_params(URI, lookalike)),
        None
    );
}

#[test]
fn a_unicode_label_answers_its_pair_without_a_word_pattern() {
    // A fixed ASCII pattern beside a Unicode range is a contract the server
    // could not keep: the client only mirrors text that matches the pattern
    // whole. Omitting it is the protocol's defined fallback to the client's own
    // word pattern, and the pair still answers.
    let source = "循环: for (;;) { break 循环; }\n";
    let snapshot = snapshot_for(project(), URI, source);
    let declaration = position_at(source, source.find("循环").expect("label"));
    let answer =
        routing::document_linked_editing_ranges(&snapshot, &linked_params(URI, declaration))
            .expect("the Unicode label pair");
    assert_eq!(answer.ranges.len(), 2);
    assert_eq!(
        answer.word_pattern, None,
        "a Unicode label must not advertise a pattern it does not match"
    );
    for range in &answer.ranges {
        let start = offset_at(source, range.start);
        let end = offset_at(source, range.end);
        assert_eq!(&source[start..end], "循环");
    }
}

#[test]
fn a_closed_buffer_answers_nothing() {
    let source = "const a = 1;\n";
    let mut host = AnalysisHost::new(project(), Arc::new(SdkModel::empty()));
    host.open(Document::new(URI, 1, source));
    let opened = host.snapshot();
    let cursor = position_at(source, source.find('1').expect("1"));
    assert!(selection_ranges(&opened, URI, &[cursor]).is_some());
    assert!(host.close(URI));
    let closed = host.snapshot();
    assert_eq!(
        routing::document_selection_ranges(&closed, &selection_params(URI, vec![cursor])),
        None,
        "a closed buffer has no caret"
    );
    assert_eq!(
        routing::document_linked_editing_ranges(&closed, &linked_params(URI, cursor)),
        None
    );
    assert_eq!(selection_ranges(&closed, URI, &[cursor]), None);
    assert_eq!(linked_editing_ranges(&closed, URI, cursor), None);
}

#[test]
fn a_configuration_document_answers_nothing() {
    let source = "{\n  \"name\": \"page\"\n}\n";
    let mut host = AnalysisHost::new(project(), Arc::new(SdkModel::empty()));
    host.open(Document::new(JSON5_URI, 1, source));
    let snapshot = host.snapshot();
    let cursor = Position {
        line: 1,
        character: 2,
    };
    assert_eq!(
        routing::document_selection_ranges(&snapshot, &selection_params(JSON5_URI, vec![cursor])),
        None,
        "the configuration pipeline has no selection model"
    );
    assert_eq!(
        routing::document_linked_editing_ranges(&snapshot, &linked_params(JSON5_URI, cursor)),
        None
    );
}

#[test]
fn an_edit_replaces_the_answers_instead_of_reusing_the_old_ranges() {
    let source = "loop: for (;;) { break loop; }\n";
    let mut host = AnalysisHost::new(project(), Arc::new(SdkModel::empty()));
    host.open(Document::new(URI, 1, source));
    let snapshot = host.snapshot();
    let declaration = position_at(source, source.find("loop").expect("label"));
    let before =
        routing::document_linked_editing_ranges(&snapshot, &linked_params(URI, declaration))
            .expect("the pair");
    assert_eq!(before.ranges.len(), 2);

    // Rename the label only: its jump still names the old word, so the pair is
    // gone. A reused answer would still report the old ranges.
    let start = offset_at(source, before.ranges[0].start);
    let end = offset_at(source, before.ranges[0].end);
    host.change(
        URI,
        2,
        &[lsp_types::TextDocumentContentChangeEvent {
            range: Some(Range {
                start: position_at(source, start),
                end: position_at(source, end),
            }),
            range_length: None,
            text: "renamed".to_string(),
        }],
    )
    .expect("the label edit applies");
    let changed = host.snapshot();
    let text = changed.document(URI).expect("open").text().to_string();
    assert!(text.starts_with("renamed:"), "the edit landed: {text:?}");
    assert_eq!(
        routing::document_linked_editing_ranges(&changed, &linked_params(URI, declaration)),
        None,
        "the old pair cannot survive the edit"
    );

    // Selection expansion over the edited text answers from the new parse: the
    // caret's unit is the new identifier.
    let chain =
        routing::document_selection_ranges(&changed, &selection_params(URI, vec![declaration]))
            .expect("the edited buffer parses");
    assert_eq!(texts(&text, &chain[0])[0], "renamed");
    assert_chain(&text, &chain[0]);
}
