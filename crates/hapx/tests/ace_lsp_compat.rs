// Copyright (c) 2026 Ockham Liu
// SPDX-License-Identifier: Apache-2.0

//! Manual compatibility test against a real DevEco `standardIndex` server.
//!
//! The test is ignored because it requires a locally registered IDE toolchain
//! and `hapx new` may depend on that installation's SDK layout. Run it with:
//!
//! ```text
//! HAPX_ACE_TEST_TOOLCHAIN=api-26.0.0.105-ide-26.0.0.821 \
//!   cargo test -p hapx --test ace_lsp_compat -- --ignored --nocapture
//! ```

use std::{
    io::{BufReader, BufWriter},
    path::{Path, PathBuf},
    process::{Child, ChildStdin, Command, Stdio},
    sync::mpsc,
    thread,
    time::{Duration, Instant},
};

use lsp_server::{Message, Notification, Request, RequestId, Response};
use serde_json::{Value, json};

const MESSAGE_TIMEOUT: Duration = Duration::from_secs(60);
const EXIT_TIMEOUT: Duration = Duration::from_secs(15);

struct RealLspClient {
    child: Child,
    stdin: BufWriter<ChildStdin>,
    messages: mpsc::Receiver<Message>,
}

impl RealLspClient {
    fn start(project: &Path, toolchain: &str) -> Self {
        let mut child = Command::new(env!("CARGO_BIN_EXE_hapx"))
            .args(["--toolchain", toolchain, "-C"])
            .arg(project)
            .args(["serve", "lsp", "--project-path"])
            .arg(project)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()
            .expect("start hapx LSP broker");
        let stdin = BufWriter::new(child.stdin.take().expect("piped stdin"));
        let stdout = child.stdout.take().expect("piped stdout");
        let (sender, messages) = mpsc::channel();
        thread::Builder::new()
            .name("ace-compat-reader".to_owned())
            .spawn(move || {
                let mut reader = BufReader::new(stdout);
                while let Ok(Some(message)) = Message::read(&mut reader) {
                    if sender.send(message).is_err() {
                        break;
                    }
                }
            })
            .expect("start LSP reader");
        Self {
            child,
            stdin,
            messages,
        }
    }

    fn send(&mut self, message: Message) {
        message.write(&mut self.stdin).expect("write LSP message");
    }

    fn response(&mut self, id: i32, root_uri: &str) -> Response {
        let expected = RequestId::from(id);
        let deadline = Instant::now() + MESSAGE_TIMEOUT;
        loop {
            let message = self
                .messages
                .recv_timeout(deadline.saturating_duration_since(Instant::now()))
                .expect("real ace-server timed out");
            match message {
                Message::Response(response) if response.id == expected => return response,
                Message::Request(request) => self.answer_server_request(request, root_uri),
                Message::Response(_) | Message::Notification(_) => {}
            }
        }
    }

    fn answer_server_request(&mut self, request: Request, root_uri: &str) {
        let result = match request.method.as_str() {
            "workspace/configuration" => Value::Array(vec![
                Value::Null;
                request
                    .params
                    .get("items")
                    .and_then(Value::as_array)
                    .map_or(0, Vec::len)
            ]),
            "workspace/workspaceFolders" => {
                json!([{ "uri": root_uri, "name": "AceCompatApp" }])
            }
            _ => Value::Null,
        };
        self.send(Message::Response(Response::new_ok(request.id, result)));
    }

    fn finish(mut self, root_uri: &str) {
        self.send(Message::Request(Request::new(
            RequestId::from(99),
            "shutdown".to_owned(),
            Value::Null,
        )));
        let response = self.response(99, root_uri);
        assert!(
            response.response_result.is_ok(),
            "shutdown failed: {response:?}"
        );
        self.send(Message::Notification(Notification::new(
            "exit".to_owned(),
            Value::Null,
        )));

        let deadline = Instant::now() + EXIT_TIMEOUT;
        loop {
            if let Some(status) = self.child.try_wait().expect("poll broker exit") {
                assert!(status.success(), "broker exited with {status}");
                return;
            }
            assert!(Instant::now() < deadline, "broker did not exit promptly");
            thread::sleep(Duration::from_millis(10));
        }
    }
}

