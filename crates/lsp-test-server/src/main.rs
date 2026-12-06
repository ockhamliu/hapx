// Copyright (c) 2026 Ockham Liu
// SPDX-License-Identifier: Apache-2.0

//! Minimal LSP server fixture used by hapx end-to-end tests.
//!
//! The binary is copied into a fake toolchain as the Node executable, so it
//! ignores its arguments and picks a behavior mode from `<cwd>/mock-mode.txt`
//! (falling back to `HAPX_MOCK_MODE`), where `<cwd>` is the HarmonyOS project
//! root the broker started it in. This keeps every end-to-end test free of
//! real Node, a real DevEco installation, and a shell.

use std::io::Write as _;
use std::path::PathBuf;

use lsp_server::{Connection, ErrorCode, Message, Notification, Request, RequestId, Response};
use serde_json::{Value, json};

/// Reads the mock behavior mode from `<cwd>/mock-mode.txt` (trimmed) if it
/// exists, otherwise from `HAPX_MOCK_MODE`, defaulting to `normal`.
fn read_mode() -> String {
    let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    if let Ok(contents) = std::fs::read_to_string(cwd.join("mock-mode.txt")) {
        let mode = contents.trim();
        if !mode.is_empty() {
            return mode.to_owned();
        }
    }
    std::env::var("HAPX_MOCK_MODE").unwrap_or_else(|_| "normal".to_owned())
}

/// Waits for the `initialize` request, replies with fixed capabilities, and
/// prints the two stderr lines the tests observe. Used as the preamble of
/// every mode.
fn initialize_and_print(connection: &Connection, mode: &str) {
    let (initialize_id, params) = loop {
        match connection.receiver.recv() {
            Ok(Message::Request(request)) if request.method == "initialize" => {
                break (request.id, request.params);
            }
            Ok(_) => continue,
            Err(_) => std::process::exit(1),
        }
    };

    let mut capabilities = json!({
        "textDocumentSync": { "openClose": true, "change": 1 },
        "hoverProvider": true,
        "definitionProvider": true,
        "referencesProvider": true,
        "documentSymbolProvider": true,
        "workspaceSymbolProvider": true,
        "executeCommandProvider": { "commands": ["mock.command"] }
    });
    if mode == "code-utf8" {
        capabilities["positionEncoding"] = json!("utf-8");
    }
    if mode.starts_with("code-completion") && mode != "code-completion-unsupported" {
        capabilities["completionProvider"] = json!({
            "triggerCharacters": [".", "'", "/"],
            "resolveProvider": true
        });
    }
    if mode.starts_with("code-rename") && mode != "code-rename-unsupported" {
        capabilities["renameProvider"] = json!({ "prepareProvider": true });
    }
    let result = json!({
        "capabilities": capabilities,
        "serverInfo": { "name": "lsp-test-server", "version": "1.0" }
    });
    connection
        .sender
        .send(Message::Response(Response::new_ok(initialize_id, result)))
        .unwrap();

    let folders: Vec<String> = params
        .get("workspaceFolders")
        .and_then(Value::as_array)
        .map(|folders| {
            folders
                .iter()
                .filter_map(|folder| folder.get("uri").and_then(Value::as_str).map(str::to_owned))
                .collect()
        })
        .unwrap_or_default();
    trace(&json!({ "method": "initialize", "params": params }));
    let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    let diagnostic = format!(
        "mock mode={mode} initialized folders={}\nmock mode={mode} cwd={}\n",
        json!(folders),
        cwd.display()
    );
    // Keep both short diagnostic lines in one pipe write. Multiple fixture
    // processes share the broker's stderr, and separate formatted writes can
    // otherwise interleave at byte boundaries and make assertions flaky.
    std::io::stderr()
        .write_all(diagnostic.as_bytes())
        .expect("write mock diagnostics");
}

/// Returns the last path segment of a `file://` URI, used for diagnostics
/// messages. Kept intentionally simple: no percent-decoding, no dependencies.
fn uri_filename(uri: &str) -> &str {
    let path = uri.strip_prefix("file://").unwrap_or(uri);
    path.rsplit('/')
        .find(|segment| !segment.is_empty())
        .unwrap_or(path)
}

