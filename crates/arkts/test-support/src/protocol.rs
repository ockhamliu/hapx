//! Protocol helpers: URI construction, message builders and in-memory LSP
//! sessions.
//!
//! Sessions are driven through `lsp_server::Connection::memory()` — a pair of
//! channels, no stdio, no sleeps, no network. `spawn_server` starts the real
//! dispatcher on a thread and hands back the client end; a test then sends
//! messages with [`request`] / [`notify`] and reads answers with
//! [`receive_response`]. Always finish a session with [`shutdown_session`] so
//! the server thread is joined instead of leaked.
//!
//! URI naming: [`uri`] parses a string into `lsp_types::Uri` (the form every
//! protocol struct wants), [`path_uri`] converts a filesystem path to the
//! `file://` string form, and [`uri_of`] is `path_uri` followed by `uri`.

use std::path::Path;
use std::thread::JoinHandle;

use lsp_server::{Connection, Message, Notification, Request, RequestId, Response};

use arkts_lsp::ServerConfig;
use arkts_lsp::text::path_to_uri;

pub const INITIALIZE_ID: i32 = 1;
pub const SHUTDOWN_ID: i32 = 2;

/// Parse a `file://` URI string into `lsp_types::Uri` (FromStr-based).
pub fn uri(value: &str) -> lsp_types::Uri {
    value.parse().expect("valid URI")
}

/// `file://` URI string for a filesystem path.
pub fn path_uri(path: &str) -> String {
    path_to_uri(Path::new(path))
}

pub fn uri_of(path: &Path) -> lsp_types::Uri {
    path_to_uri(path).parse().expect("valid URI")
}

pub fn initialize_request(workspace: &Path) -> Message {
    initialize_request_with_capabilities(workspace, lsp_types::ClientCapabilities::default())
}

/// [`initialize_request`] with explicit client capabilities.
///
/// A test that needs the server's post-handshake `client/registerCapability`
/// asks for it with [`watched_files_client_capabilities`]; the default request
/// advertises nothing, so the dynamic-registration gate stays closed.
pub fn initialize_request_with_capabilities(
    workspace: &Path,
    capabilities: lsp_types::ClientCapabilities,
) -> Message {
    let params = lsp_types::InitializeParams {
        process_id: None,
        capabilities,
        workspace_folders: Some(vec![lsp_types::WorkspaceFolder {
            uri: uri_of(workspace),
            name: "workspace".to_string(),
        }]),
        ..lsp_types::InitializeParams::default()
    };
    Message::Request(Request::new(
        RequestId::from(INITIALIZE_ID),
        "initialize".to_string(),
        params,
    ))
}

/// The client capabilities a session needs before the server may dynamically
/// register the watched-file notification: LSP 3.17
/// `workspace.didChangeWatchedFiles.dynamicRegistration`.
pub fn watched_files_client_capabilities() -> lsp_types::ClientCapabilities {
    lsp_types::ClientCapabilities {
        workspace: Some(lsp_types::WorkspaceClientCapabilities {
            did_change_watched_files: Some(lsp_types::DidChangeWatchedFilesClientCapabilities {
                dynamic_registration: Some(true),
                relative_pattern_support: None,
            }),
            ..lsp_types::WorkspaceClientCapabilities::default()
        }),
        ..lsp_types::ClientCapabilities::default()
    }
}

pub fn initialized() -> Message {
    notify("initialized", lsp_types::InitializedParams {})
}

pub fn did_open(uri: &str, version: i32, text: &str) -> Message {
    notify(
        "textDocument/didOpen",
        lsp_types::DidOpenTextDocumentParams {
            text_document: lsp_types::TextDocumentItem {
                uri: uri.parse().expect("valid URI"),
                language_id: "arkts".to_string(),
                version,
                text: text.to_string(),
            },
        },
    )
}

/// Send a `textDocument/didOpen` on `connection`.
///
/// The message-building sibling [`did_open`] takes the URI as a string; a
/// protocol test starts from a `Path` (the fixture's file) and has to send the
/// message too, so this is the shape four tests had each copied: it converts
/// the path and reuses [`did_open`] rather than repeating the params.
pub fn send_did_open(connection: &Connection, path: &Path, text: &str) {
    connection
        .sender
        .send(did_open(&path_to_uri(path), 1, text))
        .expect("send didOpen");
}

