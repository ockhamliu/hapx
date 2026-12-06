//! Protocol contract tests for the N6 close-out capabilities over an
//! in-memory LSP connection (design §8.4): `completionItem/resolve` and the
//! automatic-import `textDocument/codeAction`.
//!
//! The fixture project (`tests/fixtures/lsp/n6-import/project`) is copied
//! into a fresh tempdir so the session never writes into the repository; the
//! entry document is opened over the wire and every answer is asserted on the
//! JSON the server actually sent. Nothing here uses `aceProject/*` or any
//! other private protocol: both requests are standard LSP 3.17, and the
//! capability set is asserted to advertise exactly what is implemented.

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
use lsp_server::Connection;
use lsp_types::{CodeActionKind, CodeActionProviderCapability, CodeActionTriggerKind};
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

    // N6-a: the resolve provider is advertised because the resolve handler,
    // its contract tests, and this round trip all exist.
    let completion = result
        .capabilities
        .completion_provider
        .expect("completion provider");
    assert_eq!(completion.resolve_provider, Some(true));
    assert_eq!(
        completion.trigger_characters,
        Some(vec![
            ".".to_string(),
            "/".to_string(),
            "@".to_string(),
            "\"".to_string(),
        ]),
        "completion triggers cover members/resources, import paths, and config strings"
    );

    // N6-b: exactly one code action kind, and no unimplemented resolve step.
    match result.capabilities.code_action_provider {
        Some(CodeActionProviderCapability::Options(options)) => {
            assert_eq!(
                options.code_action_kinds,
                Some(vec![CodeActionKind::QUICKFIX])
            );
            assert_eq!(options.resolve_provider, None);
        }
        other => panic!("expected code action options, got {other:?}"),
    }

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