fn send_ok(connection: &Connection, id: RequestId, result: Value) {
    connection
        .sender
        .send(Message::Response(Response::new_ok(id, result)))
        .unwrap();
}

fn send_diagnostics(connection: &Connection, uri: &str, diagnostics: Value) {
    let notification = Notification::new(
        "window/publishDiagnostics".to_owned(),
        json!({ "uri": uri, "diagnostics": diagnostics }),
    );
    connection
        .sender
        .send(Message::Notification(notification))
        .unwrap();
}

fn handle_request(connection: &Connection, request: Request, mode: &str, shutting_down: &mut bool) {
    match request.method.as_str() {
        "textDocument/hover" if mode == "code-unsupported" => {
            connection
                .sender
                .send(Message::Response(Response::new_err(
                    request.id,
                    ErrorCode::MethodNotFound as i32,
                    "not implemented".to_owned(),
                )))
                .unwrap();
        }
        "textDocument/hover" if mode == "code-hang" => {
            // Never answer: the client's timeout/cancellation path must kill it.
        }
        "textDocument/hover" if mode.starts_with("code-") => {
            if mode == "code-empty" {
                send_ok(connection, request.id, Value::Null);
            } else if mode == "code-echo" || mode == "code-utf8" {
                let position = request
                    .params
                    .get("position")
                    .cloned()
                    .unwrap_or(Value::Null);
                send_ok(
                    connection,
                    request.id,
                    json!({
                        "contents": {
                            "kind": "plaintext",
                            "value": format!(
                                "mock hover at line={} character={}",
                                position.get("line").and_then(Value::as_u64).unwrap_or(u64::MAX),
                                position.get("character").and_then(Value::as_u64).unwrap_or(u64::MAX)
                            )
                        }
                    }),
                );
            } else {
                send_ok(
                    connection,
                    request.id,
                    json!({ "contents": { "kind": "plaintext", "value": "mock hover" } }),
                );
            }
        }
        "textDocument/hover" => {
            send_ok(
                connection,
                request.id,
                json!({ "contents": { "kind": "plaintext", "value": "mock hover" } }),
            );
        }
        "textDocument/definition" if mode.starts_with("code-") => {
            if mode == "code-empty" {
                send_ok(connection, request.id, Value::Null);
            } else if mode == "code-echo" {
                let position = request
                    .params
                    .get("position")
                    .cloned()
                    .unwrap_or(json!({ "line": 0, "character": 0 }));
                send_ok(
                    connection,
                    request.id,
                    json!([{
                        "uri": request.params.get("textDocument").and_then(|d| d.get("uri")).cloned().unwrap_or(Value::Null),
                        "range": { "start": position, "end": position }
                    }]),
                );
            } else {
                let uri = request
                    .params
                    .get("textDocument")
                    .and_then(|d| d.get("uri"))
                    .cloned()
                    .unwrap_or(Value::Null);
                send_ok(
                    connection,
                    request.id,
                    json!([{
                        "uri": uri,
                        "range": {
                            "start": { "line": 0, "character": 0 },
                            "end": { "line": 0, "character": 5 }
                        }
                    }]),
                );
            }
        }
        "textDocument/references" if mode.starts_with("code-") => {
            if mode == "code-empty" {
                send_ok(connection, request.id, json!([]));
            } else {
                let uri = request
                    .params
                    .get("textDocument")
                    .and_then(|d| d.get("uri"))
                    .cloned()
                    .unwrap_or(Value::Null);
                send_ok(
                    connection,
                    request.id,
                    json!([
                        {
                            "uri": uri,
                            "range": {
                                "start": { "line": 0, "character": 0 },
                                "end": { "line": 0, "character": 5 }
                            }
                        },
                        {
                            "uri": uri,
                            "range": {
                                "start": { "line": 1, "character": 0 },
                                "end": { "line": 1, "character": 5 }
                            }
                        }
                    ]),
                );
            }
        }
        "textDocument/documentSymbol" if mode.starts_with("code-") => {
            if mode == "code-empty" {
                send_ok(connection, request.id, Value::Null);
            } else {
                send_ok(
                    connection,
                    request.id,
                    json!([{
                        "name": "MockClass",
                        "detail": "mock detail",
                        "kind": 5,
                        "range": {
                            "start": { "line": 0, "character": 0 },
                            "end": { "line": 2, "character": 0 }
                        },
                        "selectionRange": {
                            "start": { "line": 0, "character": 6 },
                            "end": { "line": 0, "character": 15 }
                        },
                        "children": [{
                            "name": "mockMethod",
                            "kind": 6,
                            "range": {
                                "start": { "line": 1, "character": 2 },
                                "end": { "line": 1, "character": 10 }
                            },
                            "selectionRange": {
                                "start": { "line": 1, "character": 2 },
                                "end": { "line": 1, "character": 12 }
                            }
                        }]
                    }]),
                );
            }
        }
        "textDocument/definition" | "textDocument/references" => {
            send_ok(connection, request.id, json!([]))
        }
        "workspace/symbol" => {
            let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
            let cwd_name = cwd
                .file_name()
                .map(|name| name.to_string_lossy().into_owned())
                .unwrap_or_default();
            send_ok(
                connection,
                request.id,
                json!([{
                    "name": format!("MockSymbol-{cwd_name}"),
                    "kind": 12,
                    "location": {
                        "uri": url::Url::from_file_path(cwd.join("entry/src/main/ets/Page.ets")).expect("absolute fixture path").to_string(),
                        "range": {
                            "start": { "line": 0, "character": 0 },
                            "end": { "line": 0, "character": 1 }
                        }
                    }
                }]),
            );
        }
        "textDocument/completion" if mode == "code-completion-hang" => {
            // Never answer: the client's timeout/cancellation path must kill it.
        }
        "textDocument/completion"
            if mode == "code-completion" || mode == "code-completion-no-ready" =>
        {
            let uri = request
                .params
                .get("textDocument")
                .and_then(|document| document.get("uri"))
                .cloned()
                .unwrap_or(Value::Null);
            send_ok(
                connection,
                request.id,
                json!({
                    "isIncomplete": true,
                    "items": [{
                        "label": "answer",
                        "kind": 6,
                        "detail": "const answer = 42",
                        "textEdit": {
                            "range": {
                                "start": { "line": 1, "character": 13 },
                                "end": { "line": 1, "character": 13 }
                            },
                            "newText": "answer"
                        },
                        "additionalTextEdits": [{
                            "range": {
                                "start": { "line": 0, "character": 0 },
                                "end": { "line": 0, "character": 0 }
                            },
                            "newText": "import { answer } from './Util';\n"
                        }],
                        "data": { "mock": true },
                        "documentUri": uri
                    }]
                }),
            );
        }
        "completionItem/resolve"
            if mode == "code-completion" || mode == "code-completion-no-ready" =>
        {
            let mut item = request.params;
            if let Some(object) = item.as_object_mut() {
                // A resolve answer that omits the edits must not erase them:
                // the client keeps the original edits.
                object.remove("textEdit");
                object.remove("additionalTextEdits");
                object.insert("documentation".to_owned(), json!("resolved documentation"));
                object.insert("detail".to_owned(), json!("resolved detail"));
            }
            send_ok(connection, request.id, item);
        }
        "textDocument/completion" if mode == "code-completion-empty" => {
            send_ok(connection, request.id, Value::Null);
        }
        "textDocument/prepareRename" if mode.starts_with("code-rename") => {
            send_ok(
                connection,
                request.id,
                json!({
                    "range": {
                        "start": { "line": 1, "character": 6 },
                        "end": { "line": 1, "character": 11 }
                    },
                    "placeholder": "total"
                }),
            );
        }
        "textDocument/rename" if mode == "code-rename-hang" => {
            // Never answer: the client's timeout/cancellation path must kill it.
        }
        "textDocument/rename" if mode == "code-rename-empty" => {
            send_ok(connection, request.id, Value::Null);
        }
        "textDocument/rename" if mode == "code-rename-stale" => {
            let uri = request
                .params
                .get("textDocument")
                .and_then(|document| document.get("uri"))
                .cloned()
                .unwrap_or(Value::Null);
            send_ok(
                connection,
                request.id,
                json!({
                    "changes": {
                        uri.as_str().unwrap_or_default().to_owned(): [{
                            "range": {
                                "start": { "line": 99, "character": 0 },
                                "end": { "line": 99, "character": 1 }
                            },
                            "newText": "renamed"
                        }]
                    }
                }),
            );
        }
        "textDocument/rename" if mode == "code-rename-overlap" => {
            let uri = request
                .params
                .get("textDocument")
                .and_then(|document| document.get("uri"))
                .cloned()
                .unwrap_or(Value::Null);
            send_ok(
                connection,
                request.id,
                json!({
                    "changes": {
                        uri.as_str().unwrap_or_default().to_owned(): [
                            {
                                "range": {
                                    "start": { "line": 1, "character": 6 },
                                    "end": { "line": 1, "character": 11 }
                                },
                                "newText": "first"
                            },
                            {
                                "range": {
                                    "start": { "line": 1, "character": 6 },
                                    "end": { "line": 1, "character": 11 }
                                },
                                "newText": "second"
                            }
                        ]
                    }
                }),
            );
        }
        "textDocument/rename"
            if mode == "code-rename"
                || mode == "code-rename-single"
                || mode == "code-rename-no-ready" =>
        {
            let uri = request
                .params
                .get("textDocument")
                .and_then(|document| document.get("uri"))
                .cloned()
                .unwrap_or(Value::Null);
            let new_name = request
                .params
                .get("newName")
                .and_then(Value::as_str)
                .unwrap_or("renamed")
                .to_owned();
            let mut changes = serde_json::Map::new();
            changes.insert(
                uri.as_str().unwrap_or_default().to_owned(),
                json!([{
                    "range": {
                        "start": { "line": 1, "character": 6 },
                        "end": { "line": 1, "character": 11 }
                    },
                    "newText": new_name
                }]),
            );
            if mode == "code-rename" {
                let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
                let util = cwd.join("entry/src/main/ets/pages/Util.ets");
                let util_uri = url::Url::from_file_path(&util)
                    .expect("absolute fixture path")
                    .to_string();
                changes.insert(
                    util_uri,
                    json!([{
                        "range": {
                            "start": { "line": 0, "character": 13 },
                            "end": { "line": 0, "character": 19 }
                        },
                        "newText": new_name
                    }]),
                );
            }
            send_ok(connection, request.id, json!({ "changes": changes }));
        }
        "shutdown" if mode != "ignore-shutdown" && mode != "code-ignore-shutdown" => {
            send_ok(connection, request.id, Value::Null);
            *shutting_down = true;
        }
        "shutdown" => {
            // ignore-shutdown / code-ignore-shutdown: never answer shutdown.
        }
        _ => {
            connection
                .sender
                .send(Message::Response(Response::new_err(
                    request.id,
                    ErrorCode::MethodNotFound as i32,
                    "not implemented".to_owned(),
                )))
                .unwrap();
        }
    }
}

