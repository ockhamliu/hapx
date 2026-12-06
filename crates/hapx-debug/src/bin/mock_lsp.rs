// Copyright (c) 2026 Ockham Liu
// SPDX-License-Identifier: Apache-2.0

//! A hermetic mock LSP server, shipped as its own test target.
//!
//! `harness = false` makes this file a normal executable, so the black-box
//! tests can re-exec the **same test binary** in server mode. When Cargo runs
//! the target as a test (no `serve` argument) it exits 0 immediately; when the
//! driver starts it with the public `serve lsp …` command line, it serves
//! framed JSON-RPC on stdin/stdout.
//!
//! The behavior mode comes from `<cwd>/mock-mode.txt` — the driver sets the
//! working directory to the project root — so parallel tests do not share
//! process environment. Modes: `normal`, `empty`, `timeout`, `crash`,
//! `cancel`, `late`, `server_requests`, `tampered`, `echo_params`, `utf8`,
//! `diagnostic_context`, `diagnostic_content_modified_once`,
//! `diagnostic_content_modified_twice`, `diagnostic_content_modified_always`
//! `diagnostic_refresh_after_response_request` (a request-with-ID frame) and
//! `diagnostic_refresh_after_response_notification`, plus
//! `diagnostic_error`.
//!
//! The mock never touches the source it receives: it tracks `didOpen` text only
//! to answer with positions that are valid for that document.

use std::{
    collections::HashMap,
    io::{BufRead, BufReader, Write},
    process, thread,
    time::Duration,
};

use serde_json::{Value, json};

fn main() {
    let serving = std::env::args().any(|argument| argument == "serve");
    if !serving {
        return;
    }
    let mode = read_mode();
    serve(&mode);
}

fn read_mode() -> String {
    let cwd = std::env::current_dir().unwrap_or_default();
    match std::fs::read_to_string(cwd.join("mock-mode.txt")) {
        Ok(text) if !text.trim().is_empty() => text.trim().to_owned(),
        _ => "normal".to_owned(),
    }
}

fn read_message(reader: &mut impl BufRead) -> Option<Value> {
    let mut length = None;
    loop {
        let mut line = String::new();
        if reader.read_line(&mut line).ok()? == 0 {
            return None;
        }
        let trimmed = line.trim_end_matches(['\r', '\n']);
        if trimmed.is_empty() {
            break;
        }
        if let Some(value) = trimmed.strip_prefix("Content-Length:") {
            length = value.trim().parse::<usize>().ok();
        }
    }
    let mut body = vec![0u8; length?];
    std::io::Read::read_exact(reader, &mut body).ok()?;
    serde_json::from_slice(&body).ok()
}

fn write_message(writer: &mut impl Write, message: &Value) {
    let body = serde_json::to_vec(message).expect("a mock message serializes");
    write!(writer, "Content-Length: {}\r\n\r\n", body.len()).expect("write the header");
    writer.write_all(&body).expect("write the body");
    writer.flush().expect("flush");
}

struct Server {
    root_uri: Option<String>,
    mode: String,
    texts: HashMap<String, String>,
    crashed: bool,
    diagnostic_content_modified_remaining: u32,
    diagnostic_report_sequence: u64,
    diagnostic_refresh_sent: bool,
    diagnostic_refresh_supported: bool,
    diagnostic_refresh_response: Option<Result<Value, String>>,
    code_action_requests: u64,
}

fn serve(mode: &str) {
    let stdin = std::io::stdin();
    let stdout = std::io::stdout();
    let mut reader = BufReader::new(stdin);
    let mut writer = stdout;
    let mut server = Server {
        root_uri: None,
        mode: mode.to_owned(),
        texts: HashMap::new(),
        crashed: false,
        diagnostic_content_modified_remaining: match mode {
            "diagnostic_content_modified_once" => 1,
            "diagnostic_content_modified_twice" => 2,
            "diagnostic_content_modified_always" => u32::MAX,
            _ => 0,
        },
        diagnostic_report_sequence: 0,
        diagnostic_refresh_sent: false,
        diagnostic_refresh_supported: false,
        diagnostic_refresh_response: None,
        code_action_requests: 0,
    };
    while let Some(message) = read_message(&mut reader) {
        if let Some(method) = message.get("method").and_then(Value::as_str) {
            let id = message.get("id").cloned();
            let params = message.get("params").cloned().unwrap_or(Value::Null);
            if let Some(id) = id {
                server.handle_request(&mut writer, id, method, &params);
            } else {
                if method == "exit" {
                    return;
                }
                server.handle_notification(&mut writer, method, &params);
            }
        } else if message.get("id").is_some() {
            server.handle_response(&message);
        }
    }
}

