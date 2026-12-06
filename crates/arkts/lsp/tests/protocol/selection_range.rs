//! Protocol contract test for `textDocument/selectionRange` and
//! `textDocument/linkedEditingRange` over an in-memory LSP connection.
//!
//! The two capabilities are the caret-local CST queries
//! (`tests/features/selection_range.rs`): this target proves the wire contract —
//! both are advertised because both handlers exist, a real request answers the
//! protocol's nested `SelectionRange` / `LinkedEditingRanges` shapes, a document
//! the capability does not own answers `null`, an edit replaces the answer, and
//! the unimplemented neighbours stay `MethodNotFound`.
//!
//! The fixture project (`tests/fixtures/lsp/n6-import/project`) is copied into a
//! fresh tempdir so the session never writes into the repository; the entry
//! document is then opened over the wire with the test's own text. Nothing here
//! uses a private protocol: every request is standard LSP 3.17.

use std::path::{Path, PathBuf};

use arkts_lsp::ServerConfig;
use arkts_lsp::text::path_to_uri;
use arkts_lsp_test_support::coords::offset_at;
use arkts_lsp_test_support::coords::position_at;
use arkts_lsp_test_support::fixtures::copy_dir;
use arkts_lsp_test_support::protocol::initialize_request;
use arkts_lsp_test_support::protocol::notify;
use arkts_lsp_test_support::protocol::receive_response;
use arkts_lsp_test_support::protocol::receive_result;
use arkts_lsp_test_support::protocol::request;
use arkts_lsp_test_support::protocol::shutdown_session;
use arkts_lsp_test_support::protocol::spawn_server;
use arkts_lsp_test_support::protocol::uri;
use lsp_types::{
    InitializeResult, LinkedEditingRangeParams, LinkedEditingRangeServerCapabilities,
    SelectionRange, SelectionRangeParams, SelectionRangeProviderCapability, TextDocumentIdentifier,
    TextDocumentItem, TextDocumentPositionParams,
};
use serde_json::Value;

const INITIALIZE_ID: i32 = 1;

fn fixture_project() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/lsp/n6-import/project")
}

/// Start a session over a copy of the fixture project and assert the advertised
/// capability set the two handlers justify.
fn start_session() -> (
    tempfile::TempDir,
    lsp_server::Connection,
    std::thread::JoinHandle<anyhow::Result<()>>,
    String,
) {
    let temp = tempfile::tempdir().expect("tempdir");
    let root = temp.path().join("project");
    copy_dir(&fixture_project(), &root);
    let config = ServerConfig::new(
        root.clone(),
        temp.path().join("sdk"),
        temp.path().join("cache"),
    );
    let (connection, handle) = spawn_server(config);
    connection
        .sender
        .send(initialize_request(&root))
        .expect("send initialize");
    let result: InitializeResult =
        serde_json::from_value(receive_result(&connection, INITIALIZE_ID)).expect("initialize");
    assert_eq!(
        result.capabilities.selection_range_provider,
        Some(SelectionRangeProviderCapability::Simple(true)),
        "selectionRange is handled, so it is advertised"
    );
    assert_eq!(
        result.capabilities.linked_editing_range_provider,
        Some(LinkedEditingRangeServerCapabilities::Simple(true)),
        "linkedEditingRange is handled, so it is advertised"
    );
    // The semantic-navigation providers are served since, call
    // hierarchy since and inlay hints since; the
    // still-unimplemented neighbours stay
    // unadvertised.
    assert!(result.capabilities.declaration_provider.is_some());
    assert!(result.capabilities.type_definition_provider.is_some());
    assert!(result.capabilities.implementation_provider.is_some());
    assert!(result.capabilities.inlay_hint_provider.is_some());
    assert_eq!(
        result.capabilities.call_hierarchy_provider,
        Some(lsp_types::CallHierarchyServerCapability::Simple(true)),
        "callHierarchy/* is handled, so it is advertised"
    );

    connection
        .sender
        .send(notify("initialized", lsp_types::InitializedParams {}))
        .expect("send initialized");
    let document_uri = path_to_uri(&root.join("entry/src/main/ets/pages/Index.ets"));
    (temp, connection, handle, document_uri)
}