fn change_document(connection: &Connection, document_uri: &str, version: i32, text: &str) {
    connection
        .sender
        .send(notify(
            "textDocument/didChange",
            lsp_types::DidChangeTextDocumentParams {
                text_document: lsp_types::VersionedTextDocumentIdentifier {
                    uri: uri(document_uri),
                    version,
                },
                content_changes: vec![lsp_types::TextDocumentContentChangeEvent {
                    range: None,
                    range_length: None,
                    text: text.to_string(),
                }],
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

/// The caret at the first whole-word `needle` of `source`: a substring inside
/// a longer identifier or a module specifier does not count.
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

// ---------------------------------------------------------------------------
// N6-a: completion -> resolve round trip
// ---------------------------------------------------------------------------

const COMPLETION_SOURCE: &str = "import { anchor } from './helpers';\nconst probe = hel";

#[test]
fn completion_item_resolve_round_trip_fills_documentation_and_detail() {
    let (temp, connection, handle) = start_server();
    let root = temp.path().join("project");
    initialize(&connection, &root);
    let document_uri = path_to_uri(&entry_path(&temp));
    open_document(&connection, &document_uri, 1, COMPLETION_SOURCE);

    // The cross-file candidate travels with its data envelope.
    connection
        .sender
        .send(request(
            10,
            "textDocument/completion",
            lsp_types::CompletionParams {
                text_document_position: lsp_types::TextDocumentPositionParams {
                    text_document: lsp_types::TextDocumentIdentifier {
                        uri: uri(&document_uri),
                    },
                    position: position_at(COMPLETION_SOURCE, COMPLETION_SOURCE.len()),
                },
                work_done_progress_params: lsp_types::WorkDoneProgressParams::default(),
                partial_result_params: lsp_types::PartialResultParams::default(),
                context: None,
            },
        ))
        .unwrap();
    let response = receive_response(&connection, 10);
    let result = response.response_result.expect("completion result");
    // The answer is the protocol's `CompletionList`, and `isIncomplete` is the
    // feature's real completeness verdict: `initialize` has preloaded this
    // project and no surface truncated, so the client may keep the list.
    assert_eq!(
        result["isIncomplete"],
        json!(false),
        "a preloaded, untruncated completion list is authoritative"
    );
    let items: Vec<Value> = serde_json::from_value(result["items"].clone()).unwrap();
    let raw_item = items
        .iter()
        .find(|item| {
            item["label"]
                .as_str()
                .is_some_and(|label| label_head(label) == "helper")
        })
        .expect("the cross-file candidate is offered")
        .clone();
    assert_eq!(
        raw_item["detail"],
        json!("export function helper(): number")
    );
    assert_eq!(raw_item["documentation"], json!("from './helpers'"));
    assert_eq!(
        raw_item["data"]["schema"],
        json!("arkts-lsp/completion-item")
    );
    assert_eq!(raw_item["data"]["version"], json!(3));
    assert_eq!(raw_item["data"]["origin"], json!("import"));
    assert_eq!(raw_item["data"]["exported"], json!("helper"));
    assert_eq!(raw_item["data"]["local"], json!("helper"));
    assert_eq!(raw_item["data"]["form"], json!("named"));
    assert_eq!(raw_item["data"]["specifier"], json!("./helpers"));
    assert_eq!(raw_item["data"]["uri"], json!(document_uri));
    assert_eq!(
        raw_item["data"]["declaration"]["path"], raw_item["data"]["target"],
        "the declaration identity names the declaring file"
    );
    assert!(
        raw_item["additionalTextEdits"].is_array(),
        "the complete edit travels in the initial answer: {raw_item:#?}"
    );

    // Resolve sends the item straight back, as a client does.
    connection
        .sender
        .send(request(11, "completionItem/resolve", raw_item.clone()))
        .unwrap();
    let response = receive_response(&connection, 11);
    let resolved_result = response.response_result.clone().expect("resolve result");
    let resolved: lsp_types::CompletionItem =
        serde_json::from_value(resolved_result.clone()).unwrap();
    assert_eq!(
        resolved.label, "helper(): number",
        "resolve keeps the rendered label the initial answer carried"
    );
    assert_eq!(
        resolved.kind,
        Some(lsp_types::CompletionItemKind::FUNCTION),
        "resolve keeps the kind"
    );
    let resolved_documentation = match resolved.documentation {
        Some(lsp_types::Documentation::String(note)) => note,
        other => panic!("expected string documentation, got {other:?}"),
    };
    assert!(
        resolved_documentation.starts_with("from './helpers'"),
        "got {resolved_documentation:?}"
    );
    assert!(resolved_documentation.contains("Declared in"));
    assert_eq!(
        resolved.detail.as_deref(),
        Some("export function helper(): number"),
        "resolve fills the lazily derived declaration signature"
    );

    // Repeated resolve over the wire is byte-identical.
    connection
        .sender
        .send(request(12, "completionItem/resolve", raw_item.clone()))
        .unwrap();
    let again = receive_response(&connection, 12);
    assert_eq!(
        again.response_result.expect("resolve result"),
        resolved_result,
        "repeated resolve over the wire is byte-identical"
    );

    // A malformed envelope is answered with the item unchanged, never an
    // error: the client's item is the server's only input.
    for (id, malformed) in [
        (13, json!({"label": "helper", "data": "junk"})),
        (14, json!({"label": "helper"})),
        (
            15,
            json!({
                "label": "helper",
                "data": {"schema": "arkts-lsp/other", "version": 1},
            }),
        ),
    ] {
        connection
            .sender
            .send(request(id, "completionItem/resolve", malformed.clone()))
            .unwrap();
        let response = receive_response(&connection, id);
        let returned: Value = response.response_result.expect("resolve result is Ok");
        assert_eq!(returned, malformed, "malformed data leaves the item alone");
    }

    shutdown(&connection, handle);
}

// ---------------------------------------------------------------------------
// N6-b: code action round trip
// ---------------------------------------------------------------------------

// A side-effect import keeps `./helpers` in the published closure and leaves
/// the module without a clause to merge into, so the quickfix is the insertion
/// the assertions below spell out.
const ACTION_SOURCE: &str = "import './helpers';\nconst probe = helper;\n";

#[test]
fn automatic_import_code_action_round_trip() {
    let (temp, connection, handle) = start_server();
    let root = temp.path().join("project");
    initialize(&connection, &root);
    let document_uri = path_to_uri(&entry_path(&temp));
    open_document(&connection, &document_uri, 1, ACTION_SOURCE);

    let code_action = |id: i32,
                       position: lsp_types::Position,
                       only: Option<Vec<CodeActionKind>>,
                       trigger_kind: Option<CodeActionTriggerKind>| {
        request(
            id,
            "textDocument/codeAction",
            lsp_types::CodeActionParams {
                text_document: lsp_types::TextDocumentIdentifier {
                    uri: uri(&document_uri),
                },
                range: lsp_types::Range {
                    start: position,
                    end: position,
                },
                context: lsp_types::CodeActionContext {
                    diagnostics: Vec::new(),
                    only,
                    trigger_kind,
                },
                work_done_progress_params: lsp_types::WorkDoneProgressParams::default(),
                partial_result_params: lsp_types::PartialResultParams::default(),
            },
        )
    };

    // The unresolved identifier yields one quickfix with the exact edit.
    connection
        .sender
        .send(code_action(
            20,
            caret(ACTION_SOURCE, "helper"),
            None,
            Some(CodeActionTriggerKind::INVOKED),
        ))
        .unwrap();
    let response = receive_response(&connection, 20);
    let actions: Vec<lsp_types::CodeActionOrCommand> =
        serde_json::from_value(response.response_result.expect("code action result")).unwrap();
    assert_eq!(actions.len(), 1, "one candidate, one action: {actions:#?}");
    let lsp_types::CodeActionOrCommand::CodeAction(action) = &actions[0] else {
        panic!("expected a literal code action, got {:?}", actions[0]);
    };
    assert_eq!(action.title, "Import 'helper' from './helpers'");
    assert_eq!(action.kind, Some(CodeActionKind::QUICKFIX));
    assert_eq!(action.is_preferred, Some(true));
    assert!(action.diagnostics.is_none());
    assert!(action.command.is_none());
    assert!(action.data.is_none());
    // The change map is consumed rather than borrowed (`Uri` has interior
    // mutability, so the map is collected from a vec).
    let mut changes = action
        .edit
        .clone()
        .expect("the action carries an edit")
        .changes
        .expect("plain changes edit")
        .into_iter()
        .collect::<Vec<_>>();
    assert_eq!(changes.len(), 1);
    let (edited, edits) = changes.pop().expect("one document");
    assert_eq!(edited.as_str(), document_uri);
    assert_eq!(
        edits,
        vec![lsp_types::TextEdit {
            range: lsp_types::Range {
                start: lsp_types::Position {
                    line: 1,
                    character: 0
                },
                end: lsp_types::Position {
                    line: 1,
                    character: 0
                },
            },
            new_text: "import { helper } from './helpers';\n".to_string(),
        }]
    );

    // The quickfix kind filter keeps the action; an unrelated filter answers
    // with an empty array (an array, never null).
    connection
        .sender
        .send(code_action(
            21,
            caret(ACTION_SOURCE, "helper"),
            Some(vec![CodeActionKind::QUICKFIX]),
            Some(CodeActionTriggerKind::AUTOMATIC),
        ))
        .unwrap();
    let response = receive_response(&connection, 21);
    let filtered: Vec<lsp_types::CodeActionOrCommand> =
        serde_json::from_value(response.response_result.expect("filtered result")).unwrap();
    assert_eq!(filtered.len(), 1);

    connection
        .sender
        .send(code_action(
            22,
            caret(ACTION_SOURCE, "helper"),
            Some(vec![CodeActionKind::REFACTOR]),
            None,
        ))
        .unwrap();
    let response = receive_response(&connection, 22);
    assert_eq!(
        response.response_result.expect("filtered result"),
        json!([]),
        "an unrelated kind filter yields the empty array shape"
    );

    // A bound name and a keyword position answer with the same empty shape.
    for (id, position) in [
        (23, caret(ACTION_SOURCE, "probe")),
        (24, caret(ACTION_SOURCE, "import")),
    ] {
        connection
            .sender
            .send(code_action(id, position, None, None))
            .unwrap();
        let response = receive_response(&connection, id);
        assert_eq!(
            response.response_result.expect("empty result"),
            json!([]),
            "position {position:?} offers nothing"
        );
    }

    // Editing the document moves the quickfix with it: the inserted line
    // lands after the import block of the new text.
    const EXTENDED: &str = "// lead\nimport './helpers';\nconst probe = helper;\n";
    change_document(&connection, &document_uri, 2, EXTENDED);
    connection
        .sender
        .send(code_action(
            25,
            caret(EXTENDED, "helper"),
            None,
            Some(CodeActionTriggerKind::INVOKED),
        ))
        .unwrap();
    let response = receive_response(&connection, 25);
    let actions: Vec<lsp_types::CodeActionOrCommand> =
        serde_json::from_value(response.response_result.expect("code action result")).unwrap();
    let lsp_types::CodeActionOrCommand::CodeAction(action) = &actions[0] else {
        panic!("expected a literal code action");
    };
    let mut changes = action
        .edit
        .clone()
        .expect("the action carries an edit")
        .changes
        .expect("plain changes edit")
        .into_iter()
        .collect::<Vec<_>>();
    let (_, edits) = changes.pop().expect("one document");
    assert_eq!(
        edits[0].range.start,
        lsp_types::Position {
            line: 2,
            character: 0
        }
    );
    assert_eq!(edits[0].new_text, "import { helper } from './helpers';\n");

    // Nothing is advertised that is not implemented: there is no code action
    // resolve step, and no private protocol method exists at all (standard
    // LSP 3.17 only).
    for (id, method) in [
        (26, "codeAction/resolve"),
        (27, "aceProject/getProjectInfo"),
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

/// The declaration name an item's label starts with: a rendered label keeps
/// the plain name first (`helper(): number`).
fn label_head(label: &str) -> &str {
    let end = label.find([':', '(', '<']).unwrap_or(label.len());
    &label[..end]
}