impl Drop for RealLspClient {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn successful(response: Response, method: &str) -> Value {
    response
        .response_result
        .unwrap_or_else(|error| panic!("{method} failed: {} {}", error.code, error.message))
}

fn registered_toolchain_root(toolchain: &str) -> PathBuf {
    let output = Command::new(env!("CARGO_BIN_EXE_hapx"))
        .args(["toolchain", "list", "--json"])
        .output()
        .expect("list registered toolchains");
    assert!(output.status.success(), "toolchain list failed");
    let entries: Value = serde_json::from_slice(&output.stdout).expect("toolchain list JSON");
    let matches = entries
        .as_array()
        .expect("toolchain list array")
        .iter()
        .filter(|entry| entry["name"].as_str() == Some(toolchain))
        .collect::<Vec<_>>();
    assert_eq!(
        matches.len(),
        1,
        "HAPX_ACE_TEST_TOOLCHAIN must be a full registered IDE toolchain name"
    );
    PathBuf::from(matches[0]["root"].as_str().expect("toolchain root"))
}

#[test]
#[ignore = "requires HAPX_ACE_TEST_TOOLCHAIN and a local DevEco IDE installation"]
fn generated_project_works_with_real_standard_index() {
    let toolchain = std::env::var("HAPX_ACE_TEST_TOOLCHAIN")
        .expect("set HAPX_ACE_TEST_TOOLCHAIN to a full registered IDE toolchain name");
    let toolchain_root = registered_toolchain_root(&toolchain);
    let standard_index =
        toolchain_root.join("ide/plugins/openharmony/ace-server/out/standardIndex/index.js");
    assert!(
        standard_index.is_file(),
        "selected toolchain has no standardIndex: {}",
        standard_index.display()
    );

    let directory = tempfile::tempdir().expect("temporary workspace");
    let project = directory.path().join("AceCompatApp");
    let status = Command::new(env!("CARGO_BIN_EXE_hapx"))
        .args(["new", "--project-path"])
        .arg(&project)
        .args([
            "--app-name",
            "AceCompatApp",
            "--bundle-name",
            "com.example.acecompatapp",
            "--template",
            "application-arkts",
            "--toolchain",
            &toolchain,
        ])
        .status()
        .expect("generate compatibility project");
    assert!(status.success(), "hapx new failed");

    let root_uri = url::Url::from_file_path(&project)
        .expect("absolute project path")
        .to_string();
    let document = project.join("entry/src/main/ets/pages/Index.ets");
    let document_uri = url::Url::from_file_path(&document)
        .expect("absolute document path")
        .to_string();
    let source = std::fs::read_to_string(&document).expect("generated Index.ets");

    let mut client = RealLspClient::start(&project, &toolchain);
    client.send(Message::Request(Request::new(
        RequestId::from(1),
        "initialize".to_owned(),
        json!({
            "processId": null,
            "rootUri": root_uri,
            "workspaceFolders": [{ "uri": root_uri, "name": "AceCompatApp" }],
            "clientInfo": { "name": "hapx-ace-compat", "version": "1" },
            "capabilities": {
                "workspace": { "configuration": true, "workspaceFolders": true },
                "textDocument": {
                    "hover": {},
                    "definition": {},
                    "publishDiagnostics": {}
                }
            }
        }),
    )));
    let initialize = successful(client.response(1, &root_uri), "initialize");
    assert_eq!(initialize["serverInfo"]["name"], json!("hapx"));

    client.send(Message::Notification(Notification::new(
        "initialized".to_owned(),
        json!({}),
    )));
    client.send(Message::Notification(Notification::new(
        "textDocument/didOpen".to_owned(),
        json!({
            "textDocument": {
                "uri": document_uri,
                "languageId": "arkts",
                "version": 1,
                "text": source
            }
        }),
    )));

    for (id, method) in [(2, "textDocument/hover"), (3, "textDocument/definition")] {
        client.send(Message::Request(Request::new(
            RequestId::from(id),
            method.to_owned(),
            json!({
                "textDocument": { "uri": document_uri },
                "position": { "line": 7, "character": 10 }
            }),
        )));
        let _ = successful(client.response(id, &root_uri), method);
    }

    client.finish(&root_uri);
}
