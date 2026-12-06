//! Protocol contract test for the call hierarchy over an in-memory
//! LSP connection: `textDocument/prepareCallHierarchy` and the two
//! `callHierarchy/*Calls` requests are advertised exactly because they are
//! served, and the versioned `data` envelope survives the client round trip.
//!
//! The source is opened as an overlay over the shared fixture project, so the
//! test asserts the JSON the server actually sent without writing into the
//! repository.

use std::path::{Path, PathBuf};
use std::thread::JoinHandle;

use arkts_lsp::ServerConfig;
use arkts_lsp::text::path_to_uri;
use arkts_lsp_test_support::coords::{position_at, range_of};
use arkts_lsp_test_support::fixtures::copy_dir;
use arkts_lsp_test_support::protocol::notify;
use arkts_lsp_test_support::protocol::receive_response;
use arkts_lsp_test_support::protocol::request;
use arkts_lsp_test_support::protocol::uri;
use lsp_server::{Connection, Message};
use lsp_types::Position;
use serde_json::Value;

const SOURCE: &str = "\
function callee(): void {}
function caller(): void {
  callee();
}
";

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
        result.capabilities.call_hierarchy_provider,
        Some(lsp_types::CallHierarchyServerCapability::Simple(true)),
        "the three handlers are advertised together"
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

fn caret(source: &str, needle: &str) -> lsp_types::Position {
    let offset = source
        .match_indices(needle)
        .map(|(at, _)| at)
        .next()
        .unwrap_or_else(|| panic!("needle {needle:?} not present"));
    position_at(source, offset)
}

fn prepare_request(id: i32, document_uri: &str, position: lsp_types::Position) -> Message {
    request(
        id,
        "textDocument/prepareCallHierarchy",
        lsp_types::CallHierarchyPrepareParams {
            text_document_position_params: lsp_types::TextDocumentPositionParams {
                text_document: lsp_types::TextDocumentIdentifier {
                    uri: uri(document_uri),
                },
                position,
            },
            work_done_progress_params: Default::default(),
        },
    )
}

fn item_from(response: lsp_server::Response) -> lsp_types::CallHierarchyItem {
    let value = response.response_result.expect("prepare answers");
    let items: Vec<lsp_types::CallHierarchyItem> =
        serde_json::from_value(value).expect("the items deserialize");
    assert_eq!(items.len(), 1);
    items[0].clone()
}

#[test]
fn call_hierarchy_round_trips_through_the_session() {
    let (temp, connection, handle) = start_server();
    let root = temp.path().join("project");
    initialize(&connection, &root);
    let document_uri = path_to_uri(&entry_path(&temp));
    open_document(&connection, &document_uri, 1, SOURCE);

    connection
        .sender
        .send(prepare_request(2, &document_uri, caret(SOURCE, "callee")))
        .unwrap();
    let callee = item_from(receive_response(&connection, 2));
    assert_eq!(callee.name, "callee");
    assert_eq!(
        callee.selection_range,
        range_of(SOURCE, "callee", 0),
        "the item selects the declaration's own name token"
    );
    assert_eq!(
        callee.range.start,
        Position {
            line: 0,
            character: 0
        },
        "the item spans the whole declaration"
    );
    assert_eq!(
        callee.range.end,
        range_of(SOURCE, "callee(): void {}", 0).end,
        "the item ends at the declaration's end"
    );
    assert!(
        callee
            .detail
            .as_deref()
            .is_some_and(|detail| detail.contains("callee")),
        "the declaration headline travels as detail: {:?}",
        callee.detail
    );
    assert!(
        callee.data.is_some(),
        "the item carries the identity envelope"
    );

    connection
        .sender
        .send(request(
            3,
            "callHierarchy/incomingCalls",
            lsp_types::CallHierarchyIncomingCallsParams {
                item: callee,
                work_done_progress_params: Default::default(),
                partial_result_params: Default::default(),
            },
        ))
        .unwrap();
    let incoming = receive_response(&connection, 3);
    let calls: Vec<lsp_types::CallHierarchyIncomingCall> =
        serde_json::from_value(incoming.response_result.expect("incoming answers"))
            .expect("the incoming calls deserialize");
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].from.name, "caller");
    assert_eq!(
        calls[0].from_ranges,
        vec![lsp_types::Range {
            start: lsp_types::Position {
                line: 2,
                character: 2
            },
            end: lsp_types::Position {
                line: 2,
                character: 8
            },
        }]
    );

    connection
        .sender
        .send(request(
            4,
            "callHierarchy/outgoingCalls",
            lsp_types::CallHierarchyOutgoingCallsParams {
                item: calls[0].from.clone(),
                work_done_progress_params: Default::default(),
                partial_result_params: Default::default(),
            },
        ))
        .unwrap();
    let outgoing = receive_response(&connection, 4);
    let callees: Vec<lsp_types::CallHierarchyOutgoingCall> =
        serde_json::from_value(outgoing.response_result.expect("outgoing answers"))
            .expect("the outgoing calls deserialize");
    assert_eq!(callees.len(), 1);
    assert_eq!(callees[0].to.name, "callee");
    assert_eq!(
        callees[0].from_ranges,
        vec![range_of(SOURCE, "callee", 1)],
        "the outgoing call site is the callee token inside the caller"
    );

    shutdown(&connection, handle);
}

