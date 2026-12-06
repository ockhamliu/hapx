//! Protocol contract test for `textDocument/documentHighlight` over an
//! in-memory LSP connection (design §8.4, gap plan §6 P5): the capability is
//! advertised exactly when the implementation, the feature tests
//! (`tests/features/document_highlight.rs`), and this round trip all exist.
//!
//! The fixture project (`tests/fixtures/lsp/n6-import/project`) is copied
//! into a fresh tempdir so the session never writes into the repository; the
//! entry document is opened over the wire and every answer is asserted on the
//! JSON the server actually sent. Nothing here uses `aceProject/*` or any
//! other private protocol: the request is standard LSP 3.17, and the
//! unimplemented neighbours (including the DevEco-specific project method) are
//! asserted to stay `MethodNotFound`.

use std::path::{Path, PathBuf};
use std::thread::JoinHandle;

use arkts_lsp::ServerConfig;
use arkts_lsp::text::path_to_uri;
use arkts_lsp_test_support::coords::position_at;
use arkts_lsp_test_support::fixtures::copy_dir;
use arkts_lsp_test_support::protocol::notify;
use arkts_lsp_test_support::protocol::receive_response;
use arkts_lsp_test_support::protocol::request;
use arkts_lsp_test_support::protocol::uri;
use lsp_server::{Connection, Message};
use lsp_types::OneOf;
use serde_json::{Value, json};

// ---------------------------------------------------------------- fixture

fn fixture_project() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/lsp/n6-import/project")
}

fn start_server() -> (
    tempfile::TempDir,
    Connection,
    JoinHandle<anyhow::Result<()>>,
) {
    let temp = tempfile::tempdir().expect("tempdir");
    let root = temp.path().join("project");
    copy_dir(&fixture_project(), &root);
    let config = ServerConfig::new(root, temp.path().join("sdk"), temp.path().join("cache"));
    let (server, client) = Connection::memory();
    let handle = std::thread::spawn(move || arkts_lsp::server::run_connection(server, config));
    (temp, client, handle)
}

/// The fixture's entry document path under a live session's tempdir.
fn entry_path(temp: &tempfile::TempDir) -> PathBuf {
    temp.path()
        .join("project/entry/src/main/ets/pages/Index.ets")
}

fn initialize(connection: &Connection, root: &Path) {
    let params = lsp_types::InitializeParams {
        capabilities: lsp_types::ClientCapabilities::default(),
        workspace_folders: Some(vec![lsp_types::WorkspaceFolder {
            uri: uri(&path_to_uri(root)),
            name: "fixture".to_string(),
        }]),
        ..lsp_types::InitializeParams::default()
    };
    connection
        .sender
        .send(request(1, "initialize", params))
        .unwrap();
    let response = receive_response(connection, 1);
    let result: lsp_types::InitializeResult =
        serde_json::from_value(response.response_result.unwrap()).unwrap();
    assert_eq!(
        result.server_info.as_ref().map(|info| info.name.as_str()),
        Some("arkts-lsp")
    );

    // M3-a: document highlight is advertised because the handler, the
    // feature-level tests, and this round trip all exist.
    assert_eq!(
        result.capabilities.document_highlight_provider,
        Some(OneOf::Left(true))
    );
    // The semantic-navigation providers are advertised with their handlers
    // call hierarchy with its three handlers, and
    // inlay hints since. Type hierarchy stays absent.
    // Semantic tokens *are* advertised now, with only the full
    // form; `protocol_semantic_tokens.rs` owns that contract.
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
        .unwrap();
}

fn open_document(connection: &Connection, document_uri: &str, version: i32, text: &str) {
    connection
        .sender
        .send(notify(
            "textDocument/didOpen",
            lsp_types::DidOpenTextDocumentParams {
                text_document: lsp_types::TextDocumentItem {
                    uri: uri(document_uri),
                    language_id: "arkts".to_string(),
                    version,
                    text: text.to_string(),
                },
            },
        ))
        .unwrap();
}