fn open_document(
    connection: &lsp_server::Connection,
    document_uri: &str,
    version: i32,
    text: &str,
) {
    connection
        .sender
        .send(notify(
            "textDocument/didOpen",
            lsp_types::DidOpenTextDocumentParams {
                text_document: TextDocumentItem {
                    uri: uri(document_uri),
                    language_id: "arkts".to_string(),
                    version,
                    text: text.to_string(),
                },
            },
        ))
        .expect("send didOpen");
}

/// Send a `textDocument/selectionRange` request and return its raw result.
fn selection_result(
    connection: &lsp_server::Connection,
    id: i32,
    document_uri: &str,
    positions: Vec<lsp_types::Position>,
) -> Value {
    connection
        .sender
        .send(request(
            id,
            "textDocument/selectionRange",
            SelectionRangeParams {
                text_document: TextDocumentIdentifier {
                    uri: uri(document_uri),
                },
                positions,
                work_done_progress_params: Default::default(),
                partial_result_params: Default::default(),
            },
        ))
        .expect("send selectionRange");
    receive_result(connection, id)
}

/// The outermost range of one chain: the document.
fn outermost(chain: &SelectionRange) -> lsp_types::Range {
    let mut level = chain;
    while let Some(parent) = level.parent.as_deref() {
        level = parent;
    }
    level.range
}

fn linked_result(
    connection: &lsp_server::Connection,
    id: i32,
    document_uri: &str,
    position: lsp_types::Position,
) -> Value {
    connection
        .sender
        .send(request(
            id,
            "textDocument/linkedEditingRange",
            LinkedEditingRangeParams {
                text_document_position_params: TextDocumentPositionParams {
                    text_document: TextDocumentIdentifier {
                        uri: uri(document_uri),
                    },
                    position,
                },
                work_done_progress_params: Default::default(),
            },
        ))
        .expect("send linkedEditingRange");
    receive_result(connection, id)
}

/// One chain as the source text each level covers, innermost first.
fn chain_texts(source: &str, chain: &SelectionRange) -> Vec<String> {
    let mut texts = Vec::new();
    let mut level = Some(chain);
    while let Some(current) = level {
        let start = offset_at(source, current.range.start);
        let end = offset_at(source, current.range.end);
        texts.push(source[start..end].to_string());
        level = current.parent.as_deref();
    }
    texts
}

#[test]
fn selection_range_round_trip_answers_nested_chains_per_position() {
    let (temp, connection, handle, document_uri) = start_session();
    let source = concat!(
        "const total = alpha * beta;\n",
        "const label = '😀';\n",
        "outer: for (const item of items) {\n",
        "  if (item) break outer;\n",
        "}\n",
    );
    open_document(&connection, &document_uri, 1, source);

    let beta = position_at(source, source.find("beta").expect("beta"));
    let emoji = position_at(source, source.find("😀").expect("emoji") + "😀".len());
    let chain: Vec<SelectionRange> = serde_json::from_value(selection_result(
        &connection,
        10,
        &document_uri,
        vec![beta, emoji],
    ))
    .expect("a selection chain list");
    assert_eq!(chain.len(), 2, "one chain per requested position");

    let levels = chain_texts(source, &chain[0]);
    assert_eq!(
        levels,
        vec![
            "beta".to_string(),
            "alpha * beta".to_string(),
            "total = alpha * beta".to_string(),
            "const total = alpha * beta;".to_string(),
            source.to_string(),
        ],
        "token, expression, initializer, statement, document"
    );
    // The emoji is two UTF-16 units: the literal's range counts them.
    let literal = &chain[1].range;
    assert_eq!(literal.end.character - literal.start.character, 4);
    assert_eq!(chain_texts(source, &chain[1])[0], "'😀'");
    // Order is the request's, and each chain is strictly nested.
    for chain in &chain {
        let mut level = Some(chain);
        let mut previous: Option<&SelectionRange> = None;
        while let Some(current) = level {
            if let Some(inner) = previous {
                assert!(
                    (current.range.start.line, current.range.start.character)
                        <= (inner.range.start.line, inner.range.start.character)
                        && (inner.range.end.line, inner.range.end.character)
                            <= (current.range.end.line, current.range.end.character),
                    "a parent range contains its child: {:?} vs {:?}",
                    inner.range,
                    current.range
                );
                assert_ne!(inner.range, current.range);
            }
            previous = Some(current);
            level = current.parent.as_deref();
        }
    }

    // The range that ends the request is the whole document in UTF-16 columns.
    assert_eq!(
        outermost(&chain[0]),
        lsp_types::Range {
            start: lsp_types::Position {
                line: 0,
                character: 0,
            },
            end: position_at(source, source.len()),
        }
    );

    shutdown_session(&connection);
    handle.join().expect("server thread").expect("clean exit");
    drop(temp);
}