/// Handles one notification, returning `true` when the main loop should stop
/// (the `exit` notification after a completed shutdown).
fn handle_notification(
    connection: &Connection,
    notification: Notification,
    mode: &str,
    shutting_down: &mut bool,
) -> bool {
    match notification.method.as_str() {
        "textDocument/didOpen" => {
            if mode == "code-crash" {
                std::process::exit(7);
            }
            if let Some(uri) = notification
                .params
                .get("textDocument")
                .and_then(|t| t.get("uri"))
                .and_then(Value::as_str)
            {
                let filename = uri_filename(uri);
                let diagnostics = json!([{
                    "range": {
                        "start": { "line": 0, "character": 0 },
                        "end": { "line": 0, "character": 1 }
                    },
                    "severity": 2,
                    "source": "lsp-test-server",
                    "message": format!("mock diagnostic for {filename}")
                }]);
                send_diagnostics(connection, uri, diagnostics);
            }
        }
        "textDocument/didChange" | "textDocument/didClose" => {
            if let Some(uri) = notification
                .params
                .get("textDocument")
                .and_then(|t| t.get("uri"))
                .and_then(Value::as_str)
            {
                send_diagnostics(connection, uri, json!([]));
            }
        }
        "exit" => {
            return mode != "ignore-shutdown" && mode != "code-ignore-shutdown" && *shutting_down;
        }
        _ => {}
    }
    false
}