fn shutdown(connection: &Connection, handle: JoinHandle<anyhow::Result<()>>) {
    connection
        .sender
        .send(request(90, "shutdown", Value::Null))
        .unwrap();
    assert!(receive_response(connection, 90).response_result.is_ok());
    connection.sender.send(notify("exit", Value::Null)).unwrap();
    handle.join().expect("server thread").expect("clean exit");
}

/// The caret at the first whole-word `needle` of `source`.
fn caret(source: &str, needle: &str) -> lsp_types::Position {
    let is_word = |byte: u8| byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'$';
    let bytes = source.as_bytes();
    let offset = source
        .match_indices(needle)
        .map(|(at, _)| at)
        .find(|at| {
            let end = at + needle.len();
            (*at == 0 || !is_word(bytes[at - 1])) && (end == bytes.len() || !is_word(bytes[end]))
        })
        .unwrap_or_else(|| panic!("whole-word needle {needle:?} not present in {source:?}"));
    position_at(source, offset)
}

fn highlight_request(id: i32, document_uri: &str, position: lsp_types::Position) -> Message {
    request(
        id,
        "textDocument/documentHighlight",
        lsp_types::DocumentHighlightParams {
            text_document_position_params: lsp_types::TextDocumentPositionParams {
                text_document: lsp_types::TextDocumentIdentifier {
                    uri: uri(document_uri),
                },
                position,
            },
            work_done_progress_params: lsp_types::WorkDoneProgressParams::default(),
            partial_result_params: lsp_types::PartialResultParams::default(),
        },
    )
}

/// One expected highlight in wire form: kind 3 is write, 2 is read, 1 is
/// text.
fn highlight(line: u32, start: u32, end: u32, kind: u8) -> Value {
    json!({
        "range": {
            "start": {"line": line, "character": start},
            "end": {"line": line, "character": end},
        },
        "kind": kind,
    })
}

/// Send a highlight request and return the raw JSON result.
fn highlight_result(
    connection: &Connection,
    id: i32,
    document_uri: &str,
    position: lsp_types::Position,
) -> Value {
    connection
        .sender
        .send(highlight_request(id, document_uri, position))
        .unwrap();
    receive_response(connection, id)
        .response_result
        .expect("document highlight result")
}

// ---------------------------------------------------------------------------
// Round trip
// ---------------------------------------------------------------------------

const SOURCE: &str = concat!(
    "import { anchor } from './helpers';\n",
    "let total = 0;\n",
    "total = total + 1;\n",
    "const probe = anchor;\n",
    "const stray = missing;\n",
);

#[test]
fn document_highlight_round_trip_reports_ranges_and_kinds() {
    let (temp, connection, handle) = start_server();
    let root = temp.path().join("project");
    initialize(&connection, &root);
    let document_uri = path_to_uri(&entry_path(&temp));
    open_document(&connection, &document_uri, 1, SOURCE);

    // A local: the declaration and the assignment write, the operand reads.
    let expected = json!([
        highlight(1, 4, 9, 3),
        highlight(2, 0, 5, 3),
        highlight(2, 8, 13, 2),
    ]);
    assert_eq!(
        highlight_result(&connection, 10, &document_uri, caret(SOURCE, "total")),
        expected
    );

    // The same answer from a use site, and repeated queries are
    // byte-identical.
    let from_use = highlight_result(
        &connection,
        11,
        &document_uri,
        position_at(SOURCE, SOURCE.rfind("total").expect("a later use")),
    );
    assert_eq!(from_use, expected);
    assert_eq!(
        highlight_result(&connection, 12, &document_uri, caret(SOURCE, "total")),
        expected
    );

    // An import binding: the binding token writes and its use reads. The
    // exported declaration lives in `helpers.ets`; references reports that
    // cross-file location, while document highlight must keep only the
    // in-file occurrences.
    connection
        .sender
        .send(request(
            13,
            "textDocument/references",
            lsp_types::ReferenceParams {
                text_document_position: lsp_types::TextDocumentPositionParams {
                    text_document: lsp_types::TextDocumentIdentifier {
                        uri: uri(&document_uri),
                    },
                    position: caret(SOURCE, "anchor"),
                },
                work_done_progress_params: lsp_types::WorkDoneProgressParams::default(),
                partial_result_params: lsp_types::PartialResultParams::default(),
                context: lsp_types::ReferenceContext {
                    include_declaration: true,
                },
            },
        ))
        .unwrap();
    let references: Vec<lsp_types::Location> = serde_json::from_value(
        receive_response(&connection, 13)
            .response_result
            .expect("references result"),
    )
    .unwrap();
    assert!(
        references
            .iter()
            .any(|location| location.uri.as_str() != document_uri),
        "the fixture's export resolves across files: {references:?}"
    );
    let in_file: Vec<&lsp_types::Location> = references
        .iter()
        .filter(|location| location.uri.as_str() == document_uri)
        .collect();
    assert_eq!(in_file.len(), 2, "two in-file occurrences: {references:?}");

    let anchor = highlight_result(&connection, 14, &document_uri, caret(SOURCE, "anchor"));
    assert_eq!(
        anchor,
        json!([highlight(0, 9, 15, 3), highlight(3, 14, 20, 2)]),
        "cross-file occurrences are never part of a document highlight"
    );

    shutdown(&connection, handle);
}