#[test]
fn getter_and_setter_round_trip_as_two_items() {
    const ACCESSOR_SOURCE: &str = "\
class Box {
  get doubled(): number {
    return this.compute();
  }

  set doubled(next: number) {
    this.store(next);
  }

  compute(): number {
    return 1;
  }

  store(next: number): void {}
}

function read(box: Box): number {
  return box.doubled;
}

function write(box: Box): void {
  box.doubled = 1;
}
";
    let (temp, connection, handle) = start_server();
    let root = temp.path().join("project");
    initialize(&connection, &root);
    let document_uri = path_to_uri(&entry_path(&temp));
    open_document(&connection, &document_uri, 1, ACCESSOR_SOURCE);

    connection
        .sender
        .send(prepare_request(
            2,
            &document_uri,
            caret_at(ACCESSOR_SOURCE, "doubled", 0),
        ))
        .unwrap();
    let getter = item_from(receive_response(&connection, 2));
    connection
        .sender
        .send(prepare_request(
            3,
            &document_uri,
            caret_at(ACCESSOR_SOURCE, "doubled", 1),
        ))
        .unwrap();
    let setter = item_from(receive_response(&connection, 3));
    assert_eq!(getter.name, "doubled");
    assert_eq!(setter.name, "doubled");
    assert_ne!(getter.data, setter.data, "the pair is two callables");
    assert_ne!(getter.selection_range, setter.selection_range);

    for (id, item, expected, line) in [(4, getter, "compute", 2), (5, setter, "store", 6)] {
        connection
            .sender
            .send(request(
                id,
                "callHierarchy/outgoingCalls",
                lsp_types::CallHierarchyOutgoingCallsParams {
                    item,
                    work_done_progress_params: Default::default(),
                    partial_result_params: Default::default(),
                },
            ))
            .unwrap();
        let outgoing = receive_response(&connection, id);
        let callees: Vec<lsp_types::CallHierarchyOutgoingCall> =
            serde_json::from_value(outgoing.response_result.expect("outgoing answers"))
                .expect("the outgoing calls deserialize");
        assert_eq!(callees.len(), 1);
        assert_eq!(callees[0].to.name, expected);
        assert_eq!(
            callees[0].from_ranges[0].start.line, line,
            "the edge lives in the accessor's own body"
        );
    }

    shutdown(&connection, handle);
}

/// The caret at the `occurrence`-th whole-word `needle` of `source`.
fn caret_at(source: &str, needle: &str, occurrence: usize) -> Position {
    let is_word = |byte: u8| byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'$';
    let bytes = source.as_bytes();
    let offset = source
        .match_indices(needle)
        .map(|(at, _)| at)
        .filter(|at| {
            let end = at + needle.len();
            (*at == 0 || !is_word(bytes[at - 1])) && (end == bytes.len() || !is_word(bytes[end]))
        })
        .nth(occurrence)
        .unwrap_or_else(|| panic!("whole-word needle {needle:?} #{occurrence} not present"));
    position_at(source, offset)
}
