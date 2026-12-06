//! Protocol contract for type hierarchy: the initialize wire
//! declares the standard 3.17 `typeHierarchyProvider` field, and the three
//! requests round-trip through the real dispatcher.
//!
//! The fixture is a minimal two-file project over an in-memory LSP
//! connection; the base file is never opened, so the answers also pin that a
//! closed project file participates read-only.

use std::path::{Path, PathBuf};
use std::thread::JoinHandle;

use arkts_lsp::ServerConfig;
use arkts_lsp_test_support::coords::position_of;
use arkts_lsp_test_support::protocol::{
    initialize_request, initialize_request_with_capabilities, initialized, receive_response,
    request, send_did_open, shutdown_session,
};
use lsp_server::Connection;
use lsp_types::{
    TextDocumentIdentifier, TextDocumentPositionParams, TypeHierarchyItem,
    TypeHierarchyPrepareParams, TypeHierarchySupertypesParams,
};
use serde_json::{Value, json};

const BASE: &str =
    "export class Base {}\nexport interface Named extends Runner {}\nexport interface Runner {}\n";
const DERIVED: &str =
    "import { Base, Named } from './base';\nexport class Sub extends Base implements Named {}\n";
const MAIN: &str = "import { Sub } from './derived';\nlet value: Sub = new Sub();\n";

fn project() -> (tempfile::TempDir, PathBuf) {
    let temp = tempfile::tempdir().expect("tempdir");
    let root = temp.path().join("project");
    std::fs::create_dir_all(root.join("entry/src/main/ets")).expect("create project dirs");
    std::fs::write(
        root.join("build-profile.json5"),
        "{\n  \"modules\": [\n    { \"name\": \"entry\", \"srcPath\": \"./entry\", \"targets\": [{ \"name\": \"default\" }] }\n  ]\n}\n",
    )
    .expect("write build profile");
    std::fs::write(
        root.join("entry/src/main/module.json5"),
        "{\n  \"name\": \"entry\",\n  \"type\": \"entry\",\n  \"srcEntry\": \"./ets/main.ets\"\n}\n",
    )
    .expect("write module manifest");
    std::fs::write(root.join("entry/src/main/ets/base.ets"), BASE).expect("write base");
    std::fs::write(root.join("entry/src/main/ets/derived.ets"), DERIVED).expect("write derived");
    std::fs::write(root.join("entry/src/main/ets/main.ets"), MAIN).expect("write main");
    (temp, root)
}

fn start() -> (
    tempfile::TempDir,
    Connection,
    JoinHandle<anyhow::Result<()>>,
) {
    let (temp, root) = project();
    let config = ServerConfig::new(root, temp.path().join("sdk"), temp.path().join("cache"));
    let (server, client) = Connection::memory();
    let handle = std::thread::spawn(move || arkts_lsp::server::run_connection(server, config));
    (temp, client, handle)
}

fn initialize(connection: &Connection, root: &Path) -> Value {
    connection
        .sender
        .send(initialize_request(root))
        .expect("send initialize");
    let response = receive_response(connection, 1);
    response.response_result.expect("initialize succeeds")
}

#[test]
fn initialize_declares_type_hierarchy_with_the_standard_field() {
    let (temp, connection, handle) = start();
    let root = temp.path().join("project");
    let result = initialize(&connection, &root);
    assert_eq!(
        result["capabilities"]["typeHierarchyProvider"],
        Value::Bool(true),
        "the standard 3.17 field must be present"
    );
    assert!(
        result["capabilities"].get("experimental").is_none(),
        "type hierarchy must not be hidden in experimental"
    );
    connection
        .sender
        .send(initialized())
        .expect("send initialized");
    shutdown_session(&connection);
    handle.join().expect("server thread").expect("clean exit");
}