// ---------------------------------------------------------------------------
// Empty shapes and robustness
// ---------------------------------------------------------------------------

#[test]
fn document_highlight_empty_shapes_and_out_of_range_positions() {
    let (temp, connection, handle) = start_server();
    let root = temp.path().join("project");
    initialize(&connection, &root);
    let document_uri = path_to_uri(&entry_path(&temp));
    open_document(&connection, &document_uri, 1, SOURCE);

    // A keyword, a string literal, an unbound identifier, and the module
    // specifier: the empty array shape, never null and never an error.
    for (id, position) in [
        (20, caret(SOURCE, "import")),
        (21, caret(SOURCE, "helpers")),
        (22, caret(SOURCE, "missing")),
    ] {
        assert_eq!(
            highlight_result(&connection, id, &document_uri, position),
            json!([]),
            "position {position:?} has nothing to highlight"
        );
    }

    // Positions past the end of the document clamp and answer empty instead
    // of failing the request.
    for (id, position) in [
        (23, lsp_types::Position::new(99, 99)),
        (24, lsp_types::Position::new(0, 1000)),
        (25, lsp_types::Position::new(5, 0)),
    ] {
        assert_eq!(
            highlight_result(&connection, id, &document_uri, position),
            json!([]),
            "out-of-range position {position:?} must stay empty"
        );
    }

    // A document that was never opened: no panic, no result.
    let unopened = path_to_uri(
        &temp
            .path()
            .join("project/entry/src/main/ets/pages/Other.ets"),
    );
    assert_eq!(
        highlight_result(&connection, 26, &unopened, lsp_types::Position::new(0, 0)),
        json!([])
    );

    // An empty document and a caret at its only position: still the empty
    // shape.
    open_document(&connection, &document_uri, 2, "");
    assert_eq!(
        highlight_result(
            &connection,
            27,
            &document_uri,
            lsp_types::Position::new(0, 0)
        ),
        json!([])
    );

    shutdown(&connection, handle);
}

// ---------------------------------------------------------------------------
// Unimplemented methods
// ---------------------------------------------------------------------------

#[test]
fn unknown_and_private_methods_stay_method_not_found() {
    let (temp, connection, handle) = start_server();
    let root = temp.path().join("project");
    initialize(&connection, &root);
    let document_uri = path_to_uri(&entry_path(&temp));
    open_document(&connection, &document_uri, 1, SOURCE);

    // The M3 neighbours this server does not implement stay MethodNotFound,
    // exactly like the DevEco-specific project method (standard LSP 3.17
    // only). The semantic-token requests (full, range and full/delta) are
    // implemented and asserted in `protocol_semantic_tokens.rs`;
    // `textDocument/implementation` is served since and
    // `textDocument/prepareCallHierarchy` since and
    // `textDocument/inlayHint` since; all are asserted elsewhere, so
    // the list keeps only methods this server still refuses.
    for (id, method) in [
        (33, "textDocument/inlineValue"),
        (34, "textDocument/moniker"),
        (35, "aceProject/getProjectInfo"),
    ] {
        connection
            .sender
            .send(request(id, method, json!({})))
            .unwrap();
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

    shutdown(&connection, handle);
}