pub fn did_change(
    uri: &str,
    version: i32,
    changes: Vec<lsp_types::TextDocumentContentChangeEvent>,
) -> Message {
    notify(
        "textDocument/didChange",
        lsp_types::DidChangeTextDocumentParams {
            text_document: lsp_types::VersionedTextDocumentIdentifier {
                uri: uri.parse().expect("valid URI"),
                version,
            },
            content_changes: changes,
        },
    )
}

pub fn did_close(uri: &str) -> Message {
    notify(
        "textDocument/didClose",
        lsp_types::DidCloseTextDocumentParams {
            text_document: lsp_types::TextDocumentIdentifier {
                uri: uri.parse().expect("valid URI"),
            },
        },
    )
}

pub fn shutdown_request() -> Message {
    Message::Request(Request::new(
        RequestId::from(SHUTDOWN_ID),
        "shutdown".to_string(),
        serde_json::Value::Null,
    ))
}

pub fn exit_notification() -> Message {
    Message::Notification(Notification::new(
        "exit".to_string(),
        serde_json::Value::Null,
    ))
}

pub fn document_diagnostic_request(
    id: i32,
    uri: &str,
    previous_result_id: Option<&str>,
) -> Message {
    request(
        id,
        "textDocument/diagnostic",
        lsp_types::DocumentDiagnosticParams {
            text_document: lsp_types::TextDocumentIdentifier {
                uri: uri.parse().expect("valid URI"),
            },
            identifier: None,
            previous_result_id: previous_result_id.map(str::to_string),
            work_done_progress_params: lsp_types::WorkDoneProgressParams::default(),
            partial_result_params: lsp_types::PartialResultParams::default(),
        },
    )
}

pub fn cancel_request(id: i32) -> Message {
    let params = lsp_types::CancelParams {
        id: lsp_types::NumberOrString::Number(id),
    };
    Message::Notification(Notification::new("$/cancelRequest".to_string(), params))
}

/// Build a request message with an arbitrary method and params.
pub fn request<T: serde::Serialize>(id: i32, method: &str, params: T) -> Message {
    Message::Request(Request::new(
        RequestId::from(id),
        method.to_string(),
        params,
    ))
}

/// Build a notification message with an arbitrary method and params.
pub fn notify<T: serde::Serialize>(method: &str, params: T) -> Message {
    Message::Notification(Notification::new(method.to_string(), params))
}

pub fn definition_request(id: i32, uri: &str, position: lsp_types::Position) -> Message {
    request(
        id,
        "textDocument/definition",
        lsp_types::GotoDefinitionParams {
            text_document_position_params: lsp_types::TextDocumentPositionParams {
                text_document: lsp_types::TextDocumentIdentifier {
                    uri: uri.parse().expect("valid URI"),
                },
                position,
            },
            work_done_progress_params: Default::default(),
            partial_result_params: Default::default(),
        },
    )
}

pub fn references_request(
    id: i32,
    uri: &str,
    position: lsp_types::Position,
    include_declaration: bool,
) -> Message {
    request(
        id,
        "textDocument/references",
        lsp_types::ReferenceParams {
            text_document_position: lsp_types::TextDocumentPositionParams {
                text_document: lsp_types::TextDocumentIdentifier {
                    uri: uri.parse().expect("valid URI"),
                },
                position,
            },
            work_done_progress_params: Default::default(),
            partial_result_params: Default::default(),
            context: lsp_types::ReferenceContext {
                include_declaration,
            },
        },
    )
}

pub fn hover_request(id: i32, uri: &str, position: lsp_types::Position) -> Message {
    request(
        id,
        "textDocument/hover",
        lsp_types::HoverParams {
            text_document_position_params: lsp_types::TextDocumentPositionParams {
                text_document: lsp_types::TextDocumentIdentifier {
                    uri: uri.parse().expect("valid URI"),
                },
                position,
            },
            work_done_progress_params: Default::default(),
        },
    )
}

pub fn prepare_rename_request(id: i32, path: &Path, position: lsp_types::Position) -> Message {
    request(
        id,
        "textDocument/prepareRename",
        lsp_types::TextDocumentPositionParams {
            text_document: lsp_types::TextDocumentIdentifier {
                uri: path_to_uri(path).parse().expect("uri"),
            },
            position,
        },
    )
}