#[test]
fn linked_editing_round_trip_reports_the_proven_pair_only() {
    let (temp, connection, handle, document_uri) = start_session();
    let source = concat!(
        "outer: for (const item of items) {\n",
        "  if (item) break outer;\n",
        "  if (!item) continue outer;\n",
        "}\n",
        "const outerValue = 1;\n",
    );
    open_document(&connection, &document_uri, 1, source);

    let declaration = position_at(source, source.find("outer").expect("label"));
    let answer: Option<lsp_types::LinkedEditingRanges> =
        serde_json::from_value(linked_result(&connection, 20, &document_uri, declaration))
            .expect("linked ranges or null");
    let answer = answer.expect("the label pair");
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

    // A same-named identifier is not part of the pair.
    let lookalike = position_at(source, source.find("outerValue").expect("lookalike"));
    let answer: Option<Value> =
        serde_json::from_value(linked_result(&connection, 21, &document_uri, lookalike))
            .expect("null");
    assert_eq!(answer, None, "an ordinary identifier is not a linked pair");

    // The shared label resolver pairs a jump nested in a function, so the wire
    // answer does too — the same pairing `references` reports.
    let source = "outer: for (;;) { const run = () => { break outer; }; }\n";
    open_document(&connection, &document_uri, 2, source);
    let declaration = position_at(source, source.find("outer").expect("label"));
    let answer: Option<lsp_types::LinkedEditingRanges> =
        serde_json::from_value(linked_result(&connection, 22, &document_uri, declaration))
            .expect("linked ranges or null");
    assert_eq!(
        answer
            .expect("the closure jump is paired by the label index")
            .ranges
            .len(),
        2
    );

    // A Unicode label answers its pair without a pattern: a client only mirrors
    // text matching an advertised pattern whole, and the ASCII pattern does not
    // match this name.
    let source = "循环: for (;;) { break 循环; }\n";
    open_document(&connection, &document_uri, 3, source);
    let declaration = position_at(source, source.find("循环").expect("label"));
    let answer: Option<lsp_types::LinkedEditingRanges> =
        serde_json::from_value(linked_result(&connection, 23, &document_uri, declaration))
            .expect("linked ranges or null");
    let answer = answer.expect("the Unicode label pair");
    assert_eq!(answer.ranges.len(), 2);
    assert_eq!(answer.word_pattern, None, "no pattern it does not match");

    shutdown_session(&connection);
    handle.join().expect("server thread").expect("clean exit");
    drop(temp);
}