#[test]
fn prepare_supertypes_and_subtypes_round_trip() {
    let (temp, connection, handle) = start();
    let root = temp.path().join("project");
    let _ = initialize(&connection, &root);
    connection
        .sender
        .send(initialized())
        .expect("send initialized");
    send_did_open(&connection, &root.join("entry/src/main/ets/main.ets"), MAIN);

    let prepare = TypeHierarchyPrepareParams {
        text_document_position_params: TextDocumentPositionParams {
            text_document: TextDocumentIdentifier {
                uri: arkts_lsp_test_support::protocol::uri_of(
                    &root.join("entry/src/main/ets/main.ets"),
                ),
            },
            position: position_of(MAIN, "Sub", 0),
        },
        work_done_progress_params: Default::default(),
    };
    connection
        .sender
        .send(request(2, "textDocument/prepareTypeHierarchy", prepare))
        .expect("send prepare");
    let response = receive_response(&connection, 2);
    let items: Vec<TypeHierarchyItem> =
        serde_json::from_value(response.response_result.expect("prepare succeeds"))
            .expect("items decode");
    assert_eq!(items.len(), 1);
    assert_eq!(items[0].name, "Sub");
    // The item's detail/range/selection come from the same symbol projection
    // outline and hover use, not from a second mapping.
    assert!(
        items[0]
            .detail
            .as_deref()
            .is_some_and(|detail| detail.contains("Sub")),
        "detail must describe the declaration: {:?}",
        items[0].detail
    );
    assert_eq!(items[0].range.start.line, 1);
    assert_eq!(items[0].range.start.character, 0);
    assert_eq!(items[0].selection_range.start.line, 1);
    assert_eq!(items[0].selection_range.start.character, 13);
    assert_eq!(items[0].selection_range.end.character, 16);

    let supertypes = TypeHierarchySupertypesParams {
        item: items[0].clone(),
        work_done_progress_params: Default::default(),
        partial_result_params: Default::default(),
    };
    connection
        .sender
        .send(request(3, "typeHierarchy/supertypes", supertypes))
        .expect("send supertypes");
    let response = receive_response(&connection, 3);
    let supers: Vec<TypeHierarchyItem> =
        serde_json::from_value(response.response_result.expect("supertypes succeeds"))
            .expect("supertypes decode");
    assert_eq!(
        supers
            .iter()
            .map(|item| item.name.as_str())
            .collect::<Vec<_>>(),
        ["Base", "Named"]
    );
    assert_eq!(supers[0].range.start.line, 0);
    assert_eq!(supers[0].selection_range.start.character, 13);
    assert_eq!(supers[1].range.start.line, 1);
    assert_eq!(supers[1].selection_range.start.character, 17);
    assert!(
        supers.iter().all(|item| item
            .detail
            .as_deref()
            .is_some_and(|detail| !detail.is_empty())),
        "every projected item carries its shared detail"
    );

    let subtypes = lsp_types::TypeHierarchySubtypesParams {
        item: supers[0].clone(),
        work_done_progress_params: Default::default(),
        partial_result_params: Default::default(),
    };
    connection
        .sender
        .send(request(4, "typeHierarchy/subtypes", subtypes))
        .expect("send subtypes");
    let response = receive_response(&connection, 4);
    let subs: Vec<TypeHierarchyItem> =
        serde_json::from_value(response.response_result.expect("subtypes succeeds"))
            .expect("subtypes decode");
    assert_eq!(
        subs.iter()
            .map(|item| item.name.as_str())
            .collect::<Vec<_>>(),
        ["Sub"]
    );

    shutdown_session(&connection);
    handle.join().expect("server thread").expect("clean exit");
}

#[test]
fn a_client_without_type_hierarchy_capability_still_gets_the_static_advertisement() {
    let (temp, connection, handle) = start();
    let root = temp.path().join("project");
    // The client capability is only a statement about the client. The server's
    // 3.17 field is static, so a client that advertises nothing must still
    // receive it (and the requests it then sends must be served).
    let client = lsp_types::ClientCapabilities::default();
    assert!(
        client
            .text_document
            .as_ref()
            .and_then(|document| document.type_hierarchy.as_ref())
            .is_none(),
        "the fixture client declares no typeHierarchy support"
    );
    connection
        .sender
        .send(initialize_request_with_capabilities(&root, client))
        .expect("send initialize");
    let result = receive_response(&connection, 1)
        .response_result
        .expect("initialize succeeds");
    assert_eq!(result["capabilities"]["typeHierarchyProvider"], json!(true));
    connection
        .sender
        .send(initialized())
        .expect("send initialized");
    send_did_open(&connection, &root.join("entry/src/main/ets/main.ets"), MAIN);
    let prepare = TypeHierarchyPrepareParams {
        text_document_position_params: TextDocumentPositionParams {
            text_document: TextDocumentIdentifier {
                uri: arkts_lsp_test_support::protocol::uri_of(
                    &root.join("entry/src/main/ets/main.ets"),
                ),
            },
            position: position_of(MAIN, "Sub", 0),
        },
        work_done_progress_params: Default::default(),
    };
    connection
        .sender
        .send(request(2, "textDocument/prepareTypeHierarchy", prepare))
        .expect("send prepare");
    let items: Vec<TypeHierarchyItem> = serde_json::from_value(
        receive_response(&connection, 2)
            .response_result
            .expect("prepare succeeds"),
    )
    .expect("items decode");
    assert_eq!(items.len(), 1);
    assert_eq!(items[0].name, "Sub");
    shutdown_session(&connection);
    handle.join().expect("server thread").expect("clean exit");
}

#[test]
fn a_non_nominal_caret_prepares_nothing() {
    let (temp, connection, handle) = start();
    let root = temp.path().join("project");
    let _ = initialize(&connection, &root);
    connection
        .sender
        .send(initialized())
        .expect("send initialized");
    send_did_open(&connection, &root.join("entry/src/main/ets/main.ets"), MAIN);
    let prepare = TypeHierarchyPrepareParams {
        text_document_position_params: TextDocumentPositionParams {
            text_document: TextDocumentIdentifier {
                uri: arkts_lsp_test_support::protocol::uri_of(
                    &root.join("entry/src/main/ets/main.ets"),
                ),
            },
            position: position_of(MAIN, "value", 0),
        },
        work_done_progress_params: Default::default(),
    };
    connection
        .sender
        .send(request(2, "textDocument/prepareTypeHierarchy", prepare))
        .expect("send prepare");
    let response = receive_response(&connection, 2);
    assert_eq!(
        response.response_result.expect("prepare succeeds"),
        json!(null)
    );
    shutdown_session(&connection);
    handle.join().expect("server thread").expect("clean exit");
}