/// Runs the shared per-mode behavior after the initialize handshake and
/// returns the shutting-down flag. Every mode funnels through this function:
///
/// - `normal` and `duplicate-ids` run the standard dispatch loop;
/// - `duplicate-ids` additionally emits a backend-originated configuration
///   request with id `1` right after initialize;
/// - `crash-after-initialize` exits after the client's `initialized`
///   notification, ensuring the initialize response was observed first;
/// - `ignore-shutdown` never answers `shutdown` and never reacts to `exit`,
///   ending only when stdin reaches EOF;
/// - `malformed-output` writes raw garbage after the client's `initialized`
///   notification and then keeps dispatching until stdin reaches EOF.
fn normal_main(connection: &Connection, mode: &str) -> bool {
    initialize_and_print(connection, mode);

    if mode == "code-server-request" {
        let request = Request::new(
            RequestId::from(900),
            "workspace/configuration".to_owned(),
            json!({ "items": [ { "section": "mock" } ] }),
        );
        connection.sender.send(Message::Request(request)).unwrap();
    }
    if mode == "duplicate-ids" {
        let request = Request::new(
            RequestId::from(1),
            "workspace/configuration".to_owned(),
            json!({ "items": [ { "section": "mock" } ] }),
        );
        connection.sender.send(Message::Request(request)).unwrap();
        // Wait for the broker's reply to our configuration request (its
        // response, whatever the remapped request id). Ignore everything else.
        loop {
            match connection.receiver.recv() {
                Ok(Message::Response(response)) if response.response_result.is_ok() => break,
                Ok(_) => continue,
                Err(_) => break,
            }
        }
    }

    let mut shutting_down = false;
    let mut malformed_pending = mode == "malformed-output";
    while let Ok(message) = connection.receiver.recv() {
        trace(&match &message {
            Message::Request(request) => {
                json!({ "method": request.method, "params": request.params })
            }
            Message::Notification(notification) => {
                json!({ "method": notification.method, "params": notification.params })
            }
            Message::Response(response) => json!({ "response": format!("{}", response.id) }),
        });
        match message {
            Message::Request(request) => {
                handle_request(connection, request, mode, &mut shutting_down)
            }
            Message::Notification(notification) => {
                if mode == "crash-after-initialize" && notification.method == "initialized" {
                    std::process::exit(3);
                }
                if mode.starts_with("code-")
                    && !mode.contains("no-ready")
                    && notification.method == "initialized"
                {
                    connection
                        .sender
                        .send(Message::Notification(Notification::new(
                            "aceProject/onModuleInitFinish".to_owned(),
                            json!({}),
                        )))
                        .unwrap();
                }
                if malformed_pending && notification.method == "initialized" {
                    write_malformed_output();
                    malformed_pending = false;
                }
                if handle_notification(connection, notification, mode, &mut shutting_down) {
                    break;
                }
            }
            Message::Response(_) => {}
        }
    }
    shutting_down
}