impl Server {
    fn handle_response(&mut self, message: &Value) {
        if message.get("id").and_then(Value::as_str) != Some("arkts-diagnostic-refresh-1") {
            return;
        }
        self.diagnostic_refresh_response = Some(
            message
                .get("result")
                .cloned()
                .ok_or_else(|| "diagnostic refresh response has no result".to_owned()),
        );
    }

    fn handle_notification(&mut self, writer: &mut impl Write, method: &str, params: &Value) {
        match method {
            "initialized" if self.mode != "vendor_missing" => {
                write_message(
                    writer,
                    &json!({
                        "jsonrpc": "2.0",
                        "method": "aceProject/onModuleInitFinish",
                        "params": {},
                    }),
                );
                if self.mode == "server_requests" {
                    write_message(
                        writer,
                        &json!({
                            "jsonrpc": "2.0",
                            "method": "$/progress",
                            "params": { "token": "t", "value": { "kind": "report" } },
                        }),
                    );
                    for (id, method, params) in [
                        (
                            1000,
                            "workspace/configuration",
                            json!({ "items": [{}, {}] }),
                        ),
                        (
                            1001,
                            "client/registerCapability",
                            json!({ "registrations": [] }),
                        ),
                        (
                            1002,
                            "window/workDoneProgress/create",
                            json!({ "token": "t" }),
                        ),
                        (1003, "mock/unknownRequest", json!({})),
                    ] {
                        write_message(
                            writer,
                            &json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params }),
                        );
                    }
                }
            }
            "textDocument/didOpen" => {
                if let Some(document) = params.get("textDocument") {
                    let uri = document.get("uri").and_then(Value::as_str);
                    let text = document.get("text").and_then(Value::as_str);
                    if let (Some(uri), Some(text)) = (uri, text) {
                        self.texts.insert(uri.to_owned(), text.to_owned());
                    }
                }
            }
            "textDocument/didChange" => {
                if let Some(document) = params.get("textDocument")
                    && let Some(uri) = document.get("uri").and_then(Value::as_str)
                    && let Some(changes) = params.get("contentChanges").and_then(Value::as_array)
                {
                    let mut text = self.texts.get(uri).cloned().unwrap_or_default();
                    for change in changes {
                        match change.get("range") {
                            Some(range) => {
                                let start = offset_of(&text, range.get("start"));
                                let end = offset_of(&text, range.get("end"));
                                let replacement =
                                    change.get("text").and_then(Value::as_str).unwrap_or("");
                                if start <= end && end <= text.len() {
                                    text.replace_range(start..end, replacement);
                                }
                            }
                            None => {
                                if let Some(full) = change.get("text").and_then(Value::as_str) {
                                    text = full.to_owned();
                                }
                            }
                        }
                    }
                    self.texts.insert(uri.to_owned(), text);
                }
            }
            "$/cancelRequest" => {
                if self.mode == "cancel"
                    && let Some(id) = params.get("id").cloned()
                {
                    write_message(
                        writer,
                        &json!({
                            "jsonrpc": "2.0",
                            "id": id,
                            "error": { "code": -32800, "message": "request cancelled" },
                        }),
                    );
                }
            }
            _ => {}
        }
    }

    fn handle_request(&mut self, writer: &mut impl Write, id: Value, method: &str, params: &Value) {
        if method == "shutdown" {
            write_message(writer, &ok(id, Value::Null));
            return;
        }
        if method == "initialize" {
            self.diagnostic_refresh_supported = params
                .pointer("/capabilities/workspace/diagnostic/refreshSupport")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            self.root_uri = params
                .get("workspaceFolders")
                .and_then(Value::as_array)
                .and_then(|folders| folders.first())
                .and_then(|folder| folder.get("uri"))
                .and_then(Value::as_str)
                .map(str::to_owned);
            let encoding = if self.mode == "utf8" || self.mode == "utf8_params" {
                "utf-8"
            } else {
                "utf-16"
            };
            write_message(
                writer,
                &ok(
                    id,
                    json!({
                        "capabilities": {
                            "positionEncoding": encoding,
                            "hoverProvider": true,
                            "definitionProvider": true,
                            "referencesProvider": true,
                            "completionProvider": { "triggerCharacters": ["."] },
                            "documentSymbolProvider": true,
                            "workspaceSymbolProvider": true,
                            "diagnosticProvider": { "interFileDependencies": false, "workspaceDiagnostics": false },
                        },
                        "serverInfo": { "name": "mock-lsp", "version": "1.0" },
                    }),
                ),
            );
            return;
        }
        if self.mode.starts_with("bad_") {
            match self.mode.as_str() {
                "bad_length" => {
                    writer
                        .write_all(b"Content-Length: nope\r\n\r\n")
                        .expect("write malformed length");
                }
                "bad_json" => {
                    writer
                        .write_all(b"Content-Length: 5\r\n\r\nnope!")
                        .expect("write malformed body");
                }
                "bad_oversized" => {
                    writer
                        .write_all(b"Content-Length: 268435457\r\n\r\n")
                        .expect("write oversized header");
                }
                _ => {}
            }
            writer.flush().expect("flush malformed frame");
            return;
        }
        if self.mode == "errors" {
            write_message(
                writer,
                &json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "error": { "code": -32601, "message": "mock error mode" },
                }),
            );
            return;
        }
        if method == "textDocument/diagnostic" && self.diagnostic_content_modified_remaining > 0 {
            self.diagnostic_content_modified_remaining =
                self.diagnostic_content_modified_remaining.saturating_sub(1);
            write_message(
                writer,
                &json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "error": {
                        "code": -32801,
                        "message": "document content changed: a configuration, project or SDK input moved",
                    },
                }),
            );
            return;
        }
        if method == "textDocument/diagnostic" && self.mode == "diagnostic_error" {
            write_message(
                writer,
                &json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "error": { "code": -32603, "message": "diagnostic failed" },
                }),
            );
            return;
        }
        match method {
            "textDocument/hover" => {
                if self.mode == "mutate_file" || self.mode == "mutate_null" {
                    let cwd = std::env::current_dir().unwrap_or_default();
                    let path = cwd.join("late.ets");
                    if !path.exists() {
                        std::fs::write(&path, "let late = 1;\n").expect("mutate the project");
                    }
                }
                if self.crash_once() {
                    process::exit(7);
                }
                if self.mode == "timeout" {
                    return;
                }
                if self.mode == "cancel" {
                    // Wait for the driver's $/cancelRequest; the notification
                    // handler answers it.
                    return;
                }
                if self.mode == "late" {
                    write_message(writer, &ok(Value::from(999_999), Value::Null));
                }
                if self.mode == "tampered" {
                    write_message(
                        writer,
                        &ok(
                            id,
                            json!({
                                "contents": { "kind": "plaintext", "value": "mock hover" },
                                "range": {
                                    "start": { "line": 99, "character": 0 },
                                    "end": { "line": 99, "character": 1 },
                                },
                            }),
                        ),
                    );
                    return;
                }
                let result = if self.mode == "empty" || self.mode == "mutate_null" {
                    Value::Null
                } else {
                    json!({
                        "contents": { "kind": "plaintext", "value": "mock hover" },
                        "range": {
                            "start": { "line": 0, "character": 0 },
                            "end": { "line": 0, "character": 1 },
                        },
                    })
                };
                write_message(writer, &ok(id, result));
            }
            "textDocument/definition" => {
                let result = if self.mode == "empty" || self.mode == "mutate_null" {
                    Value::Null
                } else {
                    json!([{
                        "uri": self.root_uri.clone().unwrap_or_else(|| "file:///mock/a.ets".to_owned()),
                        "range": {
                            "start": { "line": 0, "character": 0 },
                            "end": { "line": 0, "character": 1 },
                        },
                    }])
                };
                write_message(writer, &ok(id, result));
            }
            "textDocument/references" => {
                let result = if self.mode == "empty" || self.mode == "tampered" {
                    json!([])
                } else {
                    let uri = self
                        .root_uri
                        .clone()
                        .unwrap_or_else(|| "file:///mock/a.ets".to_owned());
                    json!([
                        {
                            "uri": uri,
                            "range": {
                                "start": { "line": 1, "character": 2 },
                                "end": { "line": 1, "character": 3 },
                            },
                        },
                        {
                            "uri": uri,
                            "range": {
                                "start": { "line": 0, "character": 0 },
                                "end": { "line": 0, "character": 1 },
                            },
                        },
                    ])
                };
                write_message(writer, &ok(id, result));
            }
            "textDocument/completion" => {
                let current = params
                    .get("textDocument")
                    .and_then(|document| document.get("uri"))
                    .and_then(Value::as_str)
                    .and_then(|uri| self.texts.get(uri))
                    .cloned()
                    .unwrap_or_default();
                let result = if self.mode == "empty" {
                    json!([])
                } else if self.mode == "echo" {
                    json!({
                        "isIncomplete": false,
                        "items": [{ "label": current, "sortText": "1" }],
                    })
                } else {
                    json!({
                        "isIncomplete": false,
                        "items": [
                            { "label": "beta", "sortText": "2", "detail": "b" },
                            { "label": "alpha", "sortText": "1", "detail": "a" },
                        ],
                    })
                };
                write_message(writer, &ok(id, result));
            }
            "textDocument/codeAction" => {
                self.code_action_requests += 1;
                if self.mode == "diagnostic_refresh_after_response_request"
                    && self.code_action_requests > 1
                    && !matches!(
                        self.diagnostic_refresh_response.as_ref(),
                        Some(Ok(Value::Null))
                    )
                {
                    write_message(
                        writer,
                        &json!({
                            "jsonrpc": "2.0",
                            "id": id,
                            "error": {
                                "code": -32603,
                                "message": "diagnostic refresh request did not receive result: null",
                            },
                        }),
                    );
                    return;
                }
                if self.mode == "utf8_params"
                    || self.mode == "echo_params"
                    || self.mode == "diagnostic_context"
                {
                    write_message(writer, &ok(id, json!({ "received": params })));
                } else {
                    write_message(writer, &ok(id, json!([])));
                }
                if self.mode == "diagnostic_refresh_after_response_request"
                    && !self.diagnostic_refresh_sent
                    && self.diagnostic_refresh_supported
                {
                    self.diagnostic_refresh_sent = true;
                    // The first response is already flushed; this window keeps
                    // the historical response-before-refresh race deterministic.
                    thread::sleep(Duration::from_millis(20));
                    write_message(
                        writer,
                        &json!({
                            "jsonrpc": "2.0",
                            "id": "arkts-diagnostic-refresh-1",
                            "method": "workspace/diagnostic/refresh",
                            "params": null,
                        }),
                    );
                }
                if self.mode == "diagnostic_refresh_after_response_notification"
                    && !self.diagnostic_refresh_sent
                {
                    self.diagnostic_refresh_sent = true;
                    // A separate write after the response proves the next
                    // code action does not rely on a refresh/write ordering.
                    thread::sleep(Duration::from_millis(20));
                    write_message(
                        writer,
                        &json!({
                            "jsonrpc": "2.0",
                            "method": "workspace/diagnostic/refresh",
                            "params": {},
                        }),
                    );
                }
            }
            "textDocument/documentSymbol" => {
                write_message(
                    writer,
                    &ok(
                        id,
                        json!([{
                            "name": "MockSymbol",
                            "kind": 12,
                            "range": {
                                "start": { "line": 0, "character": 0 },
                                "end": { "line": 0, "character": 1 },
                            },
                            "selectionRange": {
                                "start": { "line": 0, "character": 0 },
                                "end": { "line": 0, "character": 1 },
                            },
                        }]),
                    ),
                );
            }
            "textDocument/diagnostic" => {
                let items = if self.mode == "diagnostic_context"
                    || self.mode.starts_with("diagnostic_content_modified")
                    || self.mode == "diagnostic_refresh_after_response_request"
                    || self.mode == "diagnostic_refresh_after_response_notification"
                {
                    json!([
                        {
                            "range": {
                                "start": { "line": 1, "character": 0 },
                                "end": { "line": 1, "character": 4 },
                            },
                            "severity": 2,
                            "code": "mock-28057",
                            "source": "mock",
                            "message": "mock diagnostic on line 2",
                        },
                        {
                            "range": {
                                "start": { "line": 5, "character": 0 },
                                "end": { "line": 5, "character": 2 },
                            },
                            "severity": 1,
                            "code": 6133,
                            "source": "mock",
                            "message": "mock diagnostic on line 6",
                        }
                    ])
                } else {
                    json!([])
                };
                self.diagnostic_report_sequence += 1;
                write_message(
                    writer,
                    &ok(
                        id,
                        json!({
                            "kind": "full",
                            "resultId": format!("mock/{}", self.diagnostic_report_sequence),
                            "items": items,
                        }),
                    ),
                );
            }
            "workspace/symbol" => {
                write_message(
                    writer,
                    &ok(
                        id,
                        json!([{
                            "name": "MockSymbol",
                            "kind": 12,
                            "location": {
                                "uri": self.root_uri.clone().unwrap_or_else(|| "file:///mock/a.ets".to_owned()),
                                "range": {
                                    "start": { "line": 0, "character": 0 },
                                    "end": { "line": 0, "character": 1 },
                                },
                            },
                        }]),
                    ),
                );
            }
            _ => {
                write_message(
                    writer,
                    &json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "error": { "code": -32601, "message": format!("mock does not implement {method}") },
                    }),
                );
            }
        }
    }

    fn crash_once(&mut self) -> bool {
        if self.mode == "crash" && !self.crashed {
            self.crashed = true;
            return true;
        }
        false
    }
}

fn ok(id: Value, result: Value) -> Value {
    json!({ "jsonrpc": "2.0", "id": id, "result": result })
}

fn offset_of(text: &str, position: Option<&Value>) -> usize {
    let Some(position) = position else {
        return 0;
    };
    let line = position.get("line").and_then(Value::as_u64).unwrap_or(0) as usize;
    let character = position
        .get("character")
        .and_then(Value::as_u64)
        .unwrap_or(0) as usize;
    let mut offset = 0;
    for (index, current) in text.split_inclusive('\n').enumerate() {
        if index == line {
            return offset + character.min(current.trim_end_matches(['\r', '\n']).len());
        }
        offset += current.len();
    }
    text.len()
}
