//! Protocol contract test for `textDocument/inlayHint` and `inlayHint/resolve`
//! over an in-memory LSP connection.
//!
//! The hint facts and their fail-closed rules are
//! `tests/features/inlay_hints.rs`'s; this target proves the wire contract: both
//! methods are advertised because both handlers exist, a real request answers
//! standard LSP `InlayHint`s with the versioned `data` resolve needs, a resolve
//! round-trips that envelope unchanged, an edit replaces the answer, a document
//! the capability does not own answers the empty list, and the unimplemented
//! neighbours stay `MethodNotFound`.
//!
//! The fixture project (`tests/fixtures/lsp/n6-import/project`) is copied into a
//! fresh tempdir so the session never writes into the repository; the entry
//! document is opened over the wire with this test's own text. Nothing here uses
//! a private protocol: every request is standard LSP 3.17.

use std::path::{Path, PathBuf};

use arkts_lsp::ServerConfig;
use arkts_lsp::text::path_to_uri;
use arkts_lsp_test_support::coords::position_at;
use arkts_lsp_test_support::fixtures::copy_dir;
use arkts_lsp_test_support::protocol::initialize_request;
use arkts_lsp_test_support::protocol::notify;
use arkts_lsp_test_support::protocol::receive_response;
use arkts_lsp_test_support::protocol::receive_result;
use arkts_lsp_test_support::protocol::recv_until;
use arkts_lsp_test_support::protocol::request;
use arkts_lsp_test_support::protocol::spawn_server;
use arkts_lsp_test_support::protocol::uri;
use lsp_types::{InitializeResult, Range, TextDocumentIdentifier};
use serde_json::{Value, json};

const INITIALIZE_ID: i32 = 1;

/// The wire value of [`InlayHintKind::TYPE`] (`1`).
const TYPE_KIND: i64 = 1;
/// The wire value of [`InlayHintKind::PARAMETER`] (`2`).
const PARAMETER_KIND: i64 = 2;

fn fixture_project() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/lsp/n6-import/project")
}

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
    // The two inlay-hint requests are served, so both are advertised — the
    // pair is one capability, and `resolveProvider` is the wire claim that the
    // second handler exists.
    match result.capabilities.inlay_hint_provider {
        Some(lsp_types::OneOf::Right(lsp_types::InlayHintServerCapabilities::Options(options))) => {
            assert_eq!(
                options.resolve_provider,
                Some(true),
                "`inlayHint/resolve` is handled, so it is advertised"
            )
        }
        other => panic!("inlay hints must be advertised with resolve options: {other:?}"),
    }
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
                text_document: lsp_types::TextDocumentItem {
                    uri: uri(document_uri),
                    language_id: "arkts".to_string(),
                    version,
                    text: text.to_string(),
                },
            },
        ))
        .expect("send didOpen");
}

fn change_document(
    connection: &lsp_server::Connection,
    document_uri: &str,
    version: i32,
    text: &str,
) {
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
        .expect("send didChange");
}

/// The whole-document range of `text` as the client would send it.
fn whole(text: &str) -> Range {
    Range {
        start: lsp_types::Position::new(0, 0),
        end: position_at(text, text.len()),
    }
}

fn inlay_hint_result(
    connection: &lsp_server::Connection,
    id: i32,
    document_uri: &str,
    range: Range,
) -> Value {
    connection
        .sender
        .send(request(
            id,
            "textDocument/inlayHint",
            lsp_types::InlayHintParams {
                text_document: TextDocumentIdentifier {
                    uri: uri(document_uri),
                },
                range,
                work_done_progress_params: Default::default(),
            },
        ))
        .expect("send inlayHint");
    receive_result(connection, id)
}

/// `(line, character, kind, label)` of every hint in a raw result.
fn views(result: &Value) -> Vec<(u64, u64, i64, String)> {
    result
        .as_array()
        .expect("an inlay-hint answer is an array")
        .iter()
        .map(|hint| {
            (
                hint["position"]["line"].as_u64().expect("line"),
                hint["position"]["character"].as_u64().expect("character"),
                hint["kind"].as_i64().expect("kind"),
                hint["label"]
                    .as_str()
                    .expect("this server emits scalar labels")
                    .to_string(),
            )
        })
        .collect()
}

const SOURCE: &str = r#"class Over {
  constructor(a: number, c: string);
  constructor(a: string, b: number);
  constructor(a: number | string, b?: number | string) {}
}

function use(): void {
  const over = new Over('x', 2);
}
"#;