#[test]
fn a_configuration_document_and_a_closed_buffer_answer_null() {
    let (temp, connection, handle, document_uri) = start_session();
    open_document(&connection, &document_uri, 1, "const a = 1;\n");

    // `.json5` is the configuration pipeline's: neither capability owns it.
    let json5_uri = path_to_uri(
        &temp
            .path()
            .join("project/entry/src/main/ets/pages/config.json5"),
    );
    open_document(&connection, &json5_uri, 1, "{ name: 'page' }\n");
    assert_eq!(
        selection_result(
            &connection,
            30,
            &json5_uri,
            vec![lsp_types::Position {
                line: 0,
                character: 2
            }]
        ),
        Value::Null
    );
    assert_eq!(
        linked_result(
            &connection,
            31,
            &json5_uri,
            lsp_types::Position {
                line: 0,
                character: 2
            }
        ),
        Value::Null
    );

    // A buffer that was open and is then closed answers null in both
    // capabilities: a closed source document has a published input but no
    // caret, and the policy withholds the answer.
    let caret = lsp_types::Position {
        line: 0,
        character: 6,
    };
    assert_ne!(
        selection_result(&connection, 33, &document_uri, vec![caret]),
        Value::Null,
        "the open buffer answers"
    );
    connection
        .sender
        .send(notify(
            "textDocument/didClose",
            lsp_types::DidCloseTextDocumentParams {
                text_document: lsp_types::TextDocumentIdentifier {
                    uri: uri(&document_uri),
                },
            },
        ))
        .expect("send didClose");
    assert_eq!(
        selection_result(&connection, 34, &document_uri, vec![caret]),
        Value::Null,
        "a closed buffer has no selection answer"
    );
    assert_eq!(
        linked_result(&connection, 35, &document_uri, caret),
        Value::Null,
        "and no linked-editing answer"
    );

    // Asked about a buffer that was never opened: null, never an error.
    let unopened = path_to_uri(
        &temp
            .path()
            .join("project/entry/src/main/ets/pages/Other.ets"),
    );
    assert_eq!(
        selection_result(
            &connection,
            36,
            &unopened,
            vec![lsp_types::Position {
                line: 0,
                character: 0
            }]
        ),
        Value::Null
    );

    shutdown_session(&connection);
    handle.join().expect("server thread").expect("clean exit");
    drop(temp);
}

#[test]
fn an_edit_replaces_the_linked_answer() {
    let (temp, connection, handle, document_uri) = start_session();
    let source = "loop: for (;;) { break loop; }\n";
    open_document(&connection, &document_uri, 1, source);
    let declaration = position_at(source, source.find("loop").expect("label"));
    let before: Option<lsp_types::LinkedEditingRanges> =
        serde_json::from_value(linked_result(&connection, 40, &document_uri, declaration))
            .expect("linked ranges");
    assert_eq!(before.expect("pair").ranges.len(), 2);

    connection
        .sender
        .send(notify(
            "textDocument/didChange",
            lsp_types::DidChangeTextDocumentParams {
                text_document: lsp_types::VersionedTextDocumentIdentifier {
                    uri: uri(&document_uri),
                    version: 2,
                },
                content_changes: vec![lsp_types::TextDocumentContentChangeEvent {
                    range: Some(lsp_types::Range {
                        start: position_at(source, 0),
                        end: position_at(source, "loop".len()),
                    }),
                    range_length: None,
                    text: "renamed".to_string(),
                }],
            },
        ))
        .expect("send didChange");

    // The jump still spells the old name, so the pair is gone; a reused answer
    // would still report the pre-edit ranges.
    assert_eq!(
        linked_result(&connection, 41, &document_uri, declaration),
        Value::Null
    );
    // Selection expansion answers from the edited text.
    let chain: Vec<SelectionRange> = serde_json::from_value(selection_result(
        &connection,
        42,
        &document_uri,
        vec![declaration],
    ))
    .expect("chain");
    assert_eq!(
        chain_texts("renamed: for (;;) { break loop; }\n", &chain[0])[0],
        "renamed"
    );

    shutdown_session(&connection);
    handle.join().expect("server thread").expect("clean exit");
    drop(temp);
}

#[test]
fn the_unimplemented_neighbours_stay_method_not_found() {
    let (temp, connection, handle, document_uri) = start_session();
    open_document(&connection, &document_uri, 1, "const a = 1;\n");
    for (id, method) in [
        (51, "textDocument/inlineValue"),
        (52, "textDocument/moniker"),
    ] {
        connection
            .sender
            .send(request(id, method, serde_json::json!({})))
            .expect("send");
        let response = receive_response(&connection, id);
        let error = response
            .response_result
            .expect_err("the method is not implemented");
        assert_eq!(
            error.code,
            lsp_server::ErrorCode::MethodNotFound as i32,
            "{method} must not be served"
        );
    }
    shutdown_session(&connection);
    handle.join().expect("server thread").expect("clean exit");
    drop(temp);
}