/// Write an invalid frame without taking Rust's global stdout lock, which the
/// `lsp_server` writer owns for its lifetime.
/// Append one received message to `HAPX_MOCK_TRACE`, when a test asked for it.
fn trace(message: &Value) {
    let Some(path) = std::env::var_os("HAPX_MOCK_TRACE") else {
        return;
    };
    let Ok(mut file) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
    else {
        return;
    };
    let _ = writeln!(file, "{message}");
}

#[cfg(unix)]
fn write_malformed_output() {
    use std::os::fd::FromRawFd;

    let mut raw_stdout = unsafe { std::fs::File::from_raw_fd(1) };
    raw_stdout.write_all(b"NOT AN LSP MESSAGE {\n").unwrap();
    raw_stdout.flush().unwrap();
    // The regular LSP writer still owns fd 1 and must remain usable.
    std::mem::forget(raw_stdout);
}

#[cfg(not(unix))]
fn write_malformed_output() {}

fn main() {
    let mode = read_mode();
    trace(&json!({
        "method": "__spawn__",
        "pid": std::process::id(),
        "args": std::env::args().collect::<Vec<_>>(),
    }));
    let (connection, io_threads) = Connection::stdio();

    normal_main(&connection, &mode);

    // Drop the connection (closing its channels) so the writer thread observes
    // the disconnection and the io threads can wind down; without this,
    // `join()` would block forever on the still-open writer channel.
    drop(connection);
    io_threads.join().unwrap();
}