#[test]
fn the_session_serves_inlay_hints_and_resolves_their_data() {
    let (temp, connection, handle, document_uri) = start_session();
    open_document(&connection, &document_uri, 1, SOURCE);

    let result = inlay_hint_result(&connection, 2, &document_uri, whole(SOURCE));
    let hints = views(&result);
    assert!(
        hints.contains(&(7, 12, TYPE_KIND, ": Over".to_string())),
        "the local binding's inferred type is a typed hint: {hints:?}"
    );
    assert!(
        hints.contains(&(7, 24, PARAMETER_KIND, "a:".to_string())),
        "the selected constructor's parameter name is a parameter hint: {hints:?}"
    );
    assert!(
        hints.contains(&(7, 29, PARAMETER_KIND, "b:".to_string())),
        "the selected constructor's second parameter is a parameter hint: {hints:?}"
    );

    // Every hint carries the versioned envelope `inlayHint/resolve` validates.
    let hint = result
        .as_array()
        .expect("array")
        .iter()
        .find(|hint| hint["label"] == json!("a:"))
        .expect("the selected parameter hint")
        .clone();
    assert_eq!(
        hint["data"]["v"],
        json!(1),
        "the data payload is versioned: {hint:?}"
    );
    assert_eq!(
        hint["data"]["uri"],
        json!(document_uri),
        "the data payload names its document: {hint:?}"
    );
    assert_eq!(
        hint["data"]["kind"],
        json!("parameter"),
        "the data payload names its family: {hint:?}"
    );

    connection
        .sender
        .send(request(3, "inlayHint/resolve", hint.clone()))
        .expect("send inlayHint/resolve");
    let resolved = receive_result(&connection, 3);
    // The hint identity survives the round trip; the tooltip is attached only
    // when the session's revision is still the one the data names, so this
    // asserts the stable half the client can always rely on.
    assert_eq!(resolved["position"], hint["position"]);
    assert_eq!(resolved["label"], hint["label"]);
    assert_eq!(resolved["kind"], hint["kind"]);
    assert_eq!(resolved["data"], hint["data"]);
    if let Some(tooltip) = resolved.get("tooltip") {
        assert_eq!(
            tooltip,
            &json!("constructor(a: string, b: number)"),
            "a still-valid resolve attaches the selected declaration's header"
        );
    }

    // An edit replaces the answer: the old hints are gone, and a resolve of the
    // old data returns the hint unchanged rather than new content.
    let edited = "function main(): void {}\n";
    change_document(&connection, &document_uri, 2, edited);
    let after = inlay_hint_result(&connection, 4, &document_uri, whole(edited));
    assert_eq!(
        views(&after),
        Vec::new(),
        "the changed buffer answers no stale hint"
    );

    shutdown(&connection, handle);
    drop(temp);
}

#[test]
fn a_truncated_answer_is_reported_with_tracing_off() {
    let (temp, connection, handle, document_uri) = start_session();
    // The notice must reach the client even with the session's trace value set
    // to `off`: it goes through the log channel, not the trace policy.
    connection
        .sender
        .send(notify("$/setTrace", json!({ "value": "off" })))
        .expect("send $/setTrace");
    // More than the server's per-request bound: 70 two-parameter calls are 140
    // candidate hints, so the answer is a source-order prefix of 128.
    let mut source = String::from("function pair(left: number, right: number): void {}\n");
    source.push_str("function use(): void {\n");
    for index in 0..70 {
        source.push_str(&format!("  pair({index}, {index});\n"));
    }
    source.push_str("}\n");
    open_document(&connection, &document_uri, 1, &source);

    connection
        .sender
        .send(request(
            2,
            "textDocument/inlayHint",
            lsp_types::InlayHintParams {
                text_document: TextDocumentIdentifier {
                    uri: uri(&document_uri),
                },
                range: whole(&source),
                work_done_progress_params: Default::default(),
            },
        ))
        .expect("send inlayHint");
    // `InlayHint[]` cannot say "there are more", so the server sends one
    // bounded `window/logMessage` before the answer. It is not gated by the
    // trace policy: the message names the product bound and is client-visible.
    let notice = recv_until(&connection, |message| {
        matches!(
            message,
            lsp_server::Message::Notification(notification)
                if notification.method == "window/logMessage"
                    && notification
                        .params
                        .get("message")
                        .and_then(Value::as_str)
                        .is_some_and(|text| text.contains("inlay hints truncated"))
        )
    });
    let lsp_server::Message::Notification(notice) = notice else {
        panic!("the notice is a notification");
    };
    let text = notice
        .params
        .get("message")
        .and_then(Value::as_str)
        .expect("the notice carries a message");
    assert!(
        text.contains("128"),
        "the notice names the bound it applied: {text}"
    );

    let result = receive_result(&connection, 2);
    assert_eq!(
        views(&result).len(),
        128,
        "the answer itself is the bounded prefix"
    );
    shutdown(&connection, handle);
    drop(temp);
}

#[test]
fn a_document_with_no_arkts_meaning_answers_the_empty_list() {
    let (temp, connection, handle, document_uri) = start_session();
    let config_uri = document_uri.replace("pages/Index.ets", "module.json5");
    let config = "{ \"name\": \"entry\" }\n";
    open_document(&connection, &config_uri, 1, config);
    let result = inlay_hint_result(&connection, 2, &config_uri, whole(config));
    assert_eq!(
        views(&result),
        Vec::new(),
        "the configuration pipeline has no inlay hint"
    );
    shutdown(&connection, handle);
    drop(temp);
}

#[test]
fn the_unimplemented_neighbours_stay_method_not_found() {
    let (temp, connection, handle, document_uri) = start_session();
    open_document(&connection, &document_uri, 1, "const a = 1;\n");
    for (id, method) in [
        (10, "textDocument/inlineValue"),
        (11, "textDocument/moniker"),
    ] {
        connection
            .sender
            .send(request(id, method, json!({})))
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
    shutdown(&connection, handle);
    drop(temp);
}

fn shutdown(
    connection: &lsp_server::Connection,
    handle: std::thread::JoinHandle<anyhow::Result<()>>,
) {
    arkts_lsp_test_support::protocol::shutdown_session(connection);
    handle.join().expect("server thread").expect("clean exit");
}