pub fn rename_request(
    id: i32,
    path: &Path,
    position: lsp_types::Position,
    new_name: &str,
) -> Message {
    request(
        id,
        "textDocument/rename",
        lsp_types::RenameParams {
            text_document_position: lsp_types::TextDocumentPositionParams {
                text_document: lsp_types::TextDocumentIdentifier {
                    uri: path_to_uri(path).parse().expect("uri"),
                },
                position,
            },
            new_name: new_name.to_string(),
            work_done_progress_params: Default::default(),
        },
    )
}

/// Wait for autonomous SDK/catalog preparation in a fixture that provides an
/// SDK. This is a startup barrier, not a completion request or a sleep.
pub fn await_sdk_warmup(connection: &Connection, passed: &[Message]) {
    fn finished(message: &Message) -> bool {
        matches!(message, Message::Notification(notification)
            if notification.method == "window/logMessage"
                && notification.params["message"].as_str().is_some_and(|text| text.starts_with("SDK completion warmup finished")))
    }
    // A small SDK can finish while await_preload is consuming its barrier.
    // Preserve those frames instead of waiting for a second startup event.
    if passed.iter().any(finished) {
        return;
    }
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    loop {
        let message = connection
            .receiver
            .recv_timeout(deadline.saturating_duration_since(std::time::Instant::now()))
            .expect("SDK startup preparation did not finish within the failure deadline");
        if finished(&message) {
            return;
        }
    }
}

/// Receive messages until `predicate` matches; panics when the connection
/// closes first. Returns the matched message.
pub fn recv_until(connection: &Connection, predicate: impl Fn(&Message) -> bool) -> Message {
    loop {
        match connection.receiver.recv() {
            Ok(message) => {
                if predicate(&message) {
                    return message;
                }
            }
            Err(_) => panic!("connection closed before the expected message arrived"),
        }
    }
}

/// Block until the response to `id` arrives; panics when the connection closes.
pub fn receive_response(connection: &Connection, id: i32) -> Response {
    loop {
        let message = connection.receiver.recv().expect("server response");
        if let Message::Response(response) = message
            && response.id == RequestId::from(id)
        {
            return response;
        }
    }
}

/// Block until the response to `id` arrives and return its result.
pub fn receive_result(connection: &Connection, id: i32) -> serde_json::Value {
    receive_response(connection, id)
        .response_result
        .expect("success response")
}

/// Extract a response id + result; panics if the message is not an OK
/// response with the given id.
pub fn expect_ok_response(message: Message, id: i32) -> (lsp_server::RequestId, serde_json::Value) {
    match message {
        Message::Response(response) => {
            assert_eq!(response.id, RequestId::from(id), "response id mismatch");
            let result = response.response_result.expect("expected success response");
            (response.id, result)
        }
        other => panic!("expected ok response, got {other:?}"),
    }
}

/// Assert the message is an error response with the given code.
pub fn expect_error_response(message: Message, id: i32, code: i32) {
    match message {
        Message::Response(response) => {
            assert_eq!(response.id, RequestId::from(id), "response id mismatch");
            match response.response_result {
                Err(err) => assert_eq!(err.code, code, "error code mismatch: {err:?}"),
                Ok(_) => panic!("expected error response, got success"),
            }
        }
        other => panic!("expected error response, got {other:?}"),
    }
}

/// Send `shutdown` + `exit` on a client connection and join the server thread.
/// The usual last line of a protocol test.
pub fn shutdown_session(connection: &Connection) {
    connection
        .sender
        .send(request(90, "shutdown", serde_json::Value::Null))
        .unwrap();
    receive_response(connection, 90);
    connection
        .sender
        .send(notify("exit", serde_json::Value::Null))
        .unwrap();
}

/// Run the server on `server_connection` in a thread; returns a join handle
/// plus the client connection to drive.
pub fn spawn_server(
    config: ServerConfig,
) -> (Connection, std::thread::JoinHandle<anyhow::Result<()>>) {
    let (server_conn, client_conn) = Connection::memory();
    let handle = std::thread::spawn(move || arkts_lsp::server::run_connection(server_conn, config));
    (client_conn, handle)
}

/// Like [`spawn_server`] but with an explicit loader: the server never touches
/// the disk, which is what makes a protocol test hermetic.
pub fn spawn_server_with_io(
    config: ServerConfig,
    io: std::sync::Arc<dyn arkts_lsp::base_db::LoaderIo>,
) -> (Connection, JoinHandle<anyhow::Result<()>>) {
    let (server_conn, client_conn) = Connection::memory();
    let handle = std::thread::spawn(move || {
        arkts_lsp::server::run_connection_with_io(server_conn, config, io)
    });
    (client_conn, handle)
}

/// Wait until the server has finished the project build its `initialize`
/// started.
///
/// The preload is **stepped** in production: `initialize` returns as soon as the
/// build is in flight, and the state owner advances it by a bounded number of
/// steps per message. A test that wants the "nothing reads after the preload"
/// contract — a protocol test asserting a query performs no provider read — must
/// therefore give the server the messages it needs to finish that build first.
///
/// This settles the **project build** only. The autonomous SDK/package import
/// surface the state owner starts after that build publishes is a second
/// startup phase with reads of its own; a test whose fixture has an import
/// surface to load must settle it too with [`await_sdk_warmup`], or those
/// reads land inside its measurement window.
///
/// Until this existed, those tests measured a *different* thing after the change:
/// the reads they saw after `initialize` were the build's own, done by the first
/// request that arrived. The assertions were still true statements about
/// query-time IO; they were being asked before the preload had happened.
///
/// # Why it pumps, and why it hands the frames back
///
/// Any message advances the build, so the driver is a run of
/// [`$/cancelRequest`] notifications for an id nobody sent: a request-path
/// message, so the state owner advances the build before handling it, and a
/// notification, so the server owes no answer of its own.
///
/// A pump alone is not enough, because sending is asynchronous: the test would
/// read `reads_before` while the pumps were still sitting in the pipe, and count
/// the build's reads anyway. So the run ends with **one** request whose response
/// is the synchronisation point — and every frame that arrives before that
/// response is returned to the caller rather than dropped. That matters: the
/// tests using this helper are exactly the ones that then look for a
/// `client/registerCapability` request or a trace notification, and an earlier
/// version of this helper swallowed those and left them waiting forever.
///
/// The frames come back in arrival order, so a caller that wants them can put
/// them in front of whatever it reads next.
pub fn await_preload(connection: &Connection) -> Vec<Message> {
    for _ in 0..AWAIT_PRELOAD_MESSAGES {
        connection
            .sender
            .send(notify(
                "$/cancelRequest",
                lsp_types::CancelParams {
                    id: lsp_types::NumberOrString::Number(AWAIT_PRELOAD_CANCEL_ID),
                },
            ))
            .expect("send a preload pump");
    }
    // The synchronisation point: the server handles messages in order, so a
    // response to this one proves every pump before it was handled — and
    // therefore that the build advanced as far as the pumps could take it.
    connection
        .sender
        .send(request(
            AWAIT_PRELOAD_SYNC_ID,
            "textDocument/documentSymbol",
            lsp_types::DocumentSymbolParams {
                text_document: lsp_types::TextDocumentIdentifier {
                    uri: "file:///nonexistent-preload-sync".parse().expect("a URI"),
                },
                work_done_progress_params: Default::default(),
                partial_result_params: Default::default(),
            },
        ))
        .expect("send the preload synchronisation request");
    let mut passed = Vec::new();
    loop {
        let message = connection
            .receiver
            .recv()
            .expect("the preload synchronisation response");
        if let Message::Response(response) = &message
            && response.id == RequestId::from(AWAIT_PRELOAD_SYNC_ID)
        {
            return passed;
        }
        passed.push(message);
    }
}

/// The request id [`await_preload`] synchronises on. Negative, so it cannot
/// collide with a test's own ids, which are positive.
const AWAIT_PRELOAD_SYNC_ID: i32 = -2;

/// The id [`await_preload`] cancels: no request ever carries it, so the
/// notification is a pure pump.
const AWAIT_PRELOAD_CANCEL_ID: i32 = -1;

/// How many pump notifications [`await_preload`] sends.
///
/// Generous because each message advances the build by
/// `build_steps_per_message` steps and one step can read one file: the fixture
/// projects a protocol test uses are small, so this is far more than they need,
/// while still being a bound rather than a hang. A client that sent this many
/// `$/cancelRequest`s learned nothing and changed nothing, so the cost of the
/// over-estimate is a few thousand bytes on the pipe.
const AWAIT_PRELOAD_MESSAGES: usize = 512;
